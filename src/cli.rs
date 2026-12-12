use crate::cloud::{
    self, Account, CloudCfg,
    api::{ApiError, MachineInfo, ProjectMode, ProjectPatch},
    buildcache,
    dialer::{CloudDialer, Pins},
    login::{self, LoginError},
    push,
    relay_host::{self, RelayCfg},
    sandbox::{self, Choice, UpArgs},
    secret, session,
};
use crate::config::{self, DEFAULT_PORT, Dirs, GuestCfg};
use crate::crypto::trust::{self, Identity, PeerKey, Trust, TrustEntry};
use crate::ctl::{self, CtlReq};
use crate::host::{HostCfg, HostCtl};
use crate::net::conn::{Dial, Dialer, NetError, TcpDialer};
use crate::net::discover::{self, Found, HostAd};
use crate::output::{
    Out, account as acct_out, checks as checks_out, live::Tick, local as local_out,
    status as status_out,
};
use crate::proto::{
    Name, PROTO,
    hs::{HsHello, Role},
};
use crate::settings::{self, Settings};
use crate::tui::{
    self, FoundHost, UiBus, UiCmd,
    app::{
        self, Launch,
        route::{Route, StartFn, StartReq, Started},
    },
    view,
};
use crate::{bench, doctor, links, skills, update};
use clap::{CommandFactory, Parser, Subcommand, ValueEnum, error::ErrorKind};
use crossbeam_channel::{Receiver, Sender, bounded, select};
#[cfg(unix)]
use std::process::Stdio;
use std::{
    env, fmt, fs,
    io::{self, IsTerminal},
    net::{IpAddr, Ipv4Addr, SocketAddr, ToSocketAddrs},
    path::{Path, PathBuf},
    process::{Command, ExitCode},
    sync::Arc,
    thread,
    time::Duration,
};

pub const EXIT_OK: u8 = 0;
pub const EXIT_FAIL: u8 = 1;
pub const EXIT_USAGE: u8 = 2;
pub const EXIT_ENV: u8 = 3;
pub const EXIT_AUTH: u8 = 4;
pub const EXIT_NOT_RUNNING: u8 = 5;
pub const EXIT_NO_MATCH: u8 = 6;
pub const EXIT_UPDATE_AVAILABLE: u8 = 10;
pub const EXIT_INTERRUPTED: u8 = 130;

const CMD_QUEUE: usize = 64;
const CMD_TIMEOUT: Duration = Duration::from_secs(1);
const CTL_REPLY_TIMEOUT: Duration = Duration::from_secs(4);

const AFTER_HELP: &str = "\
Typical use:
  on the host, in the project:  proj host
  on a Linux, macOS or Windows guest:  proj join     (pick the host, compare the pairing code)

Without a terminal (or with --no-tui) proj prints one status record per line
(`kind key=value ...`, values percent-escaped) and reads commands from stdin:
  accept [ID] | reject [ID] | confirm yes|no | join N | revoke ID | status | quit

Exit codes: 0 ok, 1 failure, 2 usage, 3 environment (FUSE, mount point, platform),
4 trust or pairing refused, 5 no running session, 6 nothing matched, 10 update available
(`update --check`), 130 interrupted.";

#[derive(Parser, Debug)]
#[command(name = "proj", version, about = "Two-way code sync between a host and a mounted guest on Linux, macOS or Windows", after_help = AFTER_HELP)]
pub struct Cli {
    #[arg(
        long,
        global = true,
        help = "Print line-oriented status and read commands from stdin (automatic without a terminal)"
    )]
    pub no_tui: bool,
    #[arg(
        long,
        global = true,
        help = "Print the result as JSON and nothing else (whoami, machines, projects, cache token, config list, links, sandbox ls, doctor, status, bench)"
    )]
    pub json: bool,
    // no subcommand opens the console on a terminal; without one it is a usage error
    #[command(subcommand)]
    pub cmd: Option<Cmd>,
}

#[derive(Subcommand, Debug)]
pub enum Cmd {
    #[command(about = "Serve a project to guests (the project directory is the source of truth)")]
    Host {
        #[arg(
            value_name = "PATH",
            help = "Project root [default: current directory]"
        )]
        path: Option<PathBuf>,
        #[arg(
            long,
            help = "Refuse new pairings (XX handshakes); only already trusted guests can connect"
        )]
        no_pair: bool,
        #[arg(
            long,
            value_name = "ADDR",
            help = format!("Address to listen on [default: 0.0.0.0:{DEFAULT_PORT}]")
        )]
        listen: Option<SocketAddr>,
        #[arg(long, help = "Do not advertise over mDNS; guests must use --connect")]
        no_mdns: bool,
        #[arg(long, help = "Advertise on VPN and point-to-point interfaces too")]
        all_interfaces: bool,
        #[arg(
            long,
            value_name = "NAME",
            num_args = 0..=1,
            default_missing_value = "",
            conflicts_with_all = ["no_pair", "listen", "no_mdns", "all_interfaces"],
            help = "Host as a proj cloud relay project [NAME defaults to the directory name]; put PATH after NAME"
        )]
        cloud: Option<String>,
    },
    #[command(
        about = "Join a host and mount its project (Linux with FUSE, macOS with FSKit or macFUSE 5.5 or later, Windows with WinFsp)"
    )]
    Join {
        #[arg(
            value_name = "MOUNTPOINT",
            help = "Empty directory to mount on [default: ./<project>]"
        )]
        mountpoint: Option<PathBuf>,
        #[arg(
            long,
            value_name = "HOST:PORT",
            help = "Connect to this address instead of discovering hosts over mDNS"
        )]
        connect: Option<String>,
        #[arg(
            long,
            value_name = "NAME",
            help = "Pick the host by name, project or fingerprint prefix"
        )]
        host: Option<String>,
        #[arg(
            long,
            help = "Pair again even if the host is trusted (after a host key change or failed resume)"
        )]
        repair: bool,
        #[arg(
            long,
            help = "Let other users access the mount (Linux: needs user_allow_other in /etc/fuse.conf)"
        )]
        allow_other: bool,
        #[arg(long, value_name = "SIZE", value_parser = config::parse_size, help = "Blob cache limit, e.g. 4G [default: min(10G, 20% of free space)]")]
        cache_size: Option<u64>,
        #[arg(
            long,
            value_name = "NAME",
            help = "Name shown to the host [default: this machine's hostname]"
        )]
        name: Option<String>,
        #[arg(long, help = "Discover hosts on VPN and point-to-point interfaces too")]
        all_interfaces: bool,
        #[arg(
            long,
            value_name = "SIZE",
            num_args = 0..=1,
            require_equals = true,
            default_missing_value = "",
            help = "Keep a RAM read cache (--ram uses a default share of memory, --ram=4G sets the size); overrides .proj"
        )]
        ram: Option<String>,
        #[arg(
            long,
            value_name = "PROJECT",
            conflicts_with_all = ["connect", "host", "repair", "all_interfaces"],
            help = "Join a proj cloud project by id, name or owner/name"
        )]
        cloud: Option<String>,
    },
    #[command(about = "Sign in to proj cloud with this machine")]
    Login {
        #[arg(
            long,
            value_name = "URL",
            help = "Cloud url [default: PROJ_CLOUD_URL, then the config file's server, then https://proj.sh]"
        )]
        url: Option<String>,
        #[arg(
            long,
            help = "Sign in without a browser: read an enrollment key from stdin (or PROJ_ENROLL_TOKEN); the machine is ephemeral"
        )]
        enroll_stdin: bool,
        #[arg(
            long,
            value_name = "NAME",
            help = "Name of this machine in the account [default: this machine's hostname]"
        )]
        name: Option<String>,
    },
    #[command(about = "Revoke this machine's cloud sign-in and forget the account")]
    Logout,
    #[command(about = "Show the signed-in account, plan and usage")]
    Whoami,
    #[command(about = "List the account's machines, or revoke one")]
    Machines {
        #[command(subcommand)]
        cmd: Option<MachinesCmd>,
    },
    #[command(about = "List cloud projects")]
    Projects,
    #[command(about = "Create, delete or upload cloud projects")]
    Cloud {
        #[command(subcommand)]
        cmd: CloudCmd,
    },
    #[command(about = "Share a cloud project with an email address, or list who has access")]
    Share {
        #[arg(value_name = "PROJECT")]
        project: String,
        #[arg(value_name = "EMAIL")]
        email: Option<String>,
        #[arg(long, value_enum, default_value = "viewer", help = "Access to give")]
        role: ShareRole,
    },
    #[command(about = "Remove an email address's access to a cloud project")]
    Unshare {
        #[arg(value_name = "PROJECT")]
        project: String,
        #[arg(value_name = "EMAIL")]
        email: String,
    },
    #[command(about = "Build cache tokens")]
    Cache {
        #[command(subcommand)]
        cmd: CacheCmd,
    },
    #[command(
        about = "Dashboard of the account, machines, projects and live sessions (JSON with --no-tui)"
    )]
    Dash,
    #[command(about = "Run a command with the build cache wired in through environment variables")]
    Run {
        #[arg(long, help = "Never wrap the command, even on a terminal")]
        plain: bool,
        #[arg(
            value_name = "CMD",
            required = true,
            trailing_var_arg = true,
            allow_hyphen_values = true
        )]
        cmd: Vec<String>,
    },
    #[command(about = "Start a shell with the build cache wired in")]
    Shell,
    #[command(about = "Print build cache exports for the current directory (for direnv)")]
    Env {
        #[arg(
            long,
            value_name = "SHELL",
            help = "bash, zsh or fish [default: from $SHELL]"
        )]
        shell: Option<String>,
    },
    #[command(hide = true, about = "Go build cache program (GOCACHEPROG)")]
    Gocache,
    #[command(about = "Forget a paired peer by name or fingerprint and drop its live session")]
    Forget {
        #[arg(
            value_name = "SELECTOR",
            help = "Peer name, fingerprint prefix (4+ hex digits) or full key"
        )]
        selector: String,
    },
    #[command(about = "Manage trusted peer keys")]
    Trust {
        #[command(subcommand)]
        cmd: TrustCmd,
    },
    #[command(about = "Show this machine's identity key")]
    Key {
        #[command(subcommand)]
        cmd: KeyCmd,
    },
    #[command(about = "Check the environment and print a fix for each problem")]
    Doctor {
        #[arg(long, value_name = "PATH", help = "Also check this mount point")]
        mount: Option<PathBuf>,
        #[arg(long, help = "Check the requirements of join --allow-other")]
        allow_other: bool,
    },
    #[command(
        about = "Read and change the central config file (precedence: flag, .proj, config, default)"
    )]
    Config {
        #[command(subcommand)]
        cmd: ConfigCmd,
    },
    #[command(about = "Install the proj skill for Claude Code and Codex")]
    Skills {
        #[command(subcommand)]
        cmd: SkillsCmd,
    },
    #[command(
        about = "Run a cloud project in an instabox sandbox box (the instabox key stays on this machine)"
    )]
    Sandbox {
        #[command(subcommand)]
        cmd: SandboxCmd,
    },
    #[command(about = "Link a directory to a cloud project on this machine")]
    Link {
        #[arg(value_name = "PROJECT", help = "Project id, name or owner/name")]
        project: String,
        #[arg(value_name = "PATH", help = "Directory [default: current directory]")]
        path: Option<PathBuf>,
    },
    #[command(about = "Remove the cloud project link of a directory")]
    Unlink {
        #[arg(value_name = "PATH", help = "Directory [default: current directory]")]
        path: Option<PathBuf>,
    },
    #[command(about = "List directory links; exit code 6 when there are none")]
    Links,
    #[command(about = "Show the state of running proj sessions")]
    Status,
    #[command(
        about = "Install the latest proj release over this binary, or over the whole Proj app when proj runs from it (checked against the release's SHA-256)"
    )]
    Update {
        #[arg(
            long,
            conflicts_with = "version",
            help = "Print the current and latest versions and install nothing; exit code 10 when an update is available"
        )]
        check: bool,
        #[arg(
            long,
            value_name = "VERSION",
            help = "Install this release instead of the latest; an older one is a deliberate downgrade"
        )]
        version: Option<String>,
    },
    #[command(hide = true, about = "Run local micro-benchmarks")]
    Bench {
        #[arg(
            long,
            value_name = "PATH",
            help = "Tree to scan [default: current directory]"
        )]
        path: Option<PathBuf>,
        #[arg(long, help = "Shorter runs")]
        quick: bool,
    },
}

#[derive(Subcommand, Debug)]
pub enum ConfigCmd {
    #[command(about = "Print the config file path")]
    Path,
    #[command(about = "Print a key's value in the file, or its built-in default when unset")]
    Get {
        #[arg(value_name = "KEY", help = "Dotted key such as cache.ram_max")]
        key: String,
    },
    #[command(about = "Validate a value and store it")]
    Set {
        #[arg(value_name = "KEY")]
        key: String,
        #[arg(value_name = "VALUE", allow_hyphen_values = true)]
        value: String,
    },
    #[command(about = "Remove a key from the file")]
    Unset {
        #[arg(value_name = "KEY")]
        key: String,
    },
    #[command(about = "Show every key with its effective value and the layer it comes from")]
    List,
    #[command(about = "Open the file in $VISUAL or $EDITOR and validate it afterwards")]
    Edit,
}

#[derive(Subcommand, Debug)]
pub enum SkillsCmd {
    #[command(about = "Install the skill (default: for each agent whose directory exists)")]
    Install {
        #[arg(long, help = "Claude Code: ~/.claude/skills/proj")]
        claude: bool,
        #[arg(long, help = "Codex and other agents: ~/.agents/skills/proj")]
        codex: bool,
        #[arg(long, help = "Both locations")]
        all: bool,
        #[arg(long, help = "Overwrite files that were edited by hand")]
        force: bool,
    },
    #[command(about = "Remove the installed skill")]
    Uninstall {
        #[arg(long, help = "Claude Code")]
        claude: bool,
        #[arg(long, help = "Codex and other agents")]
        codex: bool,
        #[arg(long, help = "Both locations [default]")]
        all: bool,
        #[arg(long, help = "Remove files that were edited by hand too")]
        force: bool,
    },
    #[command(about = "Print where the skill is installed")]
    Path,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum RoleArg {
    Host,
    Guest,
}

#[derive(Subcommand, Debug)]
pub enum TrustCmd {
    #[command(about = "Trust a pre-shared peer key (from `proj key show` on the other machine)")]
    Add {
        #[arg(value_name = "KEY")]
        key: String,
        #[arg(
            long,
            value_enum,
            help = "What the other machine is: host (when run on a guest) or guest (when run on a host)"
        )]
        role: RoleArg,
        #[arg(
            long,
            value_name = "NAME",
            help = "Name to remember the peer by [default: <role>-<fingerprint>]"
        )]
        name: Option<String>,
    },
    #[command(about = "List trusted peers")]
    List,
    #[command(
        name = "reset-cloud",
        about = "Forget the pinned host key of a cloud project, so the next connect pins the key the server reports"
    )]
    ResetCloud {
        #[arg(value_name = "PROJECT", help = "Project id, name or owner/name")]
        project: String,
    },
}

#[derive(Subcommand, Debug)]
pub enum SandboxCmd {
    #[command(
        about = "Create a box that mounts a cloud or relay project, or set an existing proj box up again"
    )]
    Up {
        #[arg(
            value_name = "PROJECT",
            help = "Project id, name or owner/name [default: the project linked to the current directory]"
        )]
        project: Option<String>,
        #[arg(long, value_name = "NAME", help = "Box name [default: proj-<project>]")]
        name: Option<String>,
        #[arg(
            long,
            value_name = "PATH",
            help = "Mount point in the box [default: ~/<project>]"
        )]
        mount: Option<String>,
        #[arg(long, help = "Start new shells in the box in the mount point")]
        cd: bool,
        #[arg(long, value_name = "N", requires = "mem_mib", value_parser = clap::value_parser!(u32).range(1..), help = "Virtual CPUs (with --mem-mib; the plan's default size otherwise)")]
        vcpus: Option<u32>,
        #[arg(long, value_name = "MIB", requires = "vcpus", value_parser = clap::value_parser!(u32).range(1..), help = "Memory in MiB (with --vcpus)")]
        mem_mib: Option<u32>,
        #[arg(
            long,
            value_name = "SECONDS",
            help = "Suspend the box after this long idle (not on the free plan)"
        )]
        auto_suspend: Option<u64>,
        #[arg(
            long,
            value_name = "MINUTES",
            help = "Stop the box after this long (not on the free plan)"
        )]
        max_run: Option<u64>,
    },
    #[command(about = "List the boxes proj made")]
    Ls,
    #[command(
        about = "Stop proj in a box, then delete, pause or keep the box (asked when on a terminal and no flag is given)"
    )]
    Down {
        #[arg(value_name = "NAME")]
        name: String,
        #[arg(long, conflicts_with_all = ["pause", "keep"], help = "Delete the box")]
        delete: bool,
        #[arg(long, conflicts_with_all = ["delete", "keep"], help = "Suspend the box")]
        pause: bool,
        #[arg(long, conflicts_with_all = ["delete", "pause"], help = "Leave the box running")]
        keep: bool,
        #[arg(long, short = 'y', help = "Do not ask for confirmation")]
        yes: bool,
    },
    #[command(about = "Delete a box")]
    Rm {
        #[arg(value_name = "NAME")]
        name: String,
        #[arg(long, short = 'y', help = "Do not ask for confirmation")]
        yes: bool,
    },
    #[command(about = "Store, remove or check the instabox API key")]
    Key {
        #[command(subcommand)]
        cmd: SandboxKeyCmd,
    },
}

#[derive(Subcommand, Debug)]
pub enum SandboxKeyCmd {
    #[command(
        about = "Store the key (read from stdin or a hidden prompt); it never leaves this machine"
    )]
    Set,
    #[command(about = "Remove the stored key")]
    Rm,
    #[command(about = "Show whether a key is set and what it allows")]
    Status,
}

#[derive(Subcommand, Debug)]
pub enum MachinesCmd {
    #[command(about = "Revoke a machine by id, id prefix or name")]
    Revoke {
        #[arg(value_name = "ID")]
        id: String,
    },
}

#[derive(Subcommand, Debug)]
pub enum CloudCmd {
    #[command(about = "Create a cloud project (or a relay project with --relay)")]
    Create {
        #[arg(value_name = "NAME")]
        name: String,
        #[arg(
            long,
            help = "Create a relay project: this machine hosts, the cloud only relays"
        )]
        relay: bool,
    },
    #[command(about = "Delete a cloud project and its stored files")]
    Delete {
        #[arg(value_name = "NAME")]
        name: String,
        #[arg(long, short = 'y', help = "Do not ask for confirmation")]
        yes: bool,
    },
    #[command(about = "Create a cloud project from a local tree, honouring .gitignore like a host")]
    Push {
        #[arg(value_name = "NAME")]
        name: String,
        #[arg(
            value_name = "PATH",
            help = "Tree to upload [default: current directory]"
        )]
        path: Option<PathBuf>,
    },
}

#[derive(Subcommand, Debug)]
pub enum CacheCmd {
    #[command(about = "List, create or revoke build cache tokens")]
    Token {
        #[command(subcommand)]
        cmd: Option<TokenCmd>,
    },
}

#[derive(Subcommand, Debug)]
pub enum TokenCmd {
    #[command(about = "Create a token; it is shown once")]
    Create {
        #[arg(value_name = "NAME")]
        name: String,
    },
    #[command(about = "Revoke a token by id or name")]
    Revoke {
        #[arg(value_name = "ID")]
        id: String,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum ShareRole {
    Viewer,
    Editor,
}

impl ShareRole {
    fn as_str(self) -> &'static str {
        match self {
            ShareRole::Viewer => "viewer",
            ShareRole::Editor => "editor",
        }
    }
}

#[derive(Subcommand, Debug)]
pub enum KeyCmd {
    #[command(about = "Print the public key")]
    Show {
        #[arg(long, help = "Print the short fingerprint instead of the key")]
        fingerprint: bool,
    },
}

#[derive(Debug)]
pub struct Coded {
    pub code: u8,
    pub msg: String,
}

impl fmt::Display for Coded {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.msg)
    }
}

impl std::error::Error for Coded {}

fn coded(code: u8, msg: impl Into<String>) -> Coded {
    Coded {
        code,
        msg: msg.into(),
    }
}

// carries an exit code through an io::Error returned from a worker thread
fn coded_io(code: u8, msg: impl Into<String>) -> io::Error {
    io::Error::other(coded(code, msg))
}

impl From<io::Error> for Coded {
    fn from(e: io::Error) -> Self {
        if let Some(c) = e.get_ref().and_then(|x| x.downcast_ref::<Coded>()) {
            return coded(c.code, c.msg.clone());
        }
        let code = match e.kind() {
            io::ErrorKind::PermissionDenied => EXIT_AUTH,
            io::ErrorKind::Unsupported => EXIT_ENV,
            io::ErrorKind::Interrupted => EXIT_INTERRUPTED,
            _ => EXIT_FAIL,
        };
        coded(code, e.to_string())
    }
}

fn ctx(what: &str) -> impl FnOnce(io::Error) -> Coded + '_ {
    move |e| {
        let mut c = Coded::from(e);
        c.msg = format!("{what}: {}", c.msg);
        c
    }
}

pub fn run() -> ExitCode {
    let cli = Cli::parse();
    let headless = cli.no_tui || !io::stdout().is_terminal() || !io::stdin().is_terminal();
    let no_tui = cli.no_tui;
    let out = Out::detect(no_tui, cli.json);
    let Some(cmd) = cli.cmd else {
        if headless {
            Cli::command()
                .error(
                    ErrorKind::MissingSubcommand,
                    "'proj' requires a subcommand but one was not provided",
                )
                .exit();
        }
        return match cmd_console(Route::Overview) {
            Ok(code) => ExitCode::from(code),
            Err(e) => {
                out.error(&e.msg);
                ExitCode::from(e.code)
            }
        };
    };
    if cli.json && !supports_json(&cmd) {
        out.error("--json is not supported by this command");
        return ExitCode::from(EXIT_USAGE);
    }
    let out = &out;
    let r = match cmd {
        Cmd::Host {
            path,
            no_pair,
            listen,
            no_mdns,
            all_interfaces,
            cloud,
        } => match cloud {
            Some(name) => cmd_host_cloud(name, path, headless),
            None => cmd_host(
                HostArgs {
                    path,
                    no_pair,
                    listen,
                    no_mdns,
                    all_interfaces,
                },
                headless,
            ),
        },
        Cmd::Join {
            mountpoint,
            connect,
            host,
            repair,
            allow_other,
            cache_size,
            name,
            all_interfaces,
            ram,
            cloud,
        } => {
            let args = JoinArgs {
                mountpoint,
                connect,
                host,
                repair,
                allow_other,
                cache_size,
                name,
                all_interfaces,
                ram,
            };
            match cloud {
                Some(project) => cmd_join_cloud(&project, args, headless),
                None => cmd_join(args, headless),
            }
        }
        Cmd::Login {
            url,
            enroll_stdin,
            name,
        } => cmd_login(out, url, enroll_stdin, name),
        Cmd::Logout => cmd_logout(out),
        Cmd::Whoami => cmd_whoami(out),
        Cmd::Machines { cmd } => cmd_machines(out, cmd),
        Cmd::Projects => cmd_projects(out),
        Cmd::Cloud { cmd } => match cmd {
            CloudCmd::Create { name, relay } => cmd_cloud_create(out, &name, relay),
            CloudCmd::Delete { name, yes } => cmd_cloud_delete(out, &name, yes),
            CloudCmd::Push { name, path } => cmd_cloud_push(out, &name, path),
        },
        Cmd::Share {
            project,
            email,
            role,
        } => cmd_share(out, &project, email.as_deref(), role),
        Cmd::Unshare { project, email } => cmd_unshare(out, &project, &email),
        Cmd::Cache {
            cmd: CacheCmd::Token { cmd },
        } => cmd_cache_token(out, cmd),
        Cmd::Dash => cmd_dash(headless),
        Cmd::Run { cmd, plain } => Ok(crate::run::inline::main(
            cmd,
            crate::run::inline::Opts {
                plain: plain || no_tui,
            },
        )),
        Cmd::Shell => Ok(crate::run::shell::main()),
        Cmd::Env { shell } => cmd_env(shell.as_deref()),
        Cmd::Gocache => cmd_gocache(),
        Cmd::Forget { selector } => cmd_forget(out, &selector),
        Cmd::Trust {
            cmd: TrustCmd::Add { key, role, name },
        } => cmd_trust_add(out, &key, role, name.as_deref()),
        Cmd::Trust {
            cmd: TrustCmd::List,
        } => cmd_trust_list(out),
        Cmd::Trust {
            cmd: TrustCmd::ResetCloud { project },
        } => cmd_trust_reset_cloud(out, &project),
        Cmd::Key {
            cmd: KeyCmd::Show { fingerprint },
        } => cmd_key_show(out, fingerprint),
        Cmd::Doctor { mount, allow_other } => cmd_doctor(out, mount, allow_other),
        Cmd::Config { cmd } => cmd_config(out, cmd),
        Cmd::Skills { cmd } => cmd_skills(out, cmd),
        Cmd::Sandbox { cmd } => cmd_sandbox(out, cmd, headless),
        Cmd::Link { project, path } => cmd_link(out, &project, path),
        Cmd::Unlink { path } => cmd_unlink(out, path),
        Cmd::Links => cmd_links(out),
        Cmd::Status => cmd_status(out),
        Cmd::Update { check, version } => cmd_update(out, check, version),
        Cmd::Bench { path, quick } => cmd_bench(path, quick, out.json()),
    };
    let code = match r {
        Ok(code) => ExitCode::from(code),
        Err(e) => {
            out.error(&e.msg);
            ExitCode::from(e.code)
        }
    };
    out.finish();
    code
}

// the commands whose result is data; --json on any other command is a usage error
fn supports_json(cmd: &Cmd) -> bool {
    matches!(
        cmd,
        Cmd::Whoami
            | Cmd::Machines { cmd: None }
            | Cmd::Projects
            | Cmd::Cache {
                cmd: CacheCmd::Token { cmd: None }
            }
            | Cmd::Config {
                cmd: ConfigCmd::List
            }
            | Cmd::Links
            | Cmd::Sandbox {
                cmd: SandboxCmd::Ls
            }
            | Cmd::Doctor { .. }
            | Cmd::Status
            | Cmd::Bench { .. }
            | Cmd::Update { .. }
    )
}

fn setup_dirs() -> Result<Dirs, Coded> {
    let dirs = Dirs::discover().map_err(ctx("cannot locate the proj directories"))?;
    dirs.ensure()
        .map_err(ctx("cannot prepare the proj directories"))?;
    Ok(dirs)
}

fn load_keys(dirs: &Dirs) -> Result<(Arc<Identity>, Arc<Trust>), Coded> {
    let id = Identity::load_or_create(dirs.trust_dir())
        .map_err(|e| coded(EXIT_ENV, format!("identity key: {e}")))?;
    let trust =
        Trust::load(dirs.trust_dir()).map_err(|e| coded(EXIT_ENV, format!("trust store: {e}")))?;
    Ok((Arc::new(id), Arc::new(trust)))
}

type ForgetFn = Box<dyn Fn(&str) -> io::Result<Vec<TrustEntry>> + Send>;

fn ctl_handler(bus: Arc<UiBus>, forget: ForgetFn) -> ctl::Handler {
    Box::new(move |req| match req {
        CtlReq::Status => tui::report(&bus.read()),
        CtlReq::Forget(sel) => match forget(&sel) {
            Ok(gone) => format!("forgot {}\n", gone.len()),
            Err(e) => format!("error {e}\n"),
        },
    })
}

fn start_ctl(
    dirs: &Dirs,
    role: &str,
    id: &str,
    bus: &Arc<UiBus>,
    forget: ForgetFn,
) -> io::Result<ctl::CtlServer> {
    let paths = dirs.ctl_socket_candidates(role, id)?;
    ctl::serve_first(&paths, ctl_handler(bus.clone(), forget))
}

// the host owns its trust store, so forgetting goes through its loop, which also drops the session
fn host_forget(tx: Sender<HostCtl>) -> ForgetFn {
    Box::new(move |sel| {
        let (reply, rx) = bounded(1);
        tx.send_timeout(
            HostCtl::Forget {
                selector: sel.to_owned(),
                reply,
            },
            CMD_TIMEOUT,
        )
        .map_err(|_| io::Error::other("the host is not running"))?;
        rx.recv_timeout(CTL_REPLY_TIMEOUT)
            .map_err(|_| io::Error::other("the host did not answer"))?
    })
}

fn guest_forget(bus: Arc<UiBus>, trust: Arc<Trust>, cmds: Sender<UiCmd>) -> ForgetFn {
    Box::new(move |sel| {
        let gone = trust.forget(sel)?;
        let snap = bus.read();
        for e in &gone {
            let fpr = e.key.fpr();
            for p in snap.peers.iter().filter(|p| p.fpr == fpr) {
                let _ = cmds.send_timeout(UiCmd::Revoke(p.id), CMD_TIMEOUT);
            }
        }
        Ok(gone)
    })
}

struct DoneGuard(Option<Sender<io::Result<()>>>);

impl DoneGuard {
    fn finish(mut self, r: io::Result<()>) {
        if let Some(tx) = self.0.take() {
            let _ = tx.send(r);
        }
    }
}

impl Drop for DoneGuard {
    fn drop(&mut self) {
        if let Some(tx) = self.0.take() {
            let _ = tx.send(Err(io::Error::other("the session stopped unexpectedly")));
        }
    }
}

type Work = Box<dyn FnOnce() -> io::Result<()> + Send + 'static>;

// a session ready to run: its UI bus and command channel, the work itself and the control socket it keeps
struct Prepared {
    bus: Arc<UiBus>,
    wake: Receiver<()>,
    cmds: Sender<UiCmd>,
    work: Work,
    ctl: Option<ctl::CtlServer>,
}

// the session thread; its result arrives on the returned channel, also when the work panics
fn spawn_session(
    work: impl FnOnce() -> io::Result<()> + Send + 'static,
) -> Result<(Receiver<io::Result<()>>, thread::JoinHandle<()>), Coded> {
    let (done_tx, done_rx) = bounded(1);
    let worker = thread::Builder::new()
        .name("proj-session".into())
        .spawn(move || {
            let g = DoneGuard(Some(done_tx));
            g.finish(work());
        })
        .map_err(ctx("cannot start the session thread"))?;
    Ok((done_rx, worker))
}

// settings read without printing: a console in the middle of a screen must not write to stderr
fn central_quiet() -> Settings {
    settings::load_default().map(|(s, _)| s).unwrap_or_default()
}

fn started(p: Prepared) -> Result<Started, Coded> {
    let (done, handle) = spawn_session(p.work)?;
    Ok(Started {
        bus: p.bus,
        wake: p.wake,
        cmds: p.cmds,
        done,
        keep: Box::new((p.ctl, handle)),
    })
}

// what the console starts when Sync asks to host here or join a host
fn console_start() -> StartFn {
    Box::new(|req| {
        let p = match req {
            StartReq::Host { root } => prepare_host(
                HostArgs {
                    path: Some(root),
                    no_pair: false,
                    listen: None,
                    no_mdns: false,
                    all_interfaces: false,
                },
                true,
            ),
            StartReq::Join { mount } => prepare_join(
                JoinArgs {
                    mountpoint: mount,
                    connect: None,
                    host: None,
                    repair: false,
                    allow_other: false,
                    cache_size: None,
                    name: None,
                    all_interfaces: false,
                    ram: None,
                },
                true,
            ),
        };
        p.and_then(started).map_err(|e| e.msg)
    })
}

// `proj` with no subcommand: the project console
fn cmd_console(start: Route) -> Result<u8, Coded> {
    let signals = crate::sys::signals().map_err(ctx("cannot install signal handlers"))?;
    let root = env::current_dir().ok().and_then(|d| app::detect_root(&d));
    match app::run(Launch::Console {
        root,
        start,
        start_fn: Some(console_start()),
        signals,
    }) {
        Ok(Ok(())) => Ok(EXIT_OK),
        Ok(Err(e)) | Err(e) => Err(Coded::from(e)),
    }
}

// runs the session on a worker thread while this thread owns the terminal or the line protocol
fn drive(
    bus: &Arc<UiBus>,
    wake: &Receiver<()>,
    cmds: &Sender<UiCmd>,
    headless: bool,
    work: impl FnOnce() -> io::Result<()> + Send + 'static,
) -> Result<(), Coded> {
    // installed once per process; from here on sigint/sigterm/sighup arrive as messages, not kills
    let signals = crate::sys::signals().map_err(ctx("cannot install signal handlers"))?;
    let (done_rx, worker) = spawn_session(work)?;
    let mut ends = tui::Ends {
        done: &done_rx,
        signals: &signals,
        got_signal: None,
    };
    let r = if headless {
        tui::run_headless(bus, wake, cmds, &mut ends)
    } else {
        match tui::run_interactive(bus, wake, cmds, &mut ends) {
            Ok(r) => r,
            Err(e) => {
                eprintln!("proj: terminal unavailable ({e}); using line output");
                tui::run_headless(bus, wake, cmds, &mut ends)
            }
        }
    };
    match r {
        Err(e) if e.kind() == io::ErrorKind::Interrupted => Err(Coded::from(e)),
        r => {
            let _ = worker.join();
            r.map_err(Coded::from)?;
            if ends.got_signal == Some(libc::SIGINT) {
                return Err(coded(EXIT_INTERRUPTED, "interrupted"));
            }
            Ok(())
        }
    }
}

struct HostArgs {
    path: Option<PathBuf>,
    no_pair: bool,
    listen: Option<SocketAddr>,
    no_mdns: bool,
    all_interfaces: bool,
}

fn cmd_host(a: HostArgs, headless: bool) -> Result<u8, Coded> {
    let p = prepare_host(a, false)?;
    drive(&p.bus, &p.wake, &p.cmds, headless, p.work)?;
    Ok(EXIT_OK)
}

// everything `proj host` does before the session runs; `quiet` keeps stderr clear for a screen that is up
fn prepare_host(mut a: HostArgs, quiet: bool) -> Result<Prepared, Coded> {
    let raw = a.path.unwrap_or_else(|| PathBuf::from("."));
    let root = crate::sys::paths::canonicalize(&raw)
        .map_err(|e| coded(EXIT_USAGE, format!("project root {}: {e}", raw.display())))?;
    if !root.is_dir() {
        return Err(coded(
            EXIT_USAGE,
            format!("project root {} is not a directory", root.display()),
        ));
    }
    let dirs = setup_dirs()?;
    let central = if quiet { central_quiet() } else { central()? };
    a.all_interfaces |= central.all_interfaces();
    if !quiet {
        update_hint(&dirs, &central);
    }
    load_keys(&dirs)?;
    let project = config::project_name(&root);
    let state_dir = dirs.project_dir(&root);
    config::ensure_private_dir(&state_dir).map_err(ctx("project state directory"))?;
    let listen = a.listen.unwrap_or(SocketAddr::new(
        IpAddr::V4(Ipv4Addr::UNSPECIFIED),
        DEFAULT_PORT,
    ));
    // a probe bind reports a busy port before the host spends time on its index scan
    if listen.port() != 0 {
        std::net::TcpListener::bind(listen).map_err(ctx(&format!("cannot listen on {listen}")))?;
    }

    let (bus, wake) = UiBus::new(Role::Host);
    bus.update(|s| {
        s.project = Some(project.clone());
        s.root = Some(root.clone());
        s.listen = Some(listen);
        if a.no_pair {
            s.hint("pairing is disabled (--no-pair): only trusted guests can connect");
        }
    });
    let (cmd_tx, cmd_rx) = bounded(CMD_QUEUE);
    let (hctl_tx, hctl_rx) = bounded(4);
    let ctl = start_ctl(
        &dirs,
        "host",
        &config::path_id(&root),
        &bus,
        host_forget(hctl_tx),
    )
    .map_err(ctx("control socket"))?;
    let mut cfg = HostCfg::new(root, dirs.config.clone(), state_dir);
    cfg.project = Some(project);
    cfg.listen = listen;
    cfg.allow_pairing = !a.no_pair;
    cfg.advertise = !a.no_mdns;
    cfg.all_ifaces = a.all_interfaces;
    cfg.ctl = Some(hctl_rx);
    let b = bus.clone();
    Ok(Prepared {
        bus,
        wake,
        cmds: cmd_tx,
        work: Box::new(move || crate::host::run(cfg, b, cmd_rx)),
        ctl: Some(ctl),
    })
}

struct JoinArgs {
    mountpoint: Option<PathBuf>,
    connect: Option<String>,
    host: Option<String>,
    repair: bool,
    allow_other: bool,
    cache_size: Option<u64>,
    name: Option<String>,
    all_interfaces: bool,
    ram: Option<String>,
}

// the guest's RAM read cache: Auto means the guest picks its default share of memory
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Ram {
    Off,
    Auto,
    Size(u64),
}

impl Ram {
    // the byte cap the guest's memory tier runs with; None leaves the tier off
    pub fn cap(self) -> Result<Option<u64>, String> {
        match self {
            Ram::Off => Ok(None),
            Ram::Size(n) => Ok(Some(n)),
            Ram::Auto => crate::config::default_ram_cap().map(Some).ok_or_else(|| {
                "available memory could not be measured; give a size, e.g. --ram=4G".into()
            }),
        }
    }
}

// the flag wins over `.proj`; `--ram` alone is Auto, `--ram=SIZE` a size
pub fn resolve_ram(flag: Option<&str>, file: Option<&buildcache::Config>) -> Result<Ram, String> {
    resolve_ram_layered(flag, file, (None, None))
}

// flag, then `.proj` (its ram and ram_max as one unit), then the central config's pair
pub fn resolve_ram_layered(
    flag: Option<&str>,
    file: Option<&buildcache::Config>,
    central: (Option<bool>, Option<u64>),
) -> Result<Ram, String> {
    if let Some(f) = flag {
        return if f.trim().is_empty() {
            Ok(Ram::Auto)
        } else {
            config::parse_size(f).map(Ram::Size)
        };
    }
    let pair = match file {
        Some(c) if c.ram.is_some() || c.ram_max.is_some() => (c.ram, c.ram_max),
        _ => central,
    };
    Ok(match pair {
        (Some(false), _) => Ram::Off,
        (_, Some(n)) => Ram::Size(n),
        (Some(true), None) => Ram::Auto,
        (None, None) => Ram::Off,
    })
}

// the flags of `join` fall back to the central config
fn apply_join_defaults(a: &mut JoinArgs, c: &Settings) {
    a.allow_other |= c.allow_other();
    a.all_interfaces |= c.all_interfaces();
    if a.cache_size.is_none() {
        a.cache_size = c.cache_size();
    }
}

// the central config, loaded strictly: an invalid value stops the command and names file and key
fn central() -> Result<Settings, Coded> {
    let (s, path) = settings::load_default().map_err(|m| coded(EXIT_USAGE, m))?;
    settings::warn_once(&s, &path);
    Ok(s)
}

// opt-in once-a-day hint; it only prints
fn update_hint(dirs: &Dirs, c: &Settings) {
    if c.updates_check()
        && let Some(h) = update::daily_hint(dirs)
    {
        eprintln!("{}", warn_line(&h));
    }
}

// project files and server replies may carry escapes or bidi marks; the output kit strips them before stderr
fn warn_line(msg: &str) -> String {
    format!("proj: {}", crate::output::style::safe_text(msg))
}

// the .proj of the directory proj join runs in; a broken file only warns, since the flag may be enough
fn ram_for_join(flag: Option<&str>, central: &Settings) -> Result<Ram, Coded> {
    let file = match env::current_dir().ok().map(|d| buildcache::load_config(&d)) {
        Some(Ok(c)) => Some(c),
        Some(Err(e)) => {
            eprintln!("{}", warn_line(&format!("ignoring .proj: {e}")));
            None
        }
        None => None,
    };
    resolve_ram_layered(
        flag,
        file.as_ref(),
        (central.cache_ram(), central.cache_ram_max()),
    )
    .map_err(|m| coded(EXIT_USAGE, format!("--ram: {m}")))
}

pub fn resolve_addr(s: &str) -> Result<SocketAddr, String> {
    let s = s.trim();
    if let Ok(a) = s.parse::<SocketAddr>() {
        return Ok(a);
    }
    let bare = s
        .strip_prefix('[')
        .and_then(|x| x.strip_suffix(']'))
        .unwrap_or(s);
    if let Ok(ip) = bare.parse::<IpAddr>() {
        return Ok(SocketAddr::new(ip, DEFAULT_PORT));
    }
    let found: Vec<SocketAddr> = match s.rsplit_once(':') {
        Some((h, p)) if !h.is_empty() && p.parse::<u16>().is_ok() => s.to_socket_addrs(),
        _ => (s, DEFAULT_PORT).to_socket_addrs(),
    }
    .map_err(|e| format!("cannot resolve {s}: {e}"))?
    .collect();
    found
        .iter()
        .find(|a| a.is_ipv4())
        .or(found.first())
        .copied()
        .ok_or_else(|| format!("{s} has no addresses"))
}

fn trusted_hosts(trust: &Trust) -> Vec<TrustEntry> {
    trust
        .entries()
        .into_iter()
        .filter(|e| e.role == Role::Host)
        .collect()
}

fn hex_prefix(sel: &str) -> Option<String> {
    (sel.len() >= 4 && sel.bytes().all(|b| b.is_ascii_hexdigit())).then(|| sel.to_ascii_lowercase())
}

fn entry_matches(e: &TrustEntry, sel: &str) -> bool {
    e.name.as_str() == sel
        || e.key.to_b64() == sel
        || hex_prefix(sel).is_some_and(|h| e.key.fpr_hex().starts_with(&h))
}

fn ad_matches(ad: &HostAd, sel: &str, trusted: &[TrustEntry]) -> bool {
    ad.label.as_str() == sel
        || ad.project.as_str() == sel
        || hex_prefix(sel).is_some_and(|h| view::fpr_text(&ad.fpr).starts_with(&h))
        || trusted
            .iter()
            .any(|e| e.key.fpr() == ad.fpr && entry_matches(e, sel))
}

// the key to resume with for a --connect target, or None to pair
fn connect_key(trust: &Trust, sel: Option<&str>, repair: bool) -> Result<Option<PeerKey>, Coded> {
    if repair {
        return Ok(None);
    }
    let hosts = trusted_hosts(trust);
    match sel {
        Some(sel) => Ok(hosts.iter().find(|e| entry_matches(e, sel)).map(|e| e.key)),
        None => match hosts.as_slice() {
            [] => Ok(None),
            [one] => Ok(Some(one.key)),
            _ => Err(coded(
                EXIT_USAGE,
                "several hosts are trusted: pass --host NAME to pick one (proj trust list shows them)",
            )),
        },
    }
}

fn mount_dir_name(project: &Name) -> String {
    let s: String = project
        .as_str()
        .chars()
        .map(|c| if view::is_hidden_char(c) { '_' } else { c })
        .collect();
    if s.starts_with('-') {
        format!("_{s}")
    } else {
        s
    }
}

// a bare drive letter such as "P:" mounts the project as that drive
#[cfg(windows)]
fn drive_letter(p: &Path) -> Option<char> {
    let s = p.to_str()?;
    let mut c = s.chars();
    let l = c.next().filter(char::is_ascii_alphabetic)?;
    (c.next() == Some(':') && c.next().is_none()).then(|| l.to_ascii_uppercase())
}

// winfsp makes the mount point itself and removes it on unmount, so the path is left absent: an empty dir there goes first
#[cfg(windows)]
pub(crate) fn prepare_mount(p: &Path) -> io::Result<PathBuf> {
    if let Some(l) = drive_letter(p) {
        if Path::new(&format!("{l}:\\")).exists() {
            return Err(coded_io(EXIT_ENV, format!("drive {l}: is already in use")));
        }
        return Ok(PathBuf::from(format!("{l}:")));
    }
    let abs = if p.is_absolute() {
        p.to_path_buf()
    } else {
        env::current_dir()?.join(p)
    };
    if let Some((_, why, fix)) = doctor::mount_point_problem(&abs) {
        let fix = fix.map(|f| format!(" (fix: {f})")).unwrap_or_default();
        return Err(coded_io(
            EXIT_ENV,
            format!("mount point {} {why}{fix}", abs.display()),
        ));
    }
    let name = abs
        .file_name()
        .ok_or_else(|| {
            coded_io(
                EXIT_USAGE,
                format!("{} has no directory name", abs.display()),
            )
        })?
        .to_owned();
    let parent = abs.parent().unwrap_or(Path::new("."));
    fs::create_dir_all(parent)?;
    if abs.exists() {
        fs::remove_dir(&abs)?;
    }
    Ok(crate::sys::paths::canonicalize(parent)?.join(name))
}

#[cfg(unix)]
fn prepare_mount(p: &Path) -> io::Result<PathBuf> {
    let abs = if p.is_absolute() {
        p.to_path_buf()
    } else {
        env::current_dir()?.join(p)
    };
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    crate::guest::fs::clear_stale(&abs);
    if let Err(e) = fs::symlink_metadata(&abs)
        && doctor::is_dead_mount(&e)
    {
        force_unmount(&abs);
    }
    if let Some((_, why, fix)) = doctor::mount_point_problem(&abs) {
        let fix = fix.map(|f| format!(" (fix: {f})")).unwrap_or_default();
        return Err(coded_io(
            EXIT_ENV,
            format!("mount point {} {why}{fix}", abs.display()),
        ));
    }
    doctor::remove_finder_litter(&abs);
    if !abs.exists() {
        fs::create_dir_all(&abs)?;
    }
    crate::sys::paths::canonicalize(&abs)
}

#[cfg(unix)]
fn force_unmount(at: &Path) {
    let mut cmd = if cfg!(target_os = "macos") {
        let mut c = Command::new("diskutil");
        c.args(["unmount", "force"]);
        c
    } else {
        let mut c = Command::new("fusermount3");
        c.arg("-uz");
        c
    };
    let _ = cmd
        .arg(at)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

struct Picked {
    addr: SocketAddr,
    key: Option<PeerKey>,
    project: Option<Name>,
}

fn publish_hosts(bus: &UiBus, ads: &[HostAd], trusted: &[TrustEntry]) {
    let hosts: Vec<FoundHost> = ads
        .iter()
        .filter_map(|a| {
            Some(FoundHost {
                label: a.label.clone(),
                addr: *a.addrs.first()?,
                fpr: a.fpr,
                paired: trusted.iter().any(|e| e.key.fpr() == a.fpr),
            })
        })
        .collect();
    bus.update(|s| s.hosts = hosts);
}

fn pick(ad: &HostAd, trusted: &[TrustEntry], repair: bool) -> Option<Picked> {
    let key = if repair {
        None
    } else {
        trusted
            .iter()
            .find(|e| e.key.fpr() == ad.fpr)
            .map(|e| e.key)
    };
    Some(Picked {
        addr: *ad.addrs.first()?,
        key,
        project: Some(ad.project.clone()),
    })
}

// browses until the user picks a host, a --host selector matches, or the only trusted host appears
fn discover_host(
    bus: &UiBus,
    cmds: &Receiver<UiCmd>,
    trust: &Trust,
    sel: Option<&str>,
    repair: bool,
    all: bool,
) -> io::Result<Option<Picked>> {
    let browser = discover::browse(all).map_err(|e| {
        coded_io(
            EXIT_ENV,
            format!("mDNS discovery failed ({e}); use --connect HOST:PORT"),
        )
    })?;
    let trusted = trusted_hosts(trust);
    bus.update(|s| s.discovering = true);
    let mut ads: Vec<HostAd> = Vec::new();
    loop {
        select! {
            recv(browser.events()) -> ev => match ev {
                Ok(Found::Added(ad)) => {
                    if ad.proto == PROTO && !ad.addrs.is_empty() {
                        let auto = match sel {
                            Some(sel) => ad_matches(&ad, sel, &trusted),
                            None => !repair && trusted.len() == 1 && trusted[0].key.fpr() == ad.fpr,
                        };
                        if auto {
                            return Ok(pick(&ad, &trusted, repair));
                        }
                        match ads.iter_mut().find(|x| x.fullname == ad.fullname) {
                            Some(x) => *x = ad,
                            None => ads.push(ad),
                        }
                        publish_hosts(bus, &ads, &trusted);
                    }
                }
                Ok(Found::Removed { fullname }) => {
                    ads.retain(|x| x.fullname != fullname);
                    publish_hosts(bus, &ads, &trusted);
                }
                Err(_) => return Err(io::Error::other("mDNS discovery stopped")),
            },
            recv(cmds) -> c => match c {
                Ok(UiCmd::Join(i)) => {
                    if let Some(p) = ads.get(i).and_then(|ad| pick(ad, &trusted, repair)) {
                        return Ok(Some(p));
                    }
                }
                Ok(UiCmd::Quit) | Err(_) => return Ok(None),
                Ok(_) => {}
            },
        }
    }
}

#[cfg(any(target_os = "linux", target_os = "macos", windows))]
fn run_guest(cfg: GuestCfg, bus: Arc<UiBus>, cmds: Receiver<UiCmd>) -> io::Result<()> {
    crate::guest::run(cfg, bus, cmds)
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
fn run_guest(cfg: GuestCfg, bus: Arc<UiBus>, cmds: Receiver<UiCmd>) -> io::Result<()> {
    let _ = (cfg, bus, cmds);
    Err(coded_io(
        EXIT_ENV,
        "proj join mounts with FUSE and runs on Linux, macOS or Windows only",
    ))
}

fn cmd_join(a: JoinArgs, headless: bool) -> Result<u8, Coded> {
    let p = prepare_join(a, false)?;
    drive(&p.bus, &p.wake, &p.cmds, headless, p.work)?;
    Ok(EXIT_OK)
}

// everything `proj join` does before the session runs; `quiet` keeps stderr clear for a screen that is up
fn prepare_join(mut a: JoinArgs, quiet: bool) -> Result<Prepared, Coded> {
    if !cfg!(any(target_os = "linux", target_os = "macos", windows)) {
        return Err(coded(
            EXIT_ENV,
            "proj join mounts with FUSE and runs on Linux, macOS or Windows only",
        ));
    }
    #[cfg(target_os = "macos")]
    crate::sys::macos::fskit::probe().map_err(|e| coded(EXIT_ENV, e.to_string()))?;
    #[cfg(windows)]
    crate::sys::windows::fsp::probe().map_err(|e| coded(EXIT_ENV, e.to_string()))?;
    let name = config::machine_name(a.name.as_deref()).map_err(|m| coded(EXIT_USAGE, m))?;
    let addr = match &a.connect {
        Some(c) => Some(resolve_addr(c).map_err(|m| coded(EXIT_USAGE, m))?),
        None => None,
    };
    if addr.is_some() && a.mountpoint.is_none() {
        return Err(coded(EXIT_USAGE, "pass a MOUNTPOINT when using --connect"));
    }
    let mount = match &a.mountpoint {
        Some(m) => Some(prepare_mount(m).map_err(Coded::from)?),
        None => None,
    };
    let dirs = setup_dirs()?;
    let central = if quiet { central_quiet() } else { central()? };
    apply_join_defaults(&mut a, &central);
    if !quiet {
        update_hint(&dirs, &central);
    }
    let (identity, trust) = load_keys(&dirs)?;
    let key = match addr {
        Some(_) => connect_key(&trust, a.host.as_deref(), a.repair)?,
        None => None,
    };
    let cache_cap = match a.cache_size {
        Some(c) => c,
        None => config::default_cache_cap(&dirs.cache)
            .map_err(ctx("cannot measure free space for the cache"))?,
    };
    // not yet connected: GuestCfg has no ram field until the guest lane lands; set `ram` from this value there
    let ram = ram_for_join(a.ram.as_deref(), &central)?
        .cap()
        .map_err(|m| coded(EXIT_USAGE, format!("--ram: {m}")))?;
    let (bus, wake) = UiBus::new(Role::Guest);
    bus.update(|s| {
        s.mount = mount.clone();
        s.host_addr = addr.map(|a| a.to_string());
        s.stats.cache_cap = cache_cap;
    });
    let (cmd_tx, cmd_rx) = bounded(CMD_QUEUE);
    let (b, ctl_tx) = (bus.clone(), cmd_tx.clone());
    let work = move || -> io::Result<()> {
        let picked = match addr {
            Some(addr) => Picked {
                addr,
                key,
                project: None,
            },
            None => match discover_host(
                &b,
                &cmd_rx,
                &trust,
                a.host.as_deref(),
                a.repair,
                a.all_interfaces,
            )? {
                Some(p) => p,
                None => return Ok(()),
            },
        };
        let mount = match mount {
            Some(m) => m,
            None => {
                let project = picked
                    .project
                    .as_ref()
                    .ok_or_else(|| coded_io(EXIT_USAGE, "pass a MOUNTPOINT"))?;
                prepare_mount(Path::new(&mount_dir_name(project)))?
            }
        };
        b.update(|s| {
            s.discovering = false;
            s.host_addr = Some(picked.addr.to_string());
            s.mount = Some(mount.clone());
            if s.project.is_none() {
                s.project = picked.project.clone();
            }
        });
        let _ctl = start_ctl(
            &dirs,
            "guest",
            &config::path_id(&mount),
            &b,
            guest_forget(b.clone(), trust.clone(), ctl_tx),
        )?;
        let cfg = GuestCfg {
            mount,
            dialer: Arc::new(TcpDialer(picked.addr)),
            host_key: picked.key,
            repair: a.repair,
            read_only: false,
            allow_other: a.allow_other,
            cache_cap,
            ram,
            name,
            identity,
            trust,
            dirs,
        };
        run_guest(cfg, b, cmd_rx)
    };
    Ok(Prepared {
        bus,
        wake,
        cmds: cmd_tx,
        work: Box::new(work),
        ctl: None,
    })
}

// ---- proj cloud ----

fn api_coded(e: ApiError) -> Coded {
    let code = match &e {
        ApiError::NotSignedIn | ApiError::Transport(_) => EXIT_ENV,
        ApiError::PlanRequired { .. } => EXIT_AUTH,
        ApiError::NotFound(_) => EXIT_NO_MATCH,
        _ => EXIT_FAIL,
    };
    coded(code, e.to_string())
}

fn net_coded(e: NetError) -> Coded {
    match e {
        NetError::Handshake(m) | NetError::Ended(m) => coded(EXIT_AUTH, m),
        NetError::Io(e) => coded(EXIT_ENV, e.to_string()),
        NetError::KeyMismatch => coded(EXIT_AUTH, "the project host's key does not match"),
        other => coded(EXIT_FAIL, format!("{other:?}")),
    }
}

fn login_coded(e: LoginError) -> Coded {
    match e {
        LoginError::Api(e) => api_coded(e),
        LoginError::Denied | LoginError::Expired | LoginError::Rejected(_) => {
            coded(EXIT_AUTH, e.to_string())
        }
        LoginError::Network(m) => coded(EXIT_ENV, m),
        LoginError::NoEndpoint { .. } | LoginError::Unreachable(_) => {
            coded(EXIT_ENV, e.to_string())
        }
        LoginError::Local(m) => coded(EXIT_FAIL, m),
    }
}

fn account(dirs: &Dirs) -> Result<Account, Coded> {
    cloud::require_account(dirs).map_err(api_coded)
}

// the editor value may carry arguments (`code --wait`), so a shell splits it
#[cfg(unix)]
fn editor_command(editor: &str, path: &Path) -> Command {
    let mut c = Command::new("sh");
    c.arg("-c")
        .arg(format!("{editor} \"$1\""))
        .arg("sh")
        .arg(path);
    c
}

// cmd splits the editor value the way a windows user typed it; /s keeps the outer quotes as the whole line
#[cfg(windows)]
fn editor_command(editor: &str, path: &Path) -> Command {
    use std::os::windows::process::CommandExt;
    let mut c = Command::new("cmd");
    c.args(["/d", "/s", "/c"])
        .raw_arg(format!("\"{editor} \"{}\"\"", path.display()));
    c
}

// scheme and path stripped, for labels
fn url_host(url: &str) -> &str {
    url.split("://").nth(1).unwrap_or(url).trim_end_matches('/')
}

fn open_browser(url: &str) {
    if !io::stdout().is_terminal() {
        return;
    }
    let _ = crate::sys::opener::open_url(url);
}

// registers this machine with an enrollment key instead of the browser flow
fn cmd_enroll(
    out: &Out,
    dirs: &Dirs,
    cfg: &CloudCfg,
    source: settings::Source,
    name: Option<&str>,
    from_stdin: bool,
    from_env: Option<String>,
) -> Result<u8, Coded> {
    let raw = match (from_stdin, from_env) {
        (false, Some(v)) => v,
        _ => secret::read_secret("enrollment key (input is hidden): ")
            .map_err(ctx("cannot read the enrollment key"))?,
    };
    let token = login::check_enroll_token(&raw)
        .map_err(|m| coded(EXIT_USAGE, format!("enrollment key: {m}")))?;
    let done = out
        .working("registering this machine", || {
            login::enroll(dirs, cfg, name, &token)
        })
        .map_err(|e| login_coded(login::with_origin(e, cfg, source)))?;
    out.block(&acct_out::enrolled(
        out,
        &done.machine_name,
        url_host(&cfg.url),
        done.ephemeral,
    ));
    Ok(EXIT_OK)
}

fn cmd_login(
    out: &Out,
    url: Option<String>,
    enroll_stdin: bool,
    name: Option<String>,
) -> Result<u8, Coded> {
    let dirs = setup_dirs()?;
    let central = central()?;
    let (cfg, source) = CloudCfg::resolve(
        url.as_deref(),
        settings::env_url().as_deref(),
        central.server(),
    )
    .map_err(|m| coded(EXIT_USAGE, m))?;
    let env_token = env::var(login::ENROLL_ENV)
        .ok()
        .filter(|v| !v.trim().is_empty());
    if enroll_stdin || env_token.is_some() {
        return cmd_enroll(
            out,
            &dirs,
            &cfg,
            source,
            name.as_deref(),
            enroll_stdin,
            env_token,
        );
    }
    if let Some(a) = Account::load(&dirs).map_err(ctx("cloud account"))?
        && a.url == cfg.url
    {
        match out.working("checking the current sign-in", || a.api().me()) {
            Ok(me) => {
                out.block(&acct_out::login_already(
                    out,
                    &me.user.email,
                    url_host(&cfg.url),
                ));
                return Ok(EXIT_OK);
            }
            Err(ApiError::NotSignedIn) => {}
            Err(e) => return Err(api_coded(e)),
        }
    }
    let mut waiting = None;
    let signed = login::login(&dirs, &cfg, source, name.as_deref(), &mut |dc| {
        out.block(&acct_out::login_card(out, dc));
        open_browser(dc.open_url());
        if out.styled() {
            waiting = Some(out.spinner("waiting for approval"));
        } else {
            out.block("waiting for approval...\n");
        }
    });
    drop(waiting);
    let acct = signed.map_err(login_coded)?;
    out.block(&acct_out::login_done(out, &acct.email, url_host(&cfg.url)));
    Ok(EXIT_OK)
}

fn cmd_logout(out: &Out) -> Result<u8, Coded> {
    let dirs = setup_dirs()?;
    let done = out
        .working("signing out", || login::logout(&dirs))
        .map_err(ctx("cloud account"))?;
    out.block(&acct_out::logout(
        out,
        done.account.as_ref().map(|a| a.email.as_str()),
    ));
    if done.account.is_some()
        && let Some(e) = done.revoke_error
    {
        out.warn(&format!("the server could not be told ({e}); revoke this machine with `proj machines revoke` elsewhere"));
    }
    Ok(EXIT_OK)
}

fn cmd_whoami(out: &Out) -> Result<u8, Coded> {
    let dirs = setup_dirs()?;
    let (a, me) = out
        .working("loading the account", || login::whoami(&dirs))
        .map_err(api_coded)?;
    out.block(&acct_out::whoami(out, &me, url_host(&a.url)));
    Ok(EXIT_OK)
}

fn pick_machine<'a>(all: &'a [MachineInfo], sel: &str) -> Result<&'a MachineInfo, Coded> {
    if let Some(m) = all.iter().find(|m| m.id == sel) {
        return Ok(m);
    }
    let hits: Vec<&MachineInfo> = all
        .iter()
        .filter(|m| m.name == sel || (sel.len() >= 4 && m.id.starts_with(sel)))
        .collect();
    match hits.as_slice() {
        [one] => Ok(one),
        [] => Err(coded(
            EXIT_NO_MATCH,
            format!("no machine matches '{sel}' (see `proj machines`)"),
        )),
        _ => Err(coded(
            EXIT_USAGE,
            format!("'{sel}' matches several machines; use the id"),
        )),
    }
}

fn cmd_machines(out: &Out, cmd: Option<MachinesCmd>) -> Result<u8, Coded> {
    let dirs = setup_dirs()?;
    let acct = account(&dirs)?;
    let api = acct.api();
    let all = out
        .working("loading machines", || api.machines())
        .map_err(api_coded)?;
    match cmd {
        None => {
            out.block(&acct_out::machines(
                out,
                &all,
                &acct.machine_id,
                crate::tui::views::common::now_unix(),
            ));
            Ok(EXIT_OK)
        }
        Some(MachinesCmd::Revoke { id }) => {
            let m = pick_machine(&all, &id)?;
            if m.current || m.id == acct.machine_id {
                return cmd_logout(out);
            }
            out.working("revoking the machine", || api.revoke_machine(&m.id))
                .map_err(api_coded)?;
            out.block(&acct_out::machine_revoked(out, &m.name));
            Ok(EXIT_OK)
        }
    }
}

fn cmd_projects(out: &Out) -> Result<u8, Coded> {
    let dirs = setup_dirs()?;
    let api = account(&dirs)?.api();
    let all = out
        .working("loading projects", || api.projects())
        .map_err(api_coded)?;
    out.block(&acct_out::projects(out, &all));
    Ok(EXIT_OK)
}

fn cmd_cloud_create(out: &Out, name: &str, relay: bool) -> Result<u8, Coded> {
    let dirs = setup_dirs()?;
    let mode = if relay {
        ProjectMode::Relay
    } else {
        ProjectMode::Cloud
    };
    let api = account(&dirs)?.api();
    let p = out
        .working("creating the project", || api.create_project(name, mode))
        .map_err(api_coded)?;
    out.block(&acct_out::project_created(
        out,
        mode.as_str(),
        &p.name,
        &p.id,
        relay,
        name,
    ));
    Ok(EXIT_OK)
}

fn cmd_cloud_delete(out: &Out, name: &str, yes: bool) -> Result<u8, Coded> {
    use std::io::Write as _;
    let dirs = setup_dirs()?;
    let api = account(&dirs)?.api();
    let p = out
        .working("looking up the project", || api.resolve_project(name))
        .map_err(api_coded)?;
    if p.role != "owner" {
        return Err(coded(EXIT_AUTH, "only the owner can delete a project"));
    }
    if !yes {
        if !io::stdin().is_terminal() {
            return Err(coded(EXIT_USAGE, "pass --yes to delete without a prompt"));
        }
        out.block(&acct_out::delete_prompt(out, &p.name));
        io::stdout().flush().ok();
        let mut line = String::new();
        io::stdin().read_line(&mut line).map_err(Coded::from)?;
        if line.trim() != p.name {
            return Err(coded(EXIT_FAIL, "not confirmed; nothing deleted"));
        }
    }
    out.working("deleting the project", || api.delete_project(&p.id))
        .map_err(api_coded)?;
    out.block(&acct_out::project_deleted(out, &p.name));
    Ok(EXIT_OK)
}

fn cmd_cloud_push(out: &Out, name: &str, path: Option<PathBuf>) -> Result<u8, Coded> {
    let raw = path.unwrap_or_else(|| PathBuf::from("."));
    let root = crate::sys::paths::canonicalize(&raw)
        .map_err(|e| coded(EXIT_USAGE, format!("{}: {e}", raw.display())))?;
    if !root.is_dir() {
        return Err(coded(
            EXIT_USAGE,
            format!("{} is not a directory", root.display()),
        ));
    }
    let dirs = setup_dirs()?;
    let (identity, _) = load_keys(&dirs)?;
    let acct = account(&dirs)?;
    let api = acct.api();
    let plan = out
        .working("scanning the tree", || push::plan(&root))
        .map_err(ctx("scanning the tree"))?;
    out.block(&acct_out::push_scan(
        out,
        plan.files.len(),
        plan.dirs.len(),
        plan.bytes,
    ));
    let created = out.working("creating the project", || {
        api.create_project(name, ProjectMode::Cloud)
    });
    let project = match created {
        Ok(p) => p,
        Err(ApiError::Conflict(_)) => {
            let p = api.resolve_project(name).map_err(api_coded)?;
            if p.mode != "cloud" || p.role == "viewer" {
                return Err(coded(
                    EXIT_USAGE,
                    format!("'{name}' exists and cannot be pushed to"),
                ));
            }
            out.block(&acct_out::push_exists(out, name));
            p
        }
        Err(e) => return Err(api_coded(e)),
    };
    record_link(&dirs, &root, &project.id, &project.name, &acct.url);
    let dialer = CloudDialer::new(
        acct.clone(),
        project.id.clone(),
        format!("{}/{}", url_host(&acct.url), project.name),
    );
    let sess = out.working("connecting", || -> Result<_, Coded> {
        let info = dialer.connect_info().map_err(net_coded)?;
        let host_key = PeerKey::from_b64(&info.host_key)
            .ok_or_else(|| coded(EXIT_FAIL, "the server sent an unusable host key"))?;
        let hello = HsHello {
            proto: PROTO,
            role: Role::Guest,
            name: config::machine_name(None).map_err(|m| coded(EXIT_USAGE, m))?,
        };
        dialer
            .dial(&identity, Dial::Resume(host_key), &hello)
            .map_err(net_coded)
    })?;
    let began = std::time::Instant::now();
    let uploaded = if out.styled() {
        let mut bar = out.progress("uploading");
        let r = push::upload(sess, &root, plan, &mut |p| {
            bar.update(&Tick {
                done: p.done,
                total: p.total,
                bytes: p.bytes,
                bytes_total: p.bytes_total,
            });
        });
        bar.finish();
        r
    } else {
        let tty = io::stderr().is_terminal();
        let mut last = std::time::Instant::now()
            .checked_sub(Duration::from_secs(10))
            .unwrap_or_else(std::time::Instant::now);
        let r = push::upload(sess, &root, plan, &mut |p| {
            if last.elapsed() >= Duration::from_secs(if tty { 1 } else { 10 }) {
                last = std::time::Instant::now();
                let end = if tty { "\r" } else { "\n" };
                eprint!(
                    "uploaded {} of {} entries, {}{end}",
                    p.done,
                    p.total,
                    crate::tui::dash::human_bytes(p.bytes)
                );
            }
        });
        if tty && r.is_ok() {
            eprintln!();
        }
        r
    };
    let report = uploaded.map_err(Coded::from)?;
    let stats = acct_out::PushStats {
        files: report.files,
        bytes: report.bytes,
        dirs: report.dirs,
        links: report.links,
        unchanged: report.unchanged,
        hook_samples: report.hook_samples,
        conflicts: report.conflicts,
        refused: report.refused.len() as u64,
        failed: report.failed - report.refused.len() as u64,
        elapsed: began.elapsed(),
    };
    out.block(&acct_out::push_summary(out, &project.name, &stats));
    for n in &report.notes {
        out.warn(&view::clean(n, 200));
    }
    if !report.refused.is_empty() {
        out.block(&acct_out::push_refused(out, &report.refused));
    }
    if report.conflicts > 0 || report.failed > 0 {
        out.warn(&format!(
            "{} entries conflicted, {} were refused and {} failed",
            stats.conflicts, stats.refused, stats.failed
        ));
        return Ok(EXIT_FAIL);
    }
    Ok(EXIT_OK)
}

fn cmd_host_cloud(name: String, path: Option<PathBuf>, headless: bool) -> Result<u8, Coded> {
    let raw = path.unwrap_or_else(|| PathBuf::from("."));
    let root = crate::sys::paths::canonicalize(&raw)
        .map_err(|e| coded(EXIT_USAGE, format!("project root {}: {e}", raw.display())))?;
    if !root.is_dir() {
        return Err(coded(
            EXIT_USAGE,
            format!("project root {} is not a directory", root.display()),
        ));
    }
    let dirs = setup_dirs()?;
    update_hint(&dirs, &central()?);
    let (identity, _) = load_keys(&dirs)?;
    let acct = account(&dirs)?;
    let api = acct.api();
    let pname = if name.is_empty() {
        config::project_name(&root).as_str().to_owned()
    } else {
        name
    };
    let existing = api
        .projects()
        .map_err(api_coded)?
        .into_iter()
        .find(|p| p.role == "owner" && p.name == pname);
    let project = match existing {
        Some(p) if p.mode == "relay" => {
            // hosting from here makes this machine the project's host
            let patch = ProjectPatch {
                host_machine_id: Some(acct.machine_id.clone()),
                ..ProjectPatch::default()
            };
            api.update_project(&p.id, &patch).map_err(api_coded)?;
            p
        }
        Some(_) => {
            return Err(coded(
                EXIT_USAGE,
                format!("'{pname}' is a cloud project; relay hosting needs a relay project"),
            ));
        }
        None => api
            .create_project(&pname, ProjectMode::Relay)
            .map_err(api_coded)?,
    };
    let label = format!("{}/{}", url_host(&acct.url), project.name);
    // a relay project is a session: dropped on every way out, it deletes the project and its link
    let end = session::EndGuard::new(&dirs, &acct, &root, &project.id);
    record_link(&dirs, &root, &project.id, &project.name, &acct.url);
    let project_id = project.id.clone();
    let project_key = sandbox::project_key(&project);
    let proj_name = Name::new(&pname).unwrap_or_else(|_| config::project_name(&root));
    let state_dir = dirs.project_dir(&root);
    config::ensure_private_dir(&state_dir).map_err(ctx("project state directory"))?;

    let (bus, wake) = UiBus::new(Role::Host);
    bus.update(|s| {
        s.project = Some(proj_name.clone());
        s.root = Some(root.clone());
        s.host_addr = Some(label.clone());
    });
    let (cmd_tx, cmd_rx) = bounded(CMD_QUEUE);
    let (front, relay) = relay_host::start(RelayCfg {
        account: acct,
        project_id: project.id,
        project: proj_name.clone(),
        identity: identity.clone(),
        bus: bus.clone(),
        quit: cmd_tx.clone(),
    })
    .map_err(ctx("cloud connection"))?;
    let _ctl = start_ctl(
        &dirs,
        "host",
        &config::path_id(&root),
        &bus,
        Box::new(|_| {
            Err(io::Error::other(
                "guests of a cloud project are managed with `proj share` and `proj unshare`",
            ))
        }),
    )
    .map_err(ctx("control socket"))?;
    let mut cfg = HostCfg::new(root, dirs.config.clone(), state_dir);
    cfg.project = Some(proj_name);
    cfg.front = front;
    let (b, r) = (bus.clone(), relay.clone());
    let res = drive(&bus, &wake, &cmd_tx, headless, move || {
        let out = crate::host::run(cfg, b, cmd_rx);
        r.stop();
        out
    });
    let fatal = relay.fatal();
    drop(end);
    sandbox::offer_after_host(
        &Out::detect(false, false),
        &dirs,
        &project_id,
        &project_key,
        !headless,
    );
    if let Some(why) = fatal {
        return Err(coded(EXIT_FAIL, why));
    }
    res?;
    Ok(EXIT_OK)
}

fn cmd_join_cloud(spec: &str, mut a: JoinArgs, headless: bool) -> Result<u8, Coded> {
    if !cfg!(any(target_os = "linux", target_os = "macos", windows)) {
        return Err(coded(
            EXIT_ENV,
            "proj join mounts with FUSE and runs on Linux, macOS or Windows only",
        ));
    }
    #[cfg(target_os = "macos")]
    crate::sys::macos::fskit::probe().map_err(|e| coded(EXIT_ENV, e.to_string()))?;
    #[cfg(windows)]
    crate::sys::windows::fsp::probe().map_err(|e| coded(EXIT_ENV, e.to_string()))?;
    let name = config::machine_name(a.name.as_deref()).map_err(|m| coded(EXIT_USAGE, m))?;
    let mount = match &a.mountpoint {
        Some(m) => Some(prepare_mount(m).map_err(Coded::from)?),
        None => None,
    };
    let dirs = setup_dirs()?;
    let central = central()?;
    apply_join_defaults(&mut a, &central);
    update_hint(&dirs, &central);
    let (identity, trust) = load_keys(&dirs)?;
    let acct = account(&dirs)?;
    let project = acct.api().resolve_project(spec).map_err(api_coded)?;
    let label = format!("{}/{}", url_host(&acct.url), project.name);
    let acct_url = acct.url.clone();
    let project_id = project.id.clone();
    let dialer = CloudDialer::new(acct, project.id.clone(), label.clone());
    let info = dialer.connect_info().map_err(net_coded)?;
    let host_key = PeerKey::from_b64(&info.host_key)
        .ok_or_else(|| coded(EXIT_FAIL, "the server sent an unusable host key"))?;
    let read_only = info.read_only || info.role == "viewer";
    let cache_cap = match a.cache_size {
        Some(c) => c,
        None => config::default_cache_cap(&dirs.cache)
            .map_err(ctx("cannot measure free space for the cache"))?,
    };
    // not yet connected: see cmd_join
    let ram = ram_for_join(a.ram.as_deref(), &central)?
        .cap()
        .map_err(|m| coded(EXIT_USAGE, format!("--ram: {m}")))?;
    let (bus, wake) = UiBus::new(Role::Guest);
    bus.update(|s| {
        s.mount = mount.clone();
        s.host_addr = Some(label.clone());
        s.project = Name::new(&project.name).ok();
        s.stats.cache_cap = cache_cap;
        if read_only {
            s.hint("viewer access: this mount is read-only");
        }
    });
    let (cmd_tx, cmd_rx) = bounded(CMD_QUEUE);
    let (b, ctl_tx) = (bus.clone(), cmd_tx.clone());
    let pname = project.name.clone();
    let work = move || -> io::Result<()> {
        let mount = match mount {
            Some(m) => m,
            None => {
                let dir =
                    Name::new(&pname).map_err(|_| coded_io(EXIT_USAGE, "pass a MOUNTPOINT"))?;
                prepare_mount(Path::new(&mount_dir_name(&dir)))?
            }
        };
        b.update(|s| s.mount = Some(mount.clone()));
        record_link(&dirs, &mount, &project_id, &pname, &acct_url);
        let _ctl = start_ctl(
            &dirs,
            "guest",
            &config::path_id(&mount),
            &b,
            guest_forget(b.clone(), trust.clone(), ctl_tx),
        )?;
        let cfg = GuestCfg {
            mount,
            dialer: Arc::new(dialer),
            host_key: Some(host_key),
            repair: false,
            read_only,
            allow_other: a.allow_other,
            cache_cap,
            ram,
            name,
            identity,
            trust,
            dirs,
        };
        run_guest(cfg, b, cmd_rx)
    };
    drive(&bus, &wake, &cmd_tx, headless, work)?;
    Ok(EXIT_OK)
}

fn cmd_sandbox(out: &Out, cmd: SandboxCmd, headless: bool) -> Result<u8, Coded> {
    let dirs = setup_dirs()?;
    let interactive = !headless;
    let r = match cmd {
        SandboxCmd::Up {
            project,
            name,
            mount,
            cd,
            vcpus,
            mem_mib,
            auto_suspend,
            max_run,
        } => sandbox::up(
            out,
            &dirs,
            UpArgs {
                project,
                name,
                mount,
                cd,
                vcpus,
                mem_mib,
                auto_suspend,
                max_run,
            },
            interactive,
        ),
        SandboxCmd::Ls => sandbox::list(out, &dirs),
        SandboxCmd::Down {
            name,
            delete,
            pause,
            keep,
            yes,
        } => {
            let flag = [
                (delete, Choice::Delete),
                (pause, Choice::Pause),
                (keep, Choice::Keep),
            ]
            .into_iter()
            .find_map(|(set, c)| set.then_some(c));
            sandbox::down(out, &dirs, &name, flag, yes, interactive)
        }
        SandboxCmd::Rm { name, yes } => sandbox::rm(out, &dirs, &name, yes, interactive),
        SandboxCmd::Key { cmd } => match cmd {
            SandboxKeyCmd::Set => sandbox::key_set(out, &dirs),
            SandboxKeyCmd::Rm => sandbox::key_rm(out, &dirs),
            SandboxKeyCmd::Status => sandbox::key_status(out, &dirs),
        },
    };
    r.map_err(|f| coded(f.code(), f.into_msg()))
}

fn cmd_share(out: &Out, project: &str, email: Option<&str>, role: ShareRole) -> Result<u8, Coded> {
    let dirs = setup_dirs()?;
    let api = account(&dirs)?.api();
    let p = out
        .working("looking up the project", || api.resolve_project(project))
        .map_err(api_coded)?;
    match email {
        None => {
            let list = out
                .working("loading members", || api.members(&p.id))
                .map_err(api_coded)?;
            out.block(&acct_out::members(out, &list));
        }
        Some(e) => {
            let r = out
                .working("sharing", || api.add_member(&p.id, e, role.as_str()))
                .map_err(api_coded)?;
            let invited = r.get("invited").and_then(|v| v.as_bool()).unwrap_or(false)
                || r.get("status").and_then(|v| v.as_str()) == Some("invited");
            out.block(&acct_out::shared(out, e, &p.name, role.as_str(), invited));
        }
    }
    Ok(EXIT_OK)
}

fn cmd_unshare(out: &Out, project: &str, email: &str) -> Result<u8, Coded> {
    let dirs = setup_dirs()?;
    let api = account(&dirs)?.api();
    let p = out
        .working("looking up the project", || api.resolve_project(project))
        .map_err(api_coded)?;
    let members = out
        .working("loading members", || api.members(&p.id))
        .map_err(api_coded)?;
    let m = members
        .iter()
        .find(|m| m.email.eq_ignore_ascii_case(email))
        .ok_or_else(|| {
            coded(
                EXIT_NO_MATCH,
                format!("{email} has no access to '{}'", p.name),
            )
        })?;
    out.working("removing access", || api.remove_member(&p.id, &m.user_id))
        .map_err(api_coded)?;
    out.block(&acct_out::unshared(out, email, &p.name));
    Ok(EXIT_OK)
}

fn cmd_cache_token(out: &Out, cmd: Option<TokenCmd>) -> Result<u8, Coded> {
    let dirs = setup_dirs()?;
    let api = account(&dirs)?.api();
    match cmd {
        None => {
            let all = out
                .working("loading tokens", || api.cache_tokens())
                .map_err(api_coded)?;
            out.block(&acct_out::tokens(
                out,
                &all,
                crate::tui::views::common::now_unix(),
            ));
        }
        Some(TokenCmd::Create { name }) => {
            let t = out
                .working("creating the token", || api.create_cache_token(&name))
                .map_err(api_coded)?;
            out.block(&acct_out::token_created(out, &t.token));
        }
        Some(TokenCmd::Revoke { id }) => {
            let all = out
                .working("loading tokens", || api.cache_tokens())
                .map_err(api_coded)?;
            let hit = all
                .iter()
                .find(|t| t.id == id || t.name == id || (id.len() >= 4 && t.id.starts_with(&id)))
                .ok_or_else(|| coded(EXIT_NO_MATCH, format!("no cache token matches '{id}'")))?;
            out.working("revoking the token", || api.revoke_cache_token(&hit.id))
                .map_err(api_coded)?;
            out.block(&acct_out::token_revoked(out, &hit.name));
        }
    }
    Ok(EXIT_OK)
}

fn cmd_dash(headless: bool) -> Result<u8, Coded> {
    let dirs = setup_dirs()?;
    let acct = account(&dirs)?;
    if headless {
        let v = crate::tui::dash::snapshot_json(&acct);
        println!(
            "{}",
            serde_json::to_string_pretty(&v).map_err(|e| coded(EXIT_FAIL, e.to_string()))?
        );
        return Ok(EXIT_OK);
    }
    // the dashboard is the console's home view
    let _ = acct;
    let signals = crate::sys::signals().map_err(ctx("cannot install signal handlers"))?;
    match app::run(Launch::Console {
        root: None,
        start: Route::Overview,
        start_fn: Some(console_start()),
        signals,
    }) {
        Ok(Ok(())) => Ok(EXIT_OK),
        Ok(Err(e)) | Err(e) => Err(Coded::from(e)),
    }
}

// the wiring for the current directory; notices go to stderr once, and never stop the command
fn cache_env() -> Result<Option<buildcache::Wiring>, Coded> {
    let dirs = setup_dirs()?;
    let root = env::current_dir().map_err(Coded::from)?;
    let defaults = central()?.build_defaults();
    let p = buildcache::prepare(&dirs, &root, &defaults).map_err(|m| coded(EXIT_USAGE, m))?;
    for n in &p.notices {
        eprintln!("{}", warn_line(n));
    }
    Ok(p.wiring)
}

fn cmd_env(shell: Option<&str>) -> Result<u8, Coded> {
    let shell = match shell {
        Some(s) => buildcache::Shell::parse(s)
            .ok_or_else(|| coded(EXIT_USAGE, "shell must be bash, zsh or fish"))?,
        None => buildcache::Shell::detect(),
    };
    if let Some(w) = cache_env()? {
        print!("{}", buildcache::render(shell, &w));
    }
    Ok(EXIT_OK)
}

fn cmd_gocache() -> Result<u8, Coded> {
    let dirs = setup_dirs()?;
    buildcache::run_gocache(&dirs).map_err(ctx("go cache"))?;
    Ok(EXIT_OK)
}

fn cmd_forget(out: &Out, sel: &str) -> Result<u8, Coded> {
    let dirs = setup_dirs()?;
    let mut live = 0usize;
    for p in dirs.ctl_sockets() {
        if let Ok(r) = ctl::request(&p, &CtlReq::Forget(sel.to_owned())) {
            live += r
                .trim()
                .strip_prefix("forgot ")
                .and_then(|n| n.parse::<usize>().ok())
                .unwrap_or(0);
        }
    }
    let trust =
        Trust::load(dirs.trust_dir()).map_err(|e| coded(EXIT_ENV, format!("trust store: {e}")))?;
    let gone = trust
        .forget(sel)
        .map_err(ctx("cannot update the trust store"))?;
    for e in &gone {
        out.block(&local_out::trusted(
            out,
            "forgot",
            role_word(e.role),
            &view::clean(e.name.as_str(), 64),
            &e.key.fpr_hex(),
        ));
    }
    if gone.is_empty() {
        if live == 0 {
            out.note(&format!(
                "no trusted peer matches '{}'",
                view::clean(sel, 64)
            ));
            return Ok(EXIT_NO_MATCH);
        }
        out.block(&local_out::forgot_live(out, live));
    }
    Ok(EXIT_OK)
}

fn role_word(r: Role) -> &'static str {
    match r {
        Role::Host => "host",
        Role::Guest => "guest",
    }
}

fn cmd_trust_add(out: &Out, key: &str, role: RoleArg, name: Option<&str>) -> Result<u8, Coded> {
    let key = PeerKey::from_b64(key).ok_or_else(|| {
        coded(
            EXIT_USAGE,
            "not a proj public key: expected the 44-character output of proj key show",
        )
    })?;
    let role = match role {
        RoleArg::Host => Role::Host,
        RoleArg::Guest => Role::Guest,
    };
    let dirs = setup_dirs()?;
    let (identity, trust) = load_keys(&dirs)?;
    if key == identity.public {
        return Err(coded(
            EXIT_USAGE,
            "that is this machine's own key; run proj key show on the other machine",
        ));
    }
    let name = match name {
        Some(n) => config::machine_name(Some(n)).map_err(|m| coded(EXIT_USAGE, m))?,
        None => Name::new(&format!("{}-{}", role_word(role), &key.fpr_hex()[..8]))
            .map_err(|e| coded(EXIT_FAIL, format!("{e:?}")))?,
    };
    trust
        .add(TrustEntry {
            key,
            role,
            name: name.clone(),
            added_unix: trust::now_unix(),
        })
        .map_err(ctx("cannot update the trust store"))?;
    out.block(&local_out::trusted(
        out,
        "trusted",
        role_word(role),
        name.as_str(),
        &key.fpr_hex(),
    ));
    Ok(EXIT_OK)
}

// a pinned project id is taken as given; a name or owner/name is looked up through the account
fn cmd_trust_reset_cloud(out: &Out, spec: &str) -> Result<u8, Coded> {
    let dirs = setup_dirs()?;
    let pins = Pins::new(&dirs.state);
    let pinned_id = pins.pinned(spec).ok().flatten().map(|_| spec.to_owned());
    let (id, shown) = match pinned_id {
        Some(id) => (id, spec.to_owned()),
        None => {
            let p = account(&dirs)?
                .api()
                .resolve_project(spec)
                .map_err(api_coded)?;
            let shown = format!("{}/{}", p.owner_email, p.name);
            (p.id, shown)
        }
    };
    let gone = pins
        .reset(&id)
        .map_err(ctx("cannot update the pinned cloud keys"))?;
    if gone {
        out.block(&local_out::pin_reset(out, &view::clean(&shown, 64)));
        Ok(EXIT_OK)
    } else {
        out.note(&format!(
            "no host key is pinned for '{}'",
            view::clean(&shown, 64)
        ));
        Ok(EXIT_NO_MATCH)
    }
}

fn cmd_trust_list(out: &Out) -> Result<u8, Coded> {
    let dirs = setup_dirs()?;
    let trust =
        Trust::load(dirs.trust_dir()).map_err(|e| coded(EXIT_ENV, format!("trust store: {e}")))?;
    let entries = trust.entries();
    if entries.is_empty() {
        out.note("no trusted peers");
        return Ok(EXIT_NO_MATCH);
    }
    let rows: Vec<(String, String, String)> = entries
        .iter()
        .map(|e| {
            (
                role_word(e.role).to_owned(),
                e.key.fpr_hex(),
                view::clean(e.name.as_str(), 64),
            )
        })
        .collect();
    out.block(&local_out::trust_list(out, &rows));
    Ok(EXIT_OK)
}

fn cmd_key_show(out: &Out, fingerprint: bool) -> Result<u8, Coded> {
    let dirs = setup_dirs()?;
    let id = Identity::load_or_create(dirs.trust_dir())
        .map_err(|e| coded(EXIT_ENV, format!("identity key: {e}")))?;
    let value = if fingerprint {
        id.public.fpr_hex()
    } else {
        id.public.to_b64()
    };
    out.block(&local_out::key_show(out, &value, fingerprint));
    Ok(EXIT_OK)
}

fn cmd_doctor(out: &Out, mount: Option<PathBuf>, allow_other: bool) -> Result<u8, Coded> {
    let dirs = Dirs::discover().map_err(ctx("cannot locate the proj directories"))?;
    let checks = out.working("checking the environment", || {
        doctor::run(&dirs, &doctor::Opts { mount, allow_other })
    });
    if out.json() {
        println!("{}", doctor::render_json(&checks));
    } else {
        out.block(&checks_out::doctor(out, &checks));
    }
    Ok(if doctor::failed(&checks) {
        EXIT_ENV
    } else {
        EXIT_OK
    })
}

fn record_link(dirs: &Dirs, path: &Path, id: &str, name: &str, url: &str) {
    if let Err(e) = links::record(dirs, path, id, name, url) {
        eprintln!("proj: could not record the directory link: {e}");
    }
}

fn config_file() -> Result<PathBuf, Coded> {
    settings::config_path().map_err(ctx("cannot locate the config file"))
}

// the file as stored, strictly parsed; a broken file is fixed with `proj config edit`
fn load_config_file(path: &Path) -> Result<Settings, Coded> {
    Settings::load(path)
        .map_err(|m| coded(EXIT_USAGE, format!("{m}\nfix it with `proj config edit`")))
}

fn cmd_config(out: &Out, cmd: ConfigCmd) -> Result<u8, Coded> {
    let path = config_file()?;
    match cmd {
        ConfigCmd::Path => out.block(&local_out::config_path(out, &path.display().to_string())),
        ConfigCmd::Get { key } => {
            let s = load_config_file(&path)?;
            let value = s
                .get_or_default(&key)
                .map_err(|m| coded(EXIT_USAGE, m))?
                .to_string();
            out.block(&local_out::config_get(out, &key, &value));
        }
        ConfigCmd::Set { key, value } => {
            let mut s = load_config_file(&path)?;
            s.set(&key, &value)
                .map_err(|m| coded(EXIT_USAGE, format!("{}: {m}", path.display())))?;
            s.save(&path).map_err(ctx("cannot write the config file"))?;
            out.block(&local_out::config_set(
                out,
                &key,
                &s.get(&key).unwrap_or_default().to_string(),
            ));
        }
        ConfigCmd::Unset { key } => {
            let mut s = load_config_file(&path)?;
            let had = s.unset(&key).map_err(|m| coded(EXIT_USAGE, m))?;
            if had {
                s.save(&path).map_err(ctx("cannot write the config file"))?;
            }
            out.block(&local_out::config_unset(out, &key, had));
        }
        ConfigCmd::List => {
            let s = load_config_file(&path)?;
            settings::warn_once(&s, &path);
            let proj = env::current_dir()
                .ok()
                .and_then(|d| buildcache::load_config(&d).ok());
            let rows = s.rows(proj.as_ref(), settings::env_url().as_deref());
            if out.json() {
                let v: Vec<serde_json::Value> = rows
                    .iter()
                    .map(|r| serde_json::json!({ "key": r.key, "value": r.value, "source": r.source.word() }))
                    .collect();
                println!(
                    "{}",
                    serde_json::to_string_pretty(&v)
                        .map_err(|e| coded(EXIT_FAIL, e.to_string()))?
                );
            } else {
                let cells: Vec<(String, String, String)> = rows
                    .iter()
                    .map(|r| {
                        (
                            r.key.to_string(),
                            r.value.to_string(),
                            r.source.word().to_string(),
                        )
                    })
                    .collect();
                out.block(&local_out::config_list(out, &cells));
            }
        }
        ConfigCmd::Edit => {
            settings::ensure_file(&path).map_err(ctx("cannot create the config file"))?;
            let editor = ["VISUAL", "EDITOR"]
                .iter()
                .filter_map(|k| env::var(k).ok())
                .find(|v| !v.trim().is_empty())
                .unwrap_or_else(|| if cfg!(windows) { "notepad" } else { "vi" }.into());
            let status = editor_command(&editor, &path)
                .status()
                .map_err(|e| coded(EXIT_ENV, format!("cannot run the editor '{editor}': {e}")))?;
            if !status.success() {
                return Err(coded(
                    EXIT_FAIL,
                    format!("the editor '{editor}' exited with {status}"),
                ));
            }
            let s = Settings::load(&path).map_err(|m| {
                coded(
                    EXIT_USAGE,
                    format!("{m}\nthe file was saved as is; run `proj config edit` to fix it"),
                )
            })?;
            settings::warn_once(&s, &path);
            out.block(&local_out::config_valid(out, &path.display().to_string()));
        }
    }
    Ok(EXIT_OK)
}

fn cmd_skills(out: &Out, cmd: SkillsCmd) -> Result<u8, Coded> {
    let home = config::home().map_err(ctx("cannot locate the home directory"))?;
    let uninstall = matches!(cmd, SkillsCmd::Uninstall { .. });
    let (claude, codex, all, force) = match cmd {
        SkillsCmd::Path => {
            let rows: Vec<local_out::SkillRow> = skills::status(&home)
                .into_iter()
                .map(|st| local_out::SkillRow {
                    label: st.label.to_owned(),
                    path: st.path.display().to_string(),
                    via: st.via.map(|v| v.display().to_string()),
                    state: st.state.word(),
                })
                .collect();
            out.block(&local_out::skills_path(out, &rows));
            return Ok(EXIT_OK);
        }
        SkillsCmd::Install {
            claude,
            codex,
            all,
            force,
        }
        | SkillsCmd::Uninstall {
            claude,
            codex,
            all,
            force,
        } => (claude, codex, all, force),
    };
    let tools = skills::select(&home, claude, codex, all, !uninstall);
    if tools.is_empty() {
        return Err(coded(
            EXIT_USAGE,
            "no agent found under ~/.claude, ~/.agents or ~/.codex; pass --claude, --codex or --all",
        ));
    }
    let mut kept = 0;
    for d in skills::plan(&home, &tools) {
        let at = d.dir.display();
        let who = d.labels.join("+");
        if uninstall {
            if !d.dir.exists() {
                out.block(&local_out::skill_absent(out, &who, &at.to_string()));
                continue;
            }
            let r =
                skills::uninstall_from(&d.dir, force).map_err(ctx(&format!("removing {at}")))?;
            out.block(&local_out::skill_removed(
                out,
                &who,
                &at.to_string(),
                r.written.len(),
            ));
            for l in &d.links {
                out.warn(&format!(
                    "{} still links to {at}; remove the link yourself if you no longer want it",
                    l.display()
                ));
            }
            kept += r.kept.len();
            for k in &r.kept {
                out.warn(&format!(
                    "kept {k}: it was edited by hand (--force removes it)"
                ));
            }
        } else {
            let r =
                skills::install_into(&d.dir, force).map_err(ctx(&format!("installing to {at}")))?;
            out.block(&local_out::skill_installed(
                out,
                &who,
                &at.to_string(),
                r.written.len(),
                r.current.len(),
            ));
            for l in &d.links {
                out.block(&local_out::skill_link_kept(
                    out,
                    &who,
                    &l.display().to_string(),
                ));
            }
            kept += r.kept.len();
            for k in &r.kept {
                out.warn(&format!(
                    "kept {k}: it was edited by hand (--force overwrites it)"
                ));
            }
        }
    }
    if kept > 0 {
        return Ok(EXIT_FAIL);
    }
    Ok(EXIT_OK)
}

fn cmd_link(out: &Out, project: &str, path: Option<PathBuf>) -> Result<u8, Coded> {
    let raw = path.unwrap_or_else(|| PathBuf::from("."));
    let root = crate::sys::paths::canonicalize(&raw)
        .map_err(|e| coded(EXIT_USAGE, format!("{}: {e}", raw.display())))?;
    if !root.is_dir() {
        return Err(coded(
            EXIT_USAGE,
            format!("{} is not a directory", root.display()),
        ));
    }
    let dirs = setup_dirs()?;
    let acct = account(&dirs)?;
    let api = acct.api();
    let p = out
        .working("looking up the project", || api.resolve_project(project))
        .map_err(api_coded)?;
    let l = links::record(&dirs, &root, &p.id, &p.name, &acct.url)
        .map_err(ctx("cannot record the link"))?;
    out.block(&local_out::link_made(
        out,
        &l.path.display().to_string(),
        &p.name,
        &p.id,
    ));
    Ok(EXIT_OK)
}

fn cmd_unlink(out: &Out, path: Option<PathBuf>) -> Result<u8, Coded> {
    let raw = path.unwrap_or_else(|| PathBuf::from("."));
    let dirs = setup_dirs()?;
    if let Some(l) = links::remove(&dirs, &raw).map_err(ctx("cannot update the links"))? {
        out.block(&local_out::link_removed(
            out,
            &l.path.display().to_string(),
            &l.project,
        ));
        return Ok(EXIT_OK);
    }
    let shown = links::normalize(&raw).unwrap_or(raw);
    match links::nearest(&dirs, &shown).map_err(ctx("cannot read the links"))? {
        Some(a) => Err(coded(
            EXIT_NO_MATCH,
            format!(
                "{} has no link of its own; it belongs to the link on {} (run proj unlink {})",
                shown.display(),
                a.path.display(),
                a.path.display()
            ),
        )),
        None => Err(coded(
            EXIT_NO_MATCH,
            format!("{} is not linked", shown.display()),
        )),
    }
}

fn cmd_links(out: &Out) -> Result<u8, Coded> {
    let dirs = setup_dirs()?;
    let all = links::list(&dirs).map_err(ctx("cannot read the links"))?;
    if out.json() {
        let v: Vec<serde_json::Value> = all
            .iter()
            .map(|l| {
                serde_json::json!({
                    "path": l.path.to_string_lossy(),
                    "project_id": l.project_id,
                    "project": l.project,
                    "url": l.url,
                    "linked_unix": l.linked_unix,
                    "exists": l.path.exists(),
                })
            })
            .collect();
        println!(
            "{}",
            serde_json::to_string_pretty(&v).map_err(|e| coded(EXIT_FAIL, e.to_string()))?
        );
        return Ok(EXIT_OK);
    }
    if all.is_empty() {
        out.note("no directory links; `proj cloud push`, `host --cloud`, `join --cloud` and `proj link` create them");
        return Ok(EXIT_NO_MATCH);
    }
    let rows: Vec<local_out::LinkRow> = all
        .iter()
        .map(|l| local_out::LinkRow {
            path: l.path.display().to_string(),
            project: l.project.clone(),
            project_id: l.project_id.clone(),
            server: url_host(&l.url).to_owned(),
            exists: l.path.exists(),
        })
        .collect();
    out.block(&local_out::links(out, &rows));
    Ok(EXIT_OK)
}

fn field<'a>(line: &'a str, key: &str) -> Option<&'a str> {
    line.split(' ')
        .skip(1)
        .find_map(|t| t.strip_prefix(key)?.strip_prefix('='))
}

fn val(line: &str, key: &str) -> String {
    field(line, key)
        .map(|v| view::clean(&tui::unescape(v), 120))
        .unwrap_or_default()
}

fn num(line: &str, key: &str) -> u64 {
    field(line, key).and_then(|v| v.parse().ok()).unwrap_or(0)
}

// a compact human summary of one session report
pub fn human_status(report: &str) -> String {
    let mut out = String::new();
    let mut notices = Vec::new();
    for line in report.lines() {
        let kind = line.split(' ').next().unwrap_or("");
        match kind {
            "session" => {
                let role = val(line, "role");
                let place = if role == "host" {
                    val(line, "root")
                } else {
                    val(line, "mount")
                };
                let addr = if role == "host" {
                    format!("listening on {}", val(line, "listen"))
                } else {
                    format!("host {}", val(line, "host"))
                };
                out.push_str(&format!(
                    "{role} {}  {place}  {addr}  pid {}\n",
                    val(line, "project"),
                    val(line, "pid")
                ));
            }
            "peer" => {
                let rtt = u32::try_from(num(line, "rtt_us")).unwrap_or(u32::MAX);
                out.push_str(&format!(
                    "  peer {} [{}] {}  rtt {}\n",
                    val(line, "name"),
                    val(line, "fpr"),
                    val(line, "state"),
                    view::fmt_rtt(rtt)
                ));
            }
            "pairing" => out.push_str(&format!(
                "  pairing request from {}, code {}\n",
                val(line, "name"),
                val(line, "sas")
            )),
            "stats" => out.push_str(&format!(
                "  files {}  commits {}  merged {}  refused {}  cache {} / {}  skew {} ms\n",
                view::fmt_count(num(line, "files")),
                view::fmt_count(num(line, "commits")),
                view::fmt_count(num(line, "merged")),
                view::fmt_count(num(line, "refused")),
                view::fmt_bytes(num(line, "cached_bytes")),
                view::fmt_bytes(num(line, "cache_cap")),
                val(line, "skew_ms"),
            )),
            "guest" => out.push_str(&format!(
                "  cache hits {}  misses {}  fetching {}\n",
                view::fmt_count(num(line, "hits")),
                view::fmt_count(num(line, "misses")),
                num(line, "inflight")
            )),
            "notice" => notices.push(format!(
                "  {} UTC  {:<9} {}\n",
                view::fmt_utc(num(line, "ts")),
                val(line, "kind"),
                val(line, "path")
            )),
            "hint" => out.push_str(&format!("  hint: {}\n", val(line, "text"))),
            _ => {}
        }
    }
    let skip = notices.len().saturating_sub(5);
    for n in notices.into_iter().skip(skip) {
        out.push_str(&n);
    }
    out
}

fn cmd_status(out: &Out) -> Result<u8, Coded> {
    let dirs = Dirs::discover().map_err(ctx("cannot locate the proj directories"))?;
    let reports: Vec<String> = dirs
        .ctl_sockets()
        .iter()
        .filter_map(|p| ctl::request(p, &CtlReq::Status).ok())
        .filter(|r| r.starts_with("session "))
        .collect();
    if out.json() {
        let objs: Vec<String> = reports.iter().map(|r| tui::report_json(r)).collect();
        println!("[{}]", objs.join(","));
    } else if reports.is_empty() {
        out.note("no running proj session");
    } else if out.styled() {
        out.block(&status_out::status(out, &reports));
    } else {
        let text: Vec<String> = reports.iter().map(|r| human_status(r)).collect();
        print!("{}", text.join("\n"));
    }
    Ok(if reports.is_empty() {
        EXIT_NOT_RUNNING
    } else {
        EXIT_OK
    })
}

// an install is update::run's, which prints its own progress lines
fn cmd_update(out: &Out, check: bool, version: Option<String>) -> Result<u8, Coded> {
    let json = out.json();
    if json || !out.styled() || (!check && version.is_some()) {
        return update::run(&update::Opts {
            check,
            version,
            json,
        });
    }
    let current_text = env!("CARGO_PKG_VERSION");
    let current = update::parse_version(current_text).ok_or_else(|| {
        coded(
            EXIT_FAIL,
            format!("cannot parse the running version {current_text}"),
        )
    })?;
    let latest = out.working("checking for updates", update::latest_version)?;
    let newer = update::parse_version(&latest).is_some_and(|l| l > current);
    if check {
        out.block(&local_out::update_check(out, current_text, &latest, newer));
        if let Some(hint) = update::app_hint() {
            out.block(&format!("{hint}\n"));
        }
        return Ok(if newer {
            EXIT_UPDATE_AVAILABLE
        } else {
            EXIT_OK
        });
    }
    if !newer {
        out.block(&local_out::up_to_date(out, current_text));
        return Ok(EXIT_OK);
    }
    update::run(&update::Opts {
        check,
        version,
        json: false,
    })
}

fn cmd_bench(path: Option<PathBuf>, quick: bool, json: bool) -> Result<u8, Coded> {
    let path = match path {
        Some(p) => Some(p),
        None => env::current_dir().ok(),
    };
    let rows = bench::run(&bench::Opts { path, quick }).map_err(ctx("benchmark failed"))?;
    if json {
        println!("{}", bench::render_json(&rows));
    } else {
        print!("{}", bench::render(&rows));
    }
    Ok(EXIT_OK)
}

#[cfg(test)]
mod tests {
    #[test]
    fn project_file_errors_reach_the_terminal_without_escapes() {
        let d = std::env::temp_dir().join(format!("proj-cli-warn-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(
            d.join(".proj"),
            "[cache]\ntools = [\"\\u001b]0;x\\u0007\"]\n",
        )
        .unwrap();
        let e = super::buildcache::load_config(&d).unwrap_err();
        assert!(
            e.contains('\u{1b}'),
            "the crafted name reaches the message: {e:?}"
        );
        let line = super::warn_line(&format!("ignoring .proj: {e}"));
        assert!(line.starts_with("proj: ignoring .proj: "));
        assert!(line.contains("unknown tool"));
        assert!(!line.chars().any(|c| c.is_control()), "{line:?}");
        let _ = std::fs::remove_dir_all(&d);
    }
    use super::*;
    use clap::CommandFactory;

    #[test]
    fn cli_definition_is_consistent() {
        Cli::command().debug_assert();
    }

    #[test]
    fn listen_help_names_the_real_default_port() {
        let mut c = Cli::command();
        let host = c.find_subcommand_mut("host").expect("host subcommand");
        let listen = host
            .get_arguments()
            .find(|a| a.get_id() == "listen")
            .and_then(|a| a.get_help())
            .map(ToString::to_string)
            .expect("listen help");
        assert!(
            listen.contains(&format!("0.0.0.0:{DEFAULT_PORT}]")),
            "{listen}"
        );
    }

    #[test]
    fn join_help_names_both_guest_platforms() {
        let c = Cli::command();
        let join = c.find_subcommand("join").expect("join subcommand");
        let about = join
            .get_about()
            .map(ToString::to_string)
            .expect("join about");
        assert!(
            about.contains("Linux")
                && about.contains("macOS")
                && about.contains("macFUSE")
                && about.contains("WinFsp")
        );
        assert!(AFTER_HELP.contains("Linux, macOS or Windows guest"));
    }

    #[test]
    fn parses_the_documented_commands() {
        let c = Cli::try_parse_from([
            "proj",
            "--no-tui",
            "join",
            "/mnt/p",
            "--connect",
            "10.0.0.2:9000",
            "--cache-size",
            "2G",
        ])
        .unwrap();
        assert!(c.no_tui);
        match c.cmd.expect("a subcommand") {
            Cmd::Join {
                mountpoint,
                connect,
                cache_size,
                ..
            } => {
                assert_eq!(mountpoint, Some(PathBuf::from("/mnt/p")));
                assert_eq!(connect.as_deref(), Some("10.0.0.2:9000"));
                assert_eq!(cache_size, Some(2 << 30));
            }
            other => panic!("{other:?}"),
        }
        assert!(Cli::try_parse_from(["proj", "join", "--cache-size", "1K"]).is_err());
        assert!(Cli::try_parse_from(["proj", "trust", "add", "k"]).is_err());
        assert!(Cli::try_parse_from(["proj", "trust", "add", "k", "--role", "guest"]).is_ok());
        match parse(&["trust", "reset-cloud", "web"]) {
            Cmd::Trust {
                cmd: TrustCmd::ResetCloud { project },
            } => assert_eq!(project, "web"),
            other => panic!("{other:?}"),
        }
        assert!(Cli::try_parse_from(["proj", "trust", "reset-cloud"]).is_err());
        assert!(
            Cli::try_parse_from(["proj", "host", ".", "--no-pair", "--listen", "127.0.0.1:0"])
                .is_ok()
        );
        assert!(Cli::try_parse_from(["proj", "status", "--json"]).is_ok());
        assert!(Cli::try_parse_from(["proj", "bench", "--quick"]).is_ok());
    }

    #[test]
    fn no_subcommand_parses_to_none_so_a_terminal_can_open_the_console() {
        assert!(Cli::try_parse_from(["proj"]).unwrap().cmd.is_none());
        assert!(
            Cli::try_parse_from(["proj", "--no-tui"])
                .unwrap()
                .cmd
                .is_none()
        );
        assert!(Cli::try_parse_from(["proj", "--bogus"]).is_err());
    }

    fn parse(args: &[&str]) -> Cmd {
        let mut v = vec!["proj"];
        v.extend_from_slice(args);
        Cli::try_parse_from(v).unwrap().cmd.expect("a subcommand")
    }

    #[test]
    fn parses_the_cloud_account_commands() {
        assert!(matches!(
            parse(&["login"]),
            Cmd::Login {
                url: None,
                enroll_stdin: false,
                name: None
            }
        ));
        assert!(matches!(
            parse(&["login", "--url", "http://localhost:3832"]),
            Cmd::Login { url: Some(_), .. }
        ));
        match parse(&["login", "--enroll-stdin", "--name", "box"]) {
            Cmd::Login {
                enroll_stdin, name, ..
            } => assert_eq!((enroll_stdin, name.as_deref()), (true, Some("box"))),
            other => panic!("{other:?}"),
        }
        assert!(matches!(parse(&["logout"]), Cmd::Logout));
        assert!(matches!(parse(&["whoami"]), Cmd::Whoami));
        assert!(matches!(parse(&["machines"]), Cmd::Machines { cmd: None }));
        match parse(&["machines", "revoke", "m_1"]) {
            Cmd::Machines {
                cmd: Some(MachinesCmd::Revoke { id }),
            } => assert_eq!(id, "m_1"),
            other => panic!("{other:?}"),
        }
        assert!(matches!(parse(&["projects"]), Cmd::Projects));
        assert!(matches!(parse(&["dash"]), Cmd::Dash));
        assert!(
            Cli::try_parse_from(["proj", "--no-tui", "dash"])
                .unwrap()
                .no_tui
        );
    }

    #[test]
    fn parses_the_sandbox_commands() {
        match parse(&[
            "sandbox",
            "up",
            "web",
            "--name",
            "b",
            "--cd",
            "--vcpus",
            "2",
            "--mem-mib",
            "2048",
        ]) {
            Cmd::Sandbox {
                cmd:
                    SandboxCmd::Up {
                        project,
                        name,
                        cd,
                        vcpus,
                        mem_mib,
                        mount,
                        ..
                    },
            } => {
                assert_eq!(project.as_deref(), Some("web"));
                assert_eq!(name.as_deref(), Some("b"));
                assert_eq!(
                    (cd, vcpus, mem_mib, mount),
                    (true, Some(2), Some(2048), None)
                );
            }
            other => panic!("{other:?}"),
        }
        assert!(matches!(
            parse(&["sandbox", "up"]),
            Cmd::Sandbox {
                cmd: SandboxCmd::Up { project: None, .. }
            }
        ));
        assert!(Cli::try_parse_from(["proj", "sandbox", "up", "--vcpus", "2"]).is_err());
        assert!(Cli::try_parse_from(["proj", "sandbox", "up", "--mem-mib", "512"]).is_err());
        assert!(
            Cli::try_parse_from(["proj", "sandbox", "up", "--mount", "~/code", "--cd"]).is_ok()
        );
        assert!(matches!(
            parse(&["sandbox", "ls"]),
            Cmd::Sandbox {
                cmd: SandboxCmd::Ls
            }
        ));
        match parse(&["sandbox", "down", "b", "--pause", "-y"]) {
            Cmd::Sandbox {
                cmd:
                    SandboxCmd::Down {
                        name,
                        delete,
                        pause,
                        keep,
                        yes,
                    },
            } => assert_eq!(
                (name.as_str(), delete, pause, keep, yes),
                ("b", false, true, false, true)
            ),
            other => panic!("{other:?}"),
        }
        assert!(
            Cli::try_parse_from(["proj", "sandbox", "down", "b", "--delete", "--keep"]).is_err()
        );
        assert!(Cli::try_parse_from(["proj", "sandbox", "down"]).is_err());
        match parse(&["sandbox", "rm", "b", "--yes"]) {
            Cmd::Sandbox {
                cmd: SandboxCmd::Rm { name, yes },
            } => assert_eq!((name.as_str(), yes), ("b", true)),
            other => panic!("{other:?}"),
        }
        for (arg, want) in [("set", 0), ("rm", 1), ("status", 2)] {
            let got = match parse(&["sandbox", "key", arg]) {
                Cmd::Sandbox {
                    cmd: SandboxCmd::Key { cmd },
                } => match cmd {
                    SandboxKeyCmd::Set => 0,
                    SandboxKeyCmd::Rm => 1,
                    SandboxKeyCmd::Status => 2,
                },
                other => panic!("{other:?}"),
            };
            assert_eq!(got, want, "{arg}");
        }
        assert!(supports_json(&parse(&["sandbox", "ls"])));
        assert!(!supports_json(&parse(&["sandbox", "up"])));
        assert!(Cli::try_parse_from(["proj", "sandbox", "exec", "b", "--", "ls"]).is_err());
    }

    #[test]
    fn a_rejected_enrollment_key_exits_with_the_auth_code() {
        assert_eq!(
            login_coded(LoginError::Rejected("refused".into())).code,
            EXIT_AUTH
        );
    }

    #[test]
    fn parses_project_commands() {
        match parse(&["cloud", "create", "web", "--relay"]) {
            Cmd::Cloud {
                cmd: CloudCmd::Create { name, relay },
            } => assert_eq!((name.as_str(), relay), ("web", true)),
            other => panic!("{other:?}"),
        }
        match parse(&["cloud", "delete", "web", "-y"]) {
            Cmd::Cloud {
                cmd: CloudCmd::Delete { yes, .. },
            } => assert!(yes),
            other => panic!("{other:?}"),
        }
        match parse(&["cloud", "push", "web", "./src"]) {
            Cmd::Cloud {
                cmd: CloudCmd::Push { name, path },
            } => {
                assert_eq!((name.as_str(), path), ("web", Some(PathBuf::from("./src"))));
            }
            other => panic!("{other:?}"),
        }
        assert!(Cli::try_parse_from(["proj", "cloud", "push"]).is_err());
        match parse(&["share", "web", "a@b.c", "--role", "editor"]) {
            Cmd::Share {
                project,
                email,
                role,
            } => {
                assert_eq!(
                    (project.as_str(), email.as_deref(), role),
                    ("web", Some("a@b.c"), ShareRole::Editor)
                );
            }
            other => panic!("{other:?}"),
        }
        assert!(matches!(
            parse(&["share", "web"]),
            Cmd::Share {
                email: None,
                role: ShareRole::Viewer,
                ..
            }
        ));
        assert!(Cli::try_parse_from(["proj", "share", "web", "a@b.c", "--role", "owner"]).is_err());
        assert!(matches!(
            parse(&["unshare", "web", "a@b.c"]),
            Cmd::Unshare { .. }
        ));
    }

    #[test]
    fn parses_host_and_join_cloud_forms() {
        match parse(&["host", "--cloud"]) {
            Cmd::Host { cloud, path, .. } => assert_eq!((cloud.as_deref(), path), (Some(""), None)),
            other => panic!("{other:?}"),
        }
        match parse(&["host", "--cloud", "web", "/src/web"]) {
            Cmd::Host { cloud, path, .. } => {
                assert_eq!(
                    (cloud.as_deref(), path),
                    (Some("web"), Some(PathBuf::from("/src/web")))
                );
            }
            other => panic!("{other:?}"),
        }
        match parse(&["host", "/src/web", "--cloud"]) {
            Cmd::Host { cloud, path, .. } => assert_eq!(
                (cloud.as_deref(), path),
                (Some(""), Some(PathBuf::from("/src/web")))
            ),
            other => panic!("{other:?}"),
        }
        assert!(Cli::try_parse_from(["proj", "host", "--cloud", "--no-pair"]).is_err());
        match parse(&["join", "--cloud", "web", "/mnt/web"]) {
            Cmd::Join {
                cloud, mountpoint, ..
            } => {
                assert_eq!(
                    (cloud.as_deref(), mountpoint),
                    (Some("web"), Some(PathBuf::from("/mnt/web")))
                );
            }
            other => panic!("{other:?}"),
        }
        assert!(
            Cli::try_parse_from(["proj", "join", "--cloud", "web", "--connect", "1.2.3.4"])
                .is_err()
        );
        assert!(matches!(parse(&["host"]), Cmd::Host { cloud: None, .. }));
        assert!(matches!(parse(&["join"]), Cmd::Join { cloud: None, .. }));
    }

    #[test]
    fn parses_cache_and_run_commands() {
        assert!(matches!(
            parse(&["cache", "token"]),
            Cmd::Cache {
                cmd: CacheCmd::Token { cmd: None }
            }
        ));
        assert!(matches!(
            parse(&["cache", "token", "create", "ci"]),
            Cmd::Cache {
                cmd: CacheCmd::Token {
                    cmd: Some(TokenCmd::Create { .. })
                }
            }
        ));
        assert!(matches!(
            parse(&["cache", "token", "revoke", "t1"]),
            Cmd::Cache {
                cmd: CacheCmd::Token {
                    cmd: Some(TokenCmd::Revoke { .. })
                }
            }
        ));
        match parse(&["run", "cargo", "build", "--release"]) {
            Cmd::Run { cmd, plain } => {
                assert_eq!(cmd, ["cargo", "build", "--release"]);
                assert!(!plain);
            }
            other => panic!("{other:?}"),
        }
        match parse(&["run", "--plain", "make", "-j4"]) {
            Cmd::Run { cmd, plain } => assert_eq!(
                (cmd, plain),
                (vec!["make".to_owned(), "-j4".to_owned()], true)
            ),
            other => panic!("{other:?}"),
        }
        match parse(&["run", "make", "--plain"]) {
            Cmd::Run { cmd, plain } => assert_eq!(
                (cmd, plain),
                (vec!["make".to_owned(), "--plain".to_owned()], false),
                "flags after the command belong to it"
            ),
            other => panic!("{other:?}"),
        }
        assert!(Cli::try_parse_from(["proj", "run"]).is_err());
        assert!(matches!(parse(&["shell"]), Cmd::Shell));
        assert!(matches!(
            parse(&["env", "--shell", "fish"]),
            Cmd::Env { shell: Some(_) }
        ));
        assert!(matches!(parse(&["gocache"]), Cmd::Gocache));
    }

    #[test]
    fn ram_flag_overrides_the_proj_file() {
        let file = |ram, max| buildcache::Config {
            ram,
            ram_max: max,
            ..buildcache::Config::default()
        };
        assert_eq!(resolve_ram(None, None), Ok(Ram::Off));
        assert_eq!(resolve_ram(Some(""), None), Ok(Ram::Auto));
        assert_eq!(resolve_ram(Some("4G"), None), Ok(Ram::Size(4 << 30)));
        assert!(resolve_ram(Some("1K"), None).is_err());
        assert_eq!(
            resolve_ram(None, Some(&file(Some(true), None))),
            Ok(Ram::Auto)
        );
        assert_eq!(
            resolve_ram(None, Some(&file(Some(true), Some(8 << 30)))),
            Ok(Ram::Size(8 << 30))
        );
        assert_eq!(
            resolve_ram(None, Some(&file(Some(false), Some(8 << 30)))),
            Ok(Ram::Off)
        );
        assert_eq!(
            resolve_ram(Some("2G"), Some(&file(Some(false), None))),
            Ok(Ram::Size(2 << 30))
        );
        assert!(
            matches!(parse(&["join", "--ram"]), Cmd::Join { ram: Some(r), .. } if r.is_empty())
        );
        assert!(
            matches!(parse(&["join", "--ram=4G"]), Cmd::Join { ram: Some(r), .. } if r == "4G")
        );
    }

    #[test]
    fn the_central_ram_default_sits_below_the_flag_and_proj() {
        let file = |ram, max| buildcache::Config {
            ram,
            ram_max: max,
            ..buildcache::Config::default()
        };
        let central = (Some(true), Some(4 << 30));
        assert_eq!(
            resolve_ram_layered(None, None, central),
            Ok(Ram::Size(4 << 30))
        );
        assert_eq!(
            resolve_ram_layered(None, None, (Some(true), None)),
            Ok(Ram::Auto)
        );
        assert_eq!(
            resolve_ram_layered(None, None, (Some(false), Some(4 << 30))),
            Ok(Ram::Off)
        );
        assert_eq!(
            resolve_ram_layered(None, Some(&buildcache::Config::default()), central),
            Ok(Ram::Size(4 << 30))
        );
        assert_eq!(
            resolve_ram_layered(None, Some(&file(Some(false), None)), central),
            Ok(Ram::Off)
        );
        assert_eq!(
            resolve_ram_layered(None, Some(&file(None, Some(8 << 30))), (Some(false), None)),
            Ok(Ram::Size(8 << 30))
        );
        assert_eq!(
            resolve_ram_layered(Some("2G"), Some(&file(Some(false), None)), central),
            Ok(Ram::Size(2 << 30))
        );
        assert_eq!(
            resolve_ram_layered(Some(""), None, (Some(false), None)),
            Ok(Ram::Auto)
        );
        assert_eq!(resolve_ram_layered(None, None, (None, None)), Ok(Ram::Off));
    }

    #[test]
    fn join_flags_fall_back_to_the_central_config() {
        let join = |extra: &[&str]| {
            let mut v = vec!["join"];
            v.extend_from_slice(extra);
            match parse(&v) {
                Cmd::Join {
                    allow_other,
                    cache_size,
                    all_interfaces,
                    ..
                } => JoinArgs {
                    mountpoint: None,
                    connect: None,
                    host: None,
                    repair: false,
                    allow_other,
                    cache_size,
                    name: None,
                    all_interfaces,
                    ram: None,
                },
                other => panic!("{other:?}"),
            }
        };
        let mut s = Settings::default();
        s.set("mount.allow_other", "true").unwrap();
        s.set("network.all_interfaces", "true").unwrap();
        s.set("cache.size", "3G").unwrap();
        let mut a = join(&[]);
        apply_join_defaults(&mut a, &s);
        assert!(a.allow_other && a.all_interfaces);
        assert_eq!(a.cache_size, Some(3 << 30));
        let mut a = join(&["--cache-size", "1G"]);
        apply_join_defaults(&mut a, &s);
        assert_eq!(a.cache_size, Some(1 << 30));
        let mut a = join(&[]);
        apply_join_defaults(&mut a, &Settings::default());
        assert!(!a.allow_other && !a.all_interfaces && a.cache_size.is_none());
    }

    #[test]
    fn parses_config_skills_and_link_commands() {
        assert!(matches!(
            parse(&["config", "path"]),
            Cmd::Config {
                cmd: ConfigCmd::Path
            }
        ));
        assert!(matches!(
            parse(&["config", "edit"]),
            Cmd::Config {
                cmd: ConfigCmd::Edit
            }
        ));
        assert!(matches!(
            parse(&["config", "list", "--json"]),
            Cmd::Config {
                cmd: ConfigCmd::List
            }
        ));
        match parse(&["config", "set", "cache.ram_max", "4G"]) {
            Cmd::Config {
                cmd: ConfigCmd::Set { key, value },
            } => assert_eq!((key.as_str(), value.as_str()), ("cache.ram_max", "4G")),
            other => panic!("{other:?}"),
        }
        assert!(matches!(
            parse(&["config", "get", "server"]),
            Cmd::Config {
                cmd: ConfigCmd::Get { .. }
            }
        ));
        assert!(matches!(
            parse(&["config", "unset", "server"]),
            Cmd::Config {
                cmd: ConfigCmd::Unset { .. }
            }
        ));
        assert!(Cli::try_parse_from(["proj", "config", "set", "server"]).is_err());
        match parse(&["skills", "install", "--claude", "--force"]) {
            Cmd::Skills {
                cmd:
                    SkillsCmd::Install {
                        claude,
                        codex,
                        all,
                        force,
                    },
            } => {
                assert_eq!((claude, codex, all, force), (true, false, false, true));
            }
            other => panic!("{other:?}"),
        }
        assert!(matches!(
            parse(&["skills", "install", "--all"]),
            Cmd::Skills {
                cmd: SkillsCmd::Install { all: true, .. }
            }
        ));
        assert!(matches!(
            parse(&["skills", "uninstall"]),
            Cmd::Skills {
                cmd: SkillsCmd::Uninstall { .. }
            }
        ));
        assert!(matches!(
            parse(&["skills", "path"]),
            Cmd::Skills {
                cmd: SkillsCmd::Path
            }
        ));
        match parse(&["link", "web", "/src/web"]) {
            Cmd::Link { project, path } => assert_eq!(
                (project.as_str(), path),
                ("web", Some(PathBuf::from("/src/web")))
            ),
            other => panic!("{other:?}"),
        }
        assert!(matches!(
            parse(&["link", "web"]),
            Cmd::Link { path: None, .. }
        ));
        assert!(matches!(parse(&["unlink"]), Cmd::Unlink { path: None }));
        assert!(matches!(parse(&["links", "--json"]), Cmd::Links));
        assert!(Cli::try_parse_from(["proj", "link"]).is_err());
    }

    #[test]
    fn json_is_a_global_flag_before_or_after_the_command() {
        for args in [
            &["--json", "links"][..],
            &["links", "--json"],
            &["doctor", "--json"],
            &["status", "--json"],
            &["config", "list", "--json"],
            &["bench", "--json"],
            &["whoami", "--json"],
        ] {
            let mut v = vec!["proj"];
            v.extend_from_slice(args);
            assert!(Cli::try_parse_from(v).unwrap().json, "{args:?}");
        }
        assert!(!Cli::try_parse_from(["proj", "links"]).unwrap().json);
    }

    #[test]
    fn json_is_accepted_only_where_a_command_has_data() {
        for args in [
            &["whoami"][..],
            &["machines"],
            &["projects"],
            &["cache", "token"],
            &["config", "list"],
            &["links"],
            &["doctor"],
            &["status"],
            &["bench"],
            &["update"],
            &["update", "--check"],
        ] {
            assert!(supports_json(&parse(args)), "{args:?}");
        }
        for args in [
            &["login"][..],
            &["logout"],
            &["machines", "revoke", "x"],
            &["cache", "token", "create", "ci"],
            &["config", "get", "server"],
            &["key", "show"],
            &["env"],
            &["cloud", "create", "web"],
        ] {
            assert!(!supports_json(&parse(args)), "{args:?}");
        }
    }

    #[test]
    fn login_failures_keep_their_exit_codes() {
        let none = login_coded(LoginError::NoEndpoint {
            path: "/api/auth/device/code",
            status: 404,
        });
        assert_eq!(none.code, EXIT_ENV);
        assert_eq!(
            login_coded(LoginError::Unreachable("refused".into())).code,
            EXIT_ENV
        );
        assert_eq!(login_coded(LoginError::Network("x".into())).code, EXIT_ENV);
        assert_eq!(login_coded(LoginError::Denied).code, EXIT_AUTH);
    }

    #[test]
    fn cloud_errors_map_to_exit_codes() {
        assert_eq!(api_coded(ApiError::NotSignedIn).code, EXIT_ENV);
        assert!(api_coded(ApiError::NotSignedIn).msg.contains("proj login"));
        let plan = api_coded(ApiError::PlanRequired {
            pricing: "https://proj.sh/pricing".into(),
        });
        assert_eq!(plan.code, EXIT_AUTH);
        assert!(plan.msg.contains("subscribe"));
        assert_eq!(
            api_coded(ApiError::NotFound("x".into())).code,
            EXIT_NO_MATCH
        );
        assert_eq!(url_host("https://proj.sh/"), "proj.sh");
    }

    fn machine(id: &str, name: &str) -> MachineInfo {
        MachineInfo {
            id: id.into(),
            name: name.into(),
            os: String::new(),
            arch: String::new(),
            created_at: String::new(),
            last_seen_at: None,
            current: false,
        }
    }

    #[test]
    fn machines_resolve_by_id_prefix_or_name() {
        let all = vec![machine("abcd1234", "laptop"), machine("abef5678", "vm")];
        assert_eq!(pick_machine(&all, "abcd1234").unwrap().name, "laptop");
        assert_eq!(pick_machine(&all, "abcd").unwrap().name, "laptop");
        assert_eq!(pick_machine(&all, "vm").unwrap().id, "abef5678");
        assert_eq!(pick_machine(&all, "ab").unwrap_err().code, EXIT_NO_MATCH);
        assert_eq!(pick_machine(&all, "zzzz").unwrap_err().code, EXIT_NO_MATCH);
    }

    #[test]
    fn parses_the_update_flags() {
        match Cli::try_parse_from(["proj", "update"])
            .unwrap()
            .cmd
            .unwrap()
        {
            Cmd::Update { check, version } => assert_eq!((check, version), (false, None)),
            other => panic!("{other:?}"),
        }
        match Cli::try_parse_from(["proj", "update", "--check"])
            .unwrap()
            .cmd
            .unwrap()
        {
            Cmd::Update { check, version } => assert_eq!((check, version), (true, None)),
            other => panic!("{other:?}"),
        }
        match Cli::try_parse_from(["proj", "update", "--version", "v0.1.0"])
            .unwrap()
            .cmd
            .unwrap()
        {
            Cmd::Update { check, version } => {
                assert_eq!((check, version.as_deref()), (false, Some("v0.1.0")));
            }
            other => panic!("{other:?}"),
        }
        assert!(Cli::try_parse_from(["proj", "update", "--check", "--version", "1.0.0"]).is_err());
        assert!(Cli::try_parse_from(["proj", "update", "--version"]).is_err());
    }

    #[test]
    fn resolves_connect_targets() {
        assert_eq!(
            resolve_addr("10.1.2.3:99"),
            Ok("10.1.2.3:99".parse().unwrap())
        );
        assert_eq!(
            resolve_addr("10.1.2.3"),
            Ok(SocketAddr::new("10.1.2.3".parse().unwrap(), DEFAULT_PORT))
        );
        assert_eq!(
            resolve_addr("[::1]"),
            Ok(SocketAddr::new("::1".parse().unwrap(), DEFAULT_PORT))
        );
        assert_eq!(
            resolve_addr("::1"),
            Ok(SocketAddr::new("::1".parse().unwrap(), DEFAULT_PORT))
        );
        assert_eq!(resolve_addr("localhost:5").map(|a| a.port()), Ok(5));
    }

    #[test]
    fn exit_codes_survive_worker_errors() {
        let c = Coded::from(coded_io(EXIT_ENV, "mount point busy"));
        assert_eq!((c.code, c.msg.as_str()), (EXIT_ENV, "mount point busy"));
        assert_eq!(
            Coded::from(io::Error::from(io::ErrorKind::PermissionDenied)).code,
            EXIT_AUTH
        );
        assert_eq!(Coded::from(io::Error::other("x")).code, EXIT_FAIL);
    }

    #[test]
    fn human_status_cleans_peer_strings() {
        let r = "session role=host pid=1 project=p root=/r listen=0.0.0.0:1\npeer id=1 name=a%1B%5B2Jb fpr=00 state=live rtt_us=2000\n";
        let h = human_status(r);
        assert!(h.contains("peer a[2Jb"), "{h}");
        assert!(!h.contains('\x1b'));
    }
}
