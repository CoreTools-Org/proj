use crate::cloud::uplink::{self, Uplink, UplinkCfg};
use crate::cloud::{
    self, Account, CloudCfg,
    api::{ApiError, MachineInfo, ProjectMode},
    buildcache,
    dialer::{CloudDialer, Pins},
    login::{self, LoginError},
    push,
    relay_host::{self, RelayCfg},
    sandbox::{self, Choice, UpArgs},
    secret, session,
};
use crate::config::{self, DEFAULT_PORT, Dirs, GuestCfg};
use crate::crypto::approvals::{self, Approvals};
use crate::crypto::trust::{self, Identity, PeerKey, PublicKeys, Trust, TrustEntry};
use crate::ctl::{self, Answer, CtlReq, SessionReq};
use crate::guest::{
    hub::{self, JoinSpec},
    padded::{self, Place},
};
use crate::host::{HostCfg, HostCtl};
use crate::net::conn::{Dial, Dialer, NetError, TcpDialer};
use crate::net::discover::{self, Found, HostAd};
use crate::output::{
    Out, account as acct_out, checks as checks_out, live::Tick, local as local_out,
    status as status_out,
};
use crate::peer::{
    RelayHost, Transport,
    live::{NodeSpec, lan_project_in},
};
use crate::proto::{
    Name, PROTO,
    hs::{Ceiling, HsHello, Role},
};
use crate::settings::{self, Settings};
use crate::sys::pad_table;
use crate::tui::{
    self, FoundHost, UiBus, UiCmd,
    app::{
        self, Launch,
        route::{Route, StartFn, StartReq, Started},
    },
    view,
};
use crate::{
    bench, detach, doctor, links,
    loops::{Here, Joining},
    project_ctx, settle, skills, update,
};
use clap::{ArgGroup, Args, CommandFactory, Parser, Subcommand, ValueEnum, error::ErrorKind};
use crossbeam_channel::{Receiver, Sender, bounded, never, select};
#[cfg(unix)]
use std::process::Stdio;
use std::{
    env,
    ffi::OsString,
    fmt, fs,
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
Such a session ends with its command; `proj host --detach` keeps a host running, and
`proj pending`, `accept`, `reject`, `logs` and `stop` work it from other commands.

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
        help = "Print the result as JSON and nothing else (whoami, machines, projects, cache token, config list, links, sandbox, share, cloud push, login, sync, doctor, status, host --detach, pending, accept, reject, stop, bench, exec, jobs, shared; streams are one JSON object per line). A command that fails prints one {\"error\":{code,message,retryable}} object"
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
        #[arg(
            long,
            value_name = "NAME",
            num_args = 0..=1,
            default_missing_value = "",
            conflicts_with_all = ["no_pair", "listen", "no_mdns", "all_interfaces", "cloud", "offline"],
            help = "Take a running lan host online too, as a cloud relay project, so cloud-only machines such as sandboxes can join; lan guests stay connected [NAME or PATH picks the host; default: the one for this directory, else the only one running; needs `proj login`]"
        )]
        upgrade: Option<String>,
        #[arg(
            long,
            value_name = "NAME",
            num_args = 0..=1,
            default_missing_value = "",
            conflicts_with_all = ["no_pair", "listen", "no_mdns", "all_interfaces", "cloud", "upgrade"],
            help = "Take a running host's cloud front down and delete its relay project; the lan host and its guests keep running [NAME or PATH picks the host as for --upgrade]"
        )]
        offline: Option<String>,
        #[arg(
            long,
            conflicts_with_all = ["upgrade", "offline"],
            help = "Keep hosting after this command returns: the session runs in a process of its own, writes to a log (`proj logs`) and ends with `proj stop`; a signal releases a relay project instead of deleting it"
        )]
        detach: bool,
        // the two processes `--detach` starts; the value is the file the session reports through
        #[arg(long, hide = true, value_name = "REPORT", conflicts_with = "detach")]
        detach_launch: Option<PathBuf>,
        #[arg(
            long,
            hide = true,
            value_name = "REPORT",
            conflicts_with_all = ["detach", "detach_launch"]
        )]
        detached: Option<PathBuf>,
    },
    #[command(
        about = "Stop a host running on this machine, as quitting it does: a relay project and its shares are deleted"
    )]
    Stop {
        #[arg(
            value_name = "PROJECT",
            help = "Project name or root [default: the host for this directory, else the only one running]"
        )]
        project: Option<String>,
        #[arg(
            long,
            help = "Keep the relay project: hosting it again within 24 hours takes back the same id and its shares"
        )]
        keep: bool,
    },
    #[command(about = "Print the log of a detached host")]
    Logs {
        #[arg(
            value_name = "PROJECT",
            help = "Project name or root [default: the host for this directory, else the only one running]"
        )]
        project: Option<String>,
        #[arg(short = 'f', long, help = "Keep printing until the host ends")]
        follow: bool,
    },
    #[command(
        about = "List the pairing and approval requests of the hosts running on this machine"
    )]
    Pending,
    #[command(
        about = "Accept a request listed by `proj pending`; the user decides this, after comparing the code"
    )]
    Accept {
        #[arg(value_name = "ID")]
        id: String,
        #[arg(value_enum, help = "Access to give [default: what the request shows]")]
        role: Option<ShareRole>,
        #[arg(
            long,
            conflicts_with = "role",
            help = "An exec request: let this caller run the same command again without asking"
        )]
        remember: bool,
    },
    #[command(about = "Reject a request listed by `proj pending`")]
    Reject {
        #[arg(value_name = "ID")]
        id: String,
        #[arg(
            long,
            help = "Also deny the machine (a relay pairing) or the caller (an exec request) from now on"
        )]
        forever: bool,
    },
    #[command(
        about = "Join a host and mount its project (Linux with FUSE, macOS with FSKit or macFUSE 5.5 or later, Windows with WinFsp)"
    )]
    Join {
        #[arg(
            value_name = "MOUNTPOINT",
            help = "Empty directory to mount on [default: ./<project>; on Windows the project is a folder of the base ./<project>, see --into]"
        )]
        mountpoint: Option<PathBuf>,
        #[arg(
            long,
            value_name = "DIR",
            conflicts_with = "mountpoint",
            help = "Windows: mount a base at DIR (or a drive such as X:) and show the project as the folder DIR\\<project>, so tools get an ordinary working directory; a second join into the same DIR shows its project in the terminal that owns it",
            long_help = "Windows: mount a base volume at DIR (or at a drive such as X:) and show the project as the folder DIR\\<project>, so tools get an ordinary working directory instead of a mount point.\nA second `proj join --into DIR` (or a plain `proj join` whose base is already mounted) hands its project to the terminal that owns the base and shows it in full on its own screen.\nQuitting the owning terminal unmounts the base and ends every project in it; quitting another terminal detaches only its project.\nWithout MOUNTPOINT and --into, Windows joins into the base ./<project>."
        )]
        into: Option<PathBuf>,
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
    #[command(
        about = "Run a command, with the build cache wired in through environment variables when it is enabled"
    )]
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
    #[command(about = "Start a shell, with the build cache wired in when it is enabled")]
    Shell,
    #[command(
        about = "Print build cache exports for the current directory when the cache is enabled (for direnv)"
    )]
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
    #[command(
        about = "Forget a paired peer by name or fingerprint and drop its live session; a relay host denies the key, and every machine it vouched for, until `proj trust allow`, and also denies machines it never approved"
    )]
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
        about = "Wait until every edit made on this machine so far has reached the host",
        after_help = "For a joined project (LAN or cloud) this covers writes, deletes and renames made before the call,\nincluding files still open. It does not cover files kept only on this machine (target/, node_modules/\nand the like) or what the host then passes on to other guests. A hosting session's files are the\nproject itself, so it has nothing to deliver. Writes still in the kernel are flushed first on\nLinux and macOS; on Windows a file's writes count once it is closed or flushed.\n\nExit codes: 0 delivered, 1 still waiting at the timeout or refused, 5 no running session."
    )]
    Sync {
        #[arg(
            value_name = "PROJECT",
            help = "Project name or root [default: the session for this directory, else the only one running]"
        )]
        project: Option<String>,
        #[arg(
            long,
            value_name = "SECONDS",
            default_value_t = 60,
            help = "How long to wait; 0 checks once"
        )]
        timeout: u64,
    },
    #[command(
        about = "Print a shell completion script",
        after_help = "Install by saving the output where the shell looks for completions, for example:\n  proj completions bash > ~/.local/share/bash-completion/completions/proj\n  proj completions zsh > \"${fpath[1]}/_proj\"\n  proj completions fish > ~/.config/fish/completions/proj.fish\n  proj completions powershell >> $PROFILE\n  proj completions elvish >> ~/.config/elvish/rc.elv"
    )]
    Completions {
        #[arg(value_enum, value_name = "SHELL")]
        shell: clap_complete::Shell,
    },
    #[command(
        about = "Run a command on another machine of the project; the command follows `--` (or use --shell)",
        args_conflicts_with_subcommands = true,
        subcommand_negates_reqs = true
    )]
    Exec {
        #[command(subcommand)]
        cmd: Option<ExecCmd>,
        #[command(flatten)]
        run: ExecRun,
    },
    #[command(
        about = "List the jobs run on this machine, or this machine's jobs on another one, and steer them",
        args_conflicts_with_subcommands = true
    )]
    Jobs {
        #[command(subcommand)]
        cmd: Option<JobsCmd>,
        #[arg(
            long,
            value_name = "M",
            conflicts_with = "all",
            help = "Jobs this machine started on machine M"
        )]
        on: Option<String>,
        #[arg(
            long,
            help = "Jobs on this machine and this machine's jobs on every approved machine online"
        )]
        all: bool,
        #[arg(
            long,
            global = true,
            value_name = "PROJECT",
            help = "Project name or id [default: the session or link around the current directory]"
        )]
        project: Option<String>,
    },
    #[command(
        about = "Files shared between the machines of a project (not in the mount; cloud projects need the owner's cache plan)"
    )]
    Shared {
        #[command(subcommand)]
        cmd: SharedSub,
        #[arg(
            long,
            global = true,
            value_name = "PROJECT",
            help = "Project name or id [default: the session or link around the current directory]"
        )]
        project: Option<String>,
    },
    #[command(
        about = "Install the latest proj release over this binary, or over the whole Proj app when proj runs from it (checked against the release's signed manifest)"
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
    #[command(
        about = "Trust a pre-shared peer key (the proj-pub3: line of `proj key show --export` on the other machine)"
    )]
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
    #[command(about = "List trusted peers, and the machines a relay host approved or denied")]
    List,
    #[command(
        about = "Lift the deny on a machine a relay host revoked; it attaches again only after a fresh approval by its code"
    )]
    Allow {
        #[arg(
            value_name = "SELECTOR",
            help = "Machine name, fingerprint prefix (4+ hex digits) or full key"
        )]
        selector: String,
    },
    #[command(
        name = "pin-host",
        about = "Pin the key of a relay host machine for an account, so joins of its projects need no code (`proj sandbox up` runs this in a box)"
    )]
    PinHost {
        #[arg(value_name = "ACCOUNT", help = "User id of the proj account")]
        account: String,
        #[arg(value_name = "MACHINE", help = "Machine id of the relay host")]
        machine: String,
        #[arg(
            value_name = "KEY",
            help = "The host's proj-pub3: line from `proj key show --export`"
        )]
        key: String,
    },
    #[command(
        name = "reset-cloud",
        about = "Forget the pinned host key of a cloud project and the host machine a relay project was verified with, so the next connect pins the key the server reports"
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
        #[arg(long, value_name = "N", requires = "mem_mib", value_parser = clap::value_parser!(u32).range(1..), help = "Virtual CPUs (with --mem-mib; the plan's default size otherwise; `proj sandbox options` lists the sizes your plan allows)")]
        vcpus: Option<u32>,
        #[arg(long, value_name = "MIB", requires = "vcpus", value_parser = clap::value_parser!(u32).range(1..), help = "Memory in MiB (with --vcpus)")]
        mem_mib: Option<u32>,
        #[arg(
            long,
            value_name = "TEMPLATE[@VERSION]",
            conflicts_with = "snapshot",
            help = "Start a new box from a built-in template, its latest version unless one is given [default: agent-browser; `proj sandbox options` lists what your plan offers]"
        )]
        template: Option<String>,
        #[arg(
            long,
            value_name = "SNAPSHOT",
            conflicts_with = "template",
            help = "Start a new box from one of your snapshots, by id or name (it must be ready) [`proj sandbox options` lists them]"
        )]
        snapshot: Option<String>,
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
        about = "Show the sizes, templates and ready snapshots a new box may start from on your instabox plan"
    )]
    Options,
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
    #[command(
        about = "The project's machines online now, with their load (from the running session)"
    )]
    Live {
        #[arg(
            long,
            value_name = "PROJECT",
            help = "Project name or id [default: the session around the current directory]"
        )]
        project: Option<String>,
    },
    #[command(
        about = "What one online machine reports about itself, asked over an end-to-end session"
    )]
    Show {
        #[arg(
            value_name = "M",
            help = "Machine id, key id, unique name, or a 4+ character id or fingerprint prefix"
        )]
        machine: String,
        #[arg(
            long,
            value_name = "PROJECT",
            help = "Project name or id [default: the session around the current directory]"
        )]
        project: Option<String>,
    },
}

#[derive(Args, Debug)]
#[command(group(ArgGroup::new("command").required(true).args(["argv", "shell"])))]
pub struct ExecRun {
    #[arg(
        long,
        value_name = "M|auto",
        required = true,
        help = "Target machine (id, key id, unique name or 4+ character prefix), or auto to place the job"
    )]
    pub on: Option<String>,
    #[arg(
        long,
        value_name = "OS",
        help = "With --on auto: only machines running this os (linux, macos, windows)"
    )]
    pub os: Option<String>,
    #[arg(
        long,
        value_name = "ARCH",
        help = "With --on auto: only machines of this architecture (x86_64, aarch64)"
    )]
    pub arch: Option<String>,
    #[arg(long, help = "With --on auto: this machine may take the job too")]
    pub include_self: bool,
    #[arg(
        short = 'd',
        long,
        conflicts_with = "interactive",
        help = "Start the job and print its reference instead of attaching"
    )]
    pub detach: bool,
    #[arg(short = 'i', long, help = "Send this terminal's stdin to the job")]
    pub interactive: bool,
    #[arg(
        long,
        help = "Run the job on a pseudo-terminal (not on Windows targets)"
    )]
    pub pty: bool,
    #[arg(
        long,
        value_name = "REL",
        help = "Working directory relative to the project root [default: the current directory's place in the project]"
    )]
    pub cwd: Option<String>,
    #[arg(
        long = "env",
        value_name = "K=V",
        help = "Set a variable the target's policy lets callers set (repeatable)"
    )]
    pub env: Vec<String>,
    #[arg(long, value_name = "L", help = "A label shown in job lists")]
    pub label: Option<String>,
    #[arg(
        long,
        value_name = "D",
        help = "Wall-clock limit such as 30m (the target's policy caps it)"
    )]
    pub timeout: Option<String>,
    #[arg(long, value_name = "D", help = "CPU time limit such as 10m")]
    pub cpu: Option<String>,
    #[arg(
        long,
        value_name = "SIZE",
        help = "Memory limit such as 2G (Linux and Windows targets)"
    )]
    pub mem: Option<String>,
    #[arg(
        long,
        value_name = "STRING",
        help = "One shell command line instead of an argv; the target allows only exact listed strings"
    )]
    pub shell: Option<String>,
    #[arg(
        long,
        help = "Print the target's output as it is, escape sequences included, even on a terminal"
    )]
    pub raw: bool,
    #[arg(
        long,
        value_name = "PROJECT",
        help = "Project name or id [default: the session around the current directory]"
    )]
    pub project: Option<String>,
    #[arg(
        last = true,
        value_name = "ARGV",
        help = "The command and its arguments, after `--`"
    )]
    pub argv: Vec<String>,
}

#[derive(Subcommand, Debug)]
pub enum ExecCmd {
    #[command(
        about = "Who may run what on this machine (the local exec-policy.toml; never changed over the network)"
    )]
    Policy {
        #[command(subcommand)]
        cmd: PolicyCmd,
    },
}

#[derive(Subcommand, Debug)]
pub enum PolicyCmd {
    #[command(about = "Print the policy in force")]
    Show,
    #[command(about = "Set the default mode, or one caller's")]
    Mode {
        #[arg(value_name = "MODE", value_parser = ["off", "ask", "allow-list", "allow-all"])]
        mode: String,
        #[arg(
            long,
            value_name = "C",
            help = "Caller: key id, or an approved machine's name or fingerprint prefix"
        )]
        caller: Option<String>,
    },
    #[command(about = "Let a caller run commands matching a pattern")]
    Allow {
        #[arg(value_name = "C")]
        caller: String,
        #[arg(value_name = "PATTERN", allow_hyphen_values = true)]
        pattern: String,
    },
    #[command(about = "Refuse a caller's commands matching a pattern (deny patterns always win)")]
    Deny {
        #[arg(value_name = "C")]
        caller: String,
        #[arg(value_name = "PATTERN", allow_hyphen_values = true)]
        pattern: String,
    },
    #[command(about = "Let a caller run one exact shell string")]
    Shell {
        #[arg(value_name = "C")]
        caller: String,
        #[arg(value_name = "STRING", allow_hyphen_values = true)]
        string: String,
    },
    #[command(about = "Remove one pattern or shell string of a caller, or its whole entry")]
    Rm {
        #[arg(value_name = "C")]
        caller: String,
        #[arg(value_name = "PATTERN", allow_hyphen_values = true)]
        pattern: Option<String>,
    },
    #[command(
        about = "What the policy decides for a caller's command, given after `--`; exit 4 when it is refused"
    )]
    Test {
        #[arg(value_name = "C")]
        caller: String,
        #[arg(last = true, required = true, value_name = "ARGV")]
        argv: Vec<String>,
    },
    #[command(
        about = "The sandbox default: approved editors run anything without a prompt (run by `proj sandbox up` in the box)"
    )]
    Init {
        #[arg(long, required = true, help = "Set the sandbox default")]
        sandbox: bool,
        #[arg(
            long,
            value_name = "KEYID",
            help = "The machine that created the box, named in the policy"
        )]
        creator: Option<String>,
    },
    #[command(about = "The newest entries of this machine's exec audit log")]
    Audit {
        #[arg(long, value_name = "N", default_value_t = 20)]
        tail: usize,
    },
}

#[derive(Subcommand, Debug)]
pub enum JobsCmd {
    #[command(about = "Print a job's output so far, or follow it with -f")]
    Logs {
        #[arg(
            value_name = "JOB",
            help = "machine:hexprefix or a hex prefix of the job id"
        )]
        job: String,
        #[arg(short = 'f', long, help = "Keep printing until the job ends")]
        follow: bool,
        #[arg(
            long,
            value_name = "OFF",
            help = "Start at this byte offset of the output"
        )]
        from: Option<u64>,
        #[arg(
            long,
            value_name = "N",
            conflicts_with = "from",
            help = "Start at the last N bytes of the output"
        )]
        tail: Option<u64>,
        #[arg(long, help = "Print the output as it is, escape sequences included")]
        raw: bool,
    },
    #[command(about = "Follow a job's output from the oldest byte kept until it ends")]
    Attach {
        #[arg(value_name = "JOB")]
        job: String,
        #[arg(long, help = "Print the output as it is, escape sequences included")]
        raw: bool,
    },
    #[command(about = "Send stdin to a job that was started with -i")]
    Input {
        #[arg(value_name = "JOB")]
        job: String,
        #[arg(long, help = "Close the job's input afterwards")]
        eof: bool,
    },
    #[command(about = "Send a signal: INT, TERM, KILL, HUP, QUIT, USR1 or USR2")]
    Signal {
        #[arg(value_name = "JOB")]
        job: String,
        #[arg(value_name = "SIG")]
        sig: String,
    },
    #[command(about = "End a job: TERM, then KILL after a grace")]
    Kill {
        #[arg(value_name = "JOB")]
        job: String,
    },
    #[command(
        about = "Wait for a job and exit with its exit code (124 when --timeout passes first)"
    )]
    Wait {
        #[arg(value_name = "JOB")]
        job: String,
        #[arg(long, value_name = "D")]
        timeout: Option<String>,
    },
    #[command(about = "Drop a finished job and its output from the target's table")]
    Forget {
        #[arg(value_name = "JOB")]
        job: String,
    },
}

#[derive(Subcommand, Debug)]
pub enum SharedSub {
    #[command(flatten)]
    Files(SharedCmd),
    #[command(
        name = "reset-epoch",
        about = "Owner only, a human recovery step: lower this machine's shared key epoch mark to the server's after the server lost data",
        long_about = "Owner only. Shared storage remembers, per project and machine, the highest key epoch this machine held, so a server that answers with an older one cannot make it seal under a key a removed machine may hold. After the server restores a backup that lost its newest epochs, every machine that remembers a newer epoch refuses to seal or rotate. This asks the server for its latest epoch and, once you confirm, lowers this machine's mark to it. Files sealed under the epochs in between can no longer be opened by this machine if they were lost with the restore. Run it on every machine of the project that refuses. This is a human recovery step: nothing runs it automatically and agents must never run it. Without a terminal it needs --yes."
    )]
    ResetEpoch {
        #[arg(value_name = "PROJECT")]
        name: String,
        #[arg(long, short = 'y', help = "Do not ask for confirmation")]
        yes: bool,
    },
}

#[derive(Subcommand, Debug)]
pub enum SharedCmd {
    #[command(
        about = "Share a file: on relay and LAN projects it stays on this machine for as long as the project exists (a relay project ends with its session, so its files go with it; --tmp files go when the session ends); on cloud projects it is end-to-end encrypted on the proj server"
    )]
    Put {
        #[arg(value_name = "FILE")]
        file: PathBuf,
        #[arg(
            long,
            value_name = "N",
            help = "Shared name [default: the file's name]"
        )]
        name: Option<String>,
        #[arg(
            long,
            conflicts_with = "keep",
            help = "Temporary: goes when this machine's session ends on relay and LAN projects; on cloud projects the project's retention says"
        )]
        tmp: bool,
        #[arg(long, value_name = "DUR", help = "Keep it this long, such as 7d")]
        keep: Option<String>,
    },
    #[command(about = "Download a shared file and print its path")]
    Get {
        #[arg(value_name = "NAME|ID")]
        spec: String,
        #[arg(long, value_name = "PATH", conflicts_with_all = ["tmp", "downloads"], help = "File or directory to write [default: the current directory]")]
        to: Option<PathBuf>,
        #[arg(long, requires = "to", help = "Replace an existing file")]
        force: bool,
        #[arg(
            long,
            conflicts_with = "downloads",
            help = "A temporary path the running session removes when it ends"
        )]
        tmp: bool,
        #[arg(long, help = "The downloads folder; a taken name gets a number")]
        downloads: bool,
    },
    #[command(about = "List the shared files")]
    Ls,
    #[command(about = "Remove a shared file")]
    Rm {
        #[arg(value_name = "NAME|ID")]
        spec: String,
    },
    #[command(about = "Print a fresh temporary path the running session removes when it ends")]
    Tmp {
        #[arg(long, value_name = "HINT", help = "File name for the path")]
        name: Option<String>,
    },
    #[command(about = "How much is shared, and the plan's allowance on cloud projects")]
    Usage,
    #[command(about = "Remove the temporary files this machine shared")]
    Clean,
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
    #[command(about = "Print this machine's key fingerprint, or its public key with --export")]
    Show {
        #[arg(
            long,
            conflicts_with = "export",
            help = "Print the short fingerprint (the default)"
        )]
        fingerprint: bool,
        #[arg(
            long,
            help = "Print the proj-pub3: public key line that `proj trust add` takes"
        )]
        export: bool,
    },
}

#[derive(Debug)]
pub struct Coded {
    pub code: u8,
    pub msg: String,
    // the `--json` error code and whether to try again, when the exit code alone does not say
    pub tag: Option<(String, bool)>,
}

impl Coded {
    pub(crate) fn tagged(mut self, code: &str, retryable: bool) -> Self {
        self.tag = Some((code.to_owned(), retryable));
        self
    }

    // the one object a failed command prints with --json
    fn object(&self) -> String {
        let (code, retryable) = self.tag.clone().unwrap_or_else(|| {
            let code = match self.code {
                EXIT_USAGE => "usage",
                EXIT_ENV => "environment",
                EXIT_AUTH => "refused",
                EXIT_NOT_RUNNING => "no_session",
                EXIT_NO_MATCH => "not_found",
                EXIT_INTERRUPTED => "interrupted",
                _ => "failed",
            };
            (code.to_owned(), false)
        });
        crate::output::json_for_terminal(
            &serde_json::json!({
                "error": {"code": code, "message": self.msg, "retryable": retryable}
            })
            .to_string(),
        )
    }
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
        tag: None,
    }
}

fn failed(out: &Out, e: &Coded) -> ExitCode {
    if out.json() {
        println!("{}", e.object());
    }
    out.error(&e.msg);
    ExitCode::from(e.code)
}

// carries an exit code through an io::Error returned from a worker thread
fn coded_io(code: u8, msg: impl Into<String>) -> io::Error {
    io::Error::other(coded(code, msg))
}

impl From<io::Error> for Coded {
    fn from(e: io::Error) -> Self {
        if let Some(c) = e.get_ref().and_then(|x| x.downcast_ref::<Coded>()) {
            let mut again = coded(c.code, c.msg.clone());
            again.tag.clone_from(&c.tag);
            return again;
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

// whether the caller asked for json, read without clap for when clap refused the line
fn asked_json(args: impl IntoIterator<Item = OsString>) -> bool {
    args.into_iter()
        .take_while(|a| a != "--")
        .any(|a| a.as_os_str() == "--json")
}

// the object for a command line clap refused; none for --help and --version
fn usage_object(e: &clap::Error) -> Option<String> {
    if matches!(e.kind(), ErrorKind::DisplayHelp | ErrorKind::DisplayVersion) {
        return None;
    }
    let text = e.render().to_string();
    let said = text.split("\n\n").next().unwrap_or(&text);
    let said = said.strip_prefix("error: ").unwrap_or(said).trim();
    Some(coded(EXIT_USAGE, said).object())
}

pub fn run() -> ExitCode {
    let cli = Cli::try_parse().unwrap_or_else(|e| {
        if asked_json(env::args_os().skip(1))
            && let Some(object) = usage_object(&e)
        {
            println!("{object}");
        }
        e.exit()
    });
    // the launcher of `host --detach` only starts the session, which does everything a command does
    if let Some(Cmd::Host {
        detach_launch: Some(report),
        ..
    }) = &cli.cmd
    {
        return match detach::launch(report) {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                Out::plain(false).error(&e.to_string());
                ExitCode::from(EXIT_FAIL)
            }
        };
    }
    let headless = cli.no_tui || !io::stdout().is_terminal() || !io::stdin().is_terminal();
    let no_tui = cli.no_tui;
    let out = Out::detect(no_tui, cli.json);
    migrate_identity(&out);
    let Some(cmd) = cli.cmd else {
        skills_notice(&out);
        if headless {
            let e = Cli::command().error(
                ErrorKind::MissingSubcommand,
                "'proj' requires a subcommand but one was not provided",
            );
            if cli.json
                && let Some(object) = usage_object(&e)
            {
                println!("{object}");
            }
            e.exit();
        }
        return match cmd_console(Route::Overview) {
            Ok(code) => ExitCode::from(code),
            Err(e) => failed(&out, &e),
        };
    };
    if cli.json && !supports_json(&cmd) {
        return failed(
            &out,
            &coded(EXIT_USAGE, "--json is not supported by this command"),
        );
    }
    // commands that run another program, or that an agent drives, keep their stderr to themselves
    if !matches!(
        cmd,
        Cmd::Run { .. }
            | Cmd::Shell
            | Cmd::Env { .. }
            | Cmd::Gocache
            | Cmd::Exec { .. }
            | Cmd::Jobs { .. }
            | Cmd::Shared { .. }
            | Cmd::Skills { .. }
            | Cmd::Stop { .. }
            | Cmd::Logs { .. }
            | Cmd::Pending
            | Cmd::Accept { .. }
            | Cmd::Reject { .. }
            | Cmd::Sync { .. }
            | Cmd::Completions { .. }
    ) {
        skills_notice(&out);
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
            upgrade,
            offline,
            detach,
            detach_launch: _,
            detached,
        } => match (cloud, upgrade, offline) {
            (None, Some(sel), _) => cmd_host_lifecycle(out, true, host_selector(sel, path)),
            (None, None, Some(sel)) => cmd_host_lifecycle(out, false, host_selector(sel, path)),
            (cloud, ..) => {
                let a = HostArgs {
                    path,
                    no_pair,
                    listen,
                    no_mdns,
                    all_interfaces,
                };
                if detach {
                    cmd_host_detach(out, a, cloud)
                } else {
                    let report = detached.map(|p| Arc::new(detach::Report::new(p)));
                    let r = match cloud {
                        Some(name) => cmd_host_cloud(out, name, a.path, headless, report.as_ref()),
                        None => cmd_host(out, a, headless, report.as_ref()),
                    };
                    // the caller of `--detach` is waiting to hear why the session did not come up
                    if let (Err(e), Some(report)) = (&r, &report) {
                        report.failed(e.code, &e.msg);
                    }
                    r
                }
            }
        },
        Cmd::Stop { project, keep } => cmd_stop(out, project.as_deref(), keep),
        Cmd::Logs { project, follow } => cmd_logs(project.as_deref(), follow),
        Cmd::Pending => cmd_pending(out),
        Cmd::Accept { id, role, remember } => {
            let role = role.map(|r| match r {
                ShareRole::Viewer => Ceiling::Viewer,
                ShareRole::Editor => Ceiling::Editor,
            });
            cmd_answer(out, &id, Answer::Accept { role, remember })
        }
        Cmd::Reject { id, forever } => cmd_answer(out, &id, Answer::Reject { forever }),
        Cmd::Join {
            mountpoint,
            into,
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
                into,
                connect,
                host,
                repair,
                allow_other,
                cache_size,
                name,
                all_interfaces,
                ram,
                ..JoinArgs::default()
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
        Cmd::Trust {
            cmd: TrustCmd::Allow { selector },
        } => cmd_trust_allow(out, &selector),
        Cmd::Trust {
            cmd:
                TrustCmd::PinHost {
                    account,
                    machine,
                    key,
                },
        } => cmd_trust_pin_host(out, &account, &machine, &key),
        Cmd::Key {
            cmd:
                KeyCmd::Show {
                    fingerprint: _,
                    export,
                },
        } => cmd_key_show(out, export),
        Cmd::Doctor { mount, allow_other } => cmd_doctor(out, mount, allow_other),
        Cmd::Config { cmd } => cmd_config(out, cmd),
        Cmd::Skills { cmd } => cmd_skills(out, cmd),
        Cmd::Sandbox { cmd } => cmd_sandbox(out, cmd, headless),
        Cmd::Link { project, path } => cmd_link(out, &project, path),
        Cmd::Unlink { path } => cmd_unlink(out, path),
        Cmd::Links => cmd_links(out),
        Cmd::Status => cmd_status(out),
        Cmd::Sync { project, timeout } => cmd_sync(out, project.as_deref(), timeout),
        Cmd::Completions { shell } => cmd_completions(shell),
        Cmd::Exec {
            cmd: Some(ExecCmd::Policy { cmd }),
            ..
        } => crate::remote::cmd::policy_cmd(out, &cmd),
        Cmd::Exec { cmd: None, run } => Ok(crate::remote::cmd::exec(out, &run)),
        Cmd::Jobs {
            cmd,
            on,
            all,
            project,
        } => crate::remote::cmd::jobs(out, project.as_deref(), on.as_deref(), all, cmd.as_ref()),
        Cmd::Shared {
            cmd: SharedSub::Files(cmd),
            project,
        } => crate::remote::cmd::shared(out, project.as_deref(), &cmd),
        Cmd::Shared {
            cmd: SharedSub::ResetEpoch { name, yes },
            project,
        } => cmd_shared_reset_epoch(out, project.as_deref(), &name, yes),
        Cmd::Update { check, version } => cmd_update(out, check, version),
        Cmd::Bench { path, quick } => cmd_bench(path, quick, out.json()),
    };
    let code = match r {
        Ok(code) => ExitCode::from(code),
        Err(e) => failed(out, &e),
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
                    | SandboxCmd::Options
                    | SandboxCmd::Up { .. }
                    | SandboxCmd::Down { .. }
                    | SandboxCmd::Rm { .. }
                    | SandboxCmd::Key {
                        cmd: SandboxKeyCmd::Set | SandboxKeyCmd::Rm
                    }
            }
            | Cmd::Login { .. }
            | Cmd::Share { .. }
            | Cmd::Cloud {
                cmd: CloudCmd::Push { .. }
            }
            | Cmd::Sync { .. }
            | Cmd::Doctor { .. }
            | Cmd::Status
            | Cmd::Host { detach: true, .. }
            | Cmd::Pending
            | Cmd::Accept { .. }
            | Cmd::Reject { .. }
            | Cmd::Stop { .. }
            | Cmd::Bench { .. }
            | Cmd::Update { .. }
            | Cmd::Machines {
                cmd: Some(MachinesCmd::Live { .. } | MachinesCmd::Show { .. })
            }
            | Cmd::Exec { .. }
            | Cmd::Jobs { .. }
            | Cmd::Shared { .. }
    )
}

// the hard cut to the post-quantum identity, announced before any command or the console starts
fn migrate_identity(out: &Out) {
    let Ok(dirs) = Dirs::discover() else { return };
    match trust::migrate_v2(dirs.trust_dir()) {
        Ok(true) => out.warn(trust::MIGRATION_NOTICE),
        Ok(false) => {}
        Err(e) => out.warn(&format!("cannot set the old identity aside: {e}")),
    }
}

// a new release may ship a changed agent skill; its first run says so once when the installed copy is older
fn skills_notice(out: &Out) {
    let (Ok(dirs), Ok(home)) = (Dirs::discover(), config::home()) else {
        return;
    };
    if let Some(hint) = skills::refresh_notice(&home, &dirs.state, env!("CARGO_PKG_VERSION")) {
        out.note(hint);
    }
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

// how many peers a running session forgot
pub(crate) type ForgetFn = Box<dyn Fn(&str) -> io::Result<usize> + Send>;
pub(crate) type ApproveFn = Box<dyn Fn(PublicKeys, Ceiling, Name) -> io::Result<()> + Send>;

// what `go_online` and `go_offline` answer for a host that has an uplink
fn lifecycle_reply(up: &Arc<Uplink>, req: CtlReq) -> String {
    match req {
        CtlReq::GoOnline => match up.go_online() {
            Ok(o) => ctl::online_reply(&o.project_id, &o.label),
            Err(e) => format!("error {e}\n"),
        },
        CtlReq::GoOffline => match up.go_offline() {
            Ok(()) => "offline\n".into(),
            Err(e) => format!("error {e}\n"),
        },
        _ => "error not a lifecycle request\n".into(),
    }
}

pub(crate) fn ctl_handler(
    bus: Arc<UiBus>,
    forget: ForgetFn,
    approve: Option<ApproveFn>,
    uplink: Option<Arc<Uplink>>,
    // a host's command channel, which lets other processes stop it and answer its requests
    cmds: Option<Sender<UiCmd>>,
) -> ctl::Handler {
    let ops = Arc::new(crate::remote::ops::SessionOps::new(bus.clone()));
    let up = uplink.clone();
    let session = bus.clone();
    let handler = ctl::Handler::text(move |req| match req {
        CtlReq::Status => tui::report(&bus.read()),
        CtlReq::GoOnline | CtlReq::GoOffline => match &up {
            Some(up) => lifecycle_reply(up, req),
            None => "error this session cannot go online or offline; only a lan host can\n".into(),
        },
        CtlReq::Forget(sel) => match forget(&sel) {
            Ok(n) => format!("forgot {n}\n"),
            Err(e) => format!("error {e}\n"),
        },
        CtlReq::Approve {
            public,
            ceiling,
            name,
        } => {
            let Some(approve) = &approve else {
                return "error this session takes no approvals; only a relay host does\n".into();
            };
            let name = match name.as_deref().map(Name::new) {
                Some(Ok(n)) => n,
                Some(Err(_)) => return "error invalid machine name\n".into(),
                None => match Name::new(&format!("local-{}", &public.fpr_hex()[..8])) {
                    Ok(n) => n,
                    Err(_) => return "error invalid machine name\n".into(),
                },
            };
            match approve(public, ceiling, name) {
                Ok(()) => "approved\n".into(),
                Err(e) => format!("error {e}\n"),
            }
        }
    })
    .with_json(ops)
    .with_session(move |req| match (req, &cmds) {
        (SessionReq::Sync { pass }, _) => sync_reply(&session, pass),
        (req, Some(cmds)) => session_reply(&session, cmds, req),
        (_, None) => ctl::UNKNOWN_REQUEST.into(),
    });
    match uplink {
        Some(up) => handler.with_lifecycle(Arc::new(move |req| lifecycle_reply(&up, req))),
        None => handler,
    }
}

// a session with nothing of its own to deliver, as a host, is settled at once
fn sync_reply(bus: &UiBus, pass: Option<u64>) -> String {
    bus.settler()
        .map_or(
            settle::Left {
                done: true,
                ..Default::default()
            },
            |s| s.ask(pass),
        )
        .record()
}

// what `proj stop`, `pending`, `accept` and `reject` ask of a running host
fn session_reply(bus: &UiBus, cmds: &Sender<UiCmd>, req: SessionReq) -> String {
    let send = |c: UiCmd, done: &str| match cmds.send_timeout(c, CMD_TIMEOUT) {
        Ok(()) => done.to_owned(),
        Err(_) => "error the session is not accepting commands\n".to_owned(),
    };
    match req {
        SessionReq::Pending => tui::pending::list(&bus.read()),
        SessionReq::Answer { id, answer } => match tui::pending::answer(&bus.read(), &id, answer) {
            Ok(Some(c)) => {
                let accepted = match &c {
                    UiCmd::Accept(id, _) => Some(*id),
                    _ => None,
                };
                let reply = send(c, "ok\n");
                if reply == "ok\n" && accepted.is_some() {
                    bus.update(|s| s.accepted = accepted);
                }
                reply
            }
            Ok(None) => "unknown\n".into(),
            Err(why) => format!("error {why}\n"),
        },
        SessionReq::Stop { keep } => {
            let was = bus.read().keep_relay;
            bus.update(|s| s.keep_relay = keep);
            let reply = send(UiCmd::Quit, "stopping\n");
            if reply != "stopping\n" {
                bus.update(|s| s.keep_relay = was);
            }
            reply
        }
        SessionReq::Up => if bus.read().starting {
            "starting\n"
        } else {
            "up\n"
        }
        .into(),
        SessionReq::Sync { pass } => sync_reply(bus, pass),
    }
}

#[allow(clippy::too_many_arguments)]
fn start_ctl(
    dirs: &Dirs,
    role: &str,
    id: &str,
    bus: &Arc<UiBus>,
    forget: ForgetFn,
    approve: Option<ApproveFn>,
    uplink: Option<Arc<Uplink>>,
    cmds: Option<Sender<UiCmd>>,
) -> io::Result<ctl::CtlServer> {
    let paths = dirs.ctl_socket_candidates(role, id)?;
    ctl::serve_first(
        &paths,
        ctl_handler(bus.clone(), forget, approve, uplink, cmds),
    )
}

fn host_call<T>(tx: &Sender<HostCtl>, msg: HostCtl, rx: Receiver<io::Result<T>>) -> io::Result<T> {
    tx.send_timeout(msg, CMD_TIMEOUT)
        .map_err(|_| io::Error::other("the host is not running"))?;
    rx.recv_timeout(CTL_REPLY_TIMEOUT)
        .map_err(|_| io::Error::other("the host did not answer"))?
}

// the host owns its trust store and approvals, so forgetting goes through its loop, which also drops the session
pub(crate) fn host_forget(tx: Sender<HostCtl>) -> ForgetFn {
    Box::new(move |sel| {
        let (reply, rx) = bounded(1);
        let msg = HostCtl::Forget {
            selector: sel.to_owned(),
            reply,
        };
        host_call(&tx, msg, rx)
    })
}

pub(crate) fn host_approve(tx: Sender<HostCtl>) -> ApproveFn {
    Box::new(move |public, ceiling, name| {
        let (reply, rx) = bounded(1);
        let msg = HostCtl::Approve {
            public,
            ceiling,
            name,
            reply,
        };
        host_call(&tx, msg, rx)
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
        Ok(gone.len())
    })
}

// the peer node a session runs: its jobs run beneath `root`, under this machine's stores; `approvals` is the store
// as read in this project (`guest_approvals`, `relay_host::host_approvals`, or the lan trust)
#[allow(clippy::too_many_arguments)]
pub(crate) fn node_spec(
    dirs: &Dirs,
    bus: &Arc<UiBus>,
    identity: Arc<Identity>,
    approvals: Arc<Approvals>,
    name: Name,
    root: PathBuf,
    project_id: String,
    transport: Transport,
    account: Option<Account>,
) -> NodeSpec {
    NodeSpec {
        project_id,
        transport,
        name,
        identity,
        approvals,
        root,
        state: dirs.state.clone(),
        config: dirs.config.clone(),
        bus: bus.clone(),
        keeper: transport == Transport::Cloud && account.is_some(),
        account,
        host_addr: None,
        relay_host: None,
    }
}

// a relay guest's host pin, read again at every decision: trusted only while the host machine's pin slot holds
// exactly these keys, and as editor only while this machine's exec policy lets that key run anything, as a sandbox's
// names its creator. both reads are a small file and a stat-cached parse, so nothing is cached here
pub(crate) struct PinnedHost {
    keys: PublicKeys,
    slot: cloud::dialer::PinSlot,
    pins: Pins,
    policy: crate::exec::policy::PolicyStore,
}

impl PinnedHost {
    pub(crate) fn new(
        keys: PublicKeys,
        slot: cloud::dialer::PinSlot,
        state: &Path,
        config: &Path,
    ) -> Self {
        Self {
            keys,
            slot,
            pins: Pins::new(state),
            policy: crate::exec::policy::PolicyStore::new(config),
        }
    }
}

impl RelayHost for PinnedHost {
    fn keys(&self) -> &PublicKeys {
        &self.keys
    }

    fn ceiling(&self) -> Option<Ceiling> {
        let pinned = matches!(self.slot, cloud::dialer::PinSlot::Host { .. })
            && matches!(
                self.pins.check_at(&self.slot, &self.keys),
                Ok(cloud::dialer::PinCheck::Match)
            );
        if !pinned {
            return None;
        }
        let allow_all = self
            .policy
            .load()
            .ok()
            .and_then(|l| l.policy.caller(&self.keys.id()).and_then(|c| c.mode))
            == Some(crate::exec::policy::Mode::AllowAll);
        Some(if allow_all {
            Ceiling::Editor
        } else {
            Ceiling::Viewer
        })
    }
}

// the host pin a relay guest's node asks, for the host machine the server names now; None when that machine has no
// pin slot of this account (a proj cloud host)
pub(crate) fn pinned_relay_host(
    dirs: &Dirs,
    dialer: &CloudDialer,
    host_machine: Option<&str>,
    key: &PublicKeys,
) -> Option<Arc<dyn RelayHost>> {
    let slot = dialer.checked_slot(host_machine).ok()?;
    if !matches!(slot, cloud::dialer::PinSlot::Host { .. }) {
        return None;
    }
    Some(Arc::new(PinnedHost::new(
        key.clone(),
        slot,
        &dirs.state,
        &dirs.config,
    )))
}

// where a guest's node reads approvals: a cloud project by its server and id, a relay project by its server, the
// host machine this machine verified and the project's name, which outlive a relay session's id; a lan project in
// this machine's lan trust. a relay or cloud project without what scopes it is refused, never read as another scope
pub(crate) fn guest_approvals(
    approvals: &Approvals,
    transport: Transport,
    server_url: Option<&str>,
    project_id: &str,
    project: &str,
    host: Option<&PublicKeys>,
) -> io::Result<Arc<Approvals>> {
    let missing = |what: &str| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("the session has no {what} to scope its approvals by"),
        )
    };
    match transport {
        Transport::Lan => Ok(approvals.lan()),
        Transport::Cloud => {
            let url = server_url.ok_or_else(|| missing("server"))?;
            Ok(approvals.in_project(url_host(url), project_id))
        }
        Transport::Relay => {
            let url = server_url.ok_or_else(|| missing("server"))?;
            let host = host.ok_or_else(|| missing("verified host"))?;
            Ok(approvals.in_relay(
                url_host(url),
                &format!("host:{}", host.id().to_b64()),
                project,
            ))
        }
    }
}

// a cloud project's server runs the sync host; a relay project's host is one of its machines
pub(crate) fn transport_of(mode: &str) -> Transport {
    if mode == "cloud" {
        Transport::Cloud
    } else {
        Transport::Relay
    }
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
                None,
            ),
            StartReq::Join { mount } => prepare_join(
                JoinArgs {
                    mountpoint: mount,
                    ..JoinArgs::default()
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
            // a front end that gave up must not leave the session running behind a join that never returns
            if r.is_err() {
                let _ = cmds.send_timeout(UiCmd::Quit, CMD_TIMEOUT);
            }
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

// a name after the flag wins; otherwise the path names the host
fn host_selector(name: String, path: Option<PathBuf>) -> Option<String> {
    if name.is_empty() {
        path.map(|p| p.display().to_string())
    } else {
        Some(name)
    }
}

// asks a running host to take its cloud front up or down; nothing else about it changes
fn cmd_host_lifecycle(out: &Out, online: bool, selector: Option<String>) -> Result<u8, Coded> {
    let dirs = Dirs::discover().map_err(ctx("cannot locate the proj directories"))?;
    let hosts = uplink::running_hosts(&dirs);
    let cwd = env::current_dir().ok();
    let host = uplink::pick_host(&hosts, selector.as_deref(), cwd.as_deref())
        .map_err(|m| coded(EXIT_NOT_RUNNING, m))?;
    if !host.lan {
        return Err(coded(
            EXIT_USAGE,
            format!(
                "the host of {} serves only through the cloud; quit it to take it offline",
                host.project
            ),
        ));
    }
    match (online, &host.online) {
        (true, Some(label)) => {
            out.note(&format!(
                "{} is online already: join it with `proj join --cloud {}`",
                host.project, host.project
            ));
            out.note(&format!("hosted as {label}"));
            return Ok(EXIT_OK);
        }
        (false, None) => {
            out.note(&format!("{} is not online", host.project));
            return Ok(EXIT_OK);
        }
        _ => {}
    }
    match uplink::ask(host, online) {
        Ok(Some((_, label))) => {
            out.note(&format!(
                "{} is online as {label}: join it with `proj join --cloud {}`",
                host.project, host.project
            ));
            Ok(EXIT_OK)
        }
        Ok(None) => {
            out.note(&format!(
                "{} is offline; its lan guests stay connected",
                host.project
            ));
            Ok(EXIT_OK)
        }
        Err(why) => {
            let code = if why.contains("proj login") {
                EXIT_ENV
            } else {
                EXIT_FAIL
            };
            Err(coded(code, why))
        }
    }
}

fn cmd_host(
    out: &Out,
    a: HostArgs,
    headless: bool,
    detached: Option<&Arc<detach::Report>>,
) -> Result<u8, Coded> {
    warn_secret_remote(out, &host_root(a.path.as_deref())?);
    let p = prepare_host(a, false, detached)?;
    drive(&p.bus, &p.wake, &p.cmds, headless, p.work)?;
    Ok(EXIT_OK)
}

fn host_root(path: Option<&Path>) -> Result<PathBuf, Coded> {
    let raw = path.unwrap_or(Path::new("."));
    let root = crate::sys::paths::canonicalize(raw)
        .map_err(|e| coded(EXIT_USAGE, format!("project root {}: {e}", raw.display())))?;
    if !root.is_dir() {
        return Err(coded(
            EXIT_USAGE,
            format!("project root {} is not a directory", root.display()),
        ));
    }
    Ok(root)
}

// a password or token in a remote url travels with the project's .git to every guest
fn warn_secret_remote(out: &Out, root: &Path) {
    if let Some(w) = push::secret_remote_warning(root) {
        out.warn(&view::clean(&w, 200));
    }
}

// asked before anything is registered or bound, so a second host of a root changes nothing
fn refuse_second_host(dirs: &Dirs, root: &Path) -> Result<(), Coded> {
    match detach::running_at(dirs, root).map_err(ctx("control socket"))? {
        Some(_) => Err(coded(
            EXIT_FAIL,
            format!(
                "another proj host is already running for {}; `proj status` shows it and `proj stop` ends it",
                root.display()
            ),
        )),
        None => Ok(()),
    }
}

// marks a session as detached and reports to the waiting caller once its fronts are up. nobody is at its
// stdin, yet `proj accept` can answer, so requests wait for that while the returned guard lives
fn start_detached(
    report: &Arc<detach::Report>,
    bus: &Arc<UiBus>,
    host: Sender<HostCtl>,
    relay: Option<relay_host::RelayHost>,
) -> Result<tui::FrontGuard, Coded> {
    bus.update(|s| s.detached = Some(report.log()));
    detach::watch_log(report.log()).map_err(ctx("cannot watch the log"))?;
    watch_up(Some(report.clone()), bus, host, relay)?;
    Ok(bus.front())
}

// ends `starting` once the host's fronts are up, then tells a waiting `--detach`
fn watch_up(
    report: Option<Arc<detach::Report>>,
    bus: &Arc<UiBus>,
    host: Sender<HostCtl>,
    relay: Option<relay_host::RelayHost>,
) -> Result<(), Coded> {
    let b = bus.clone();
    thread::Builder::new()
        .name("proj-ready".into())
        .spawn(move || {
            // the host loop takes this only once it is up, and a host that serves the lan alone, or only
            // through the cloud, refuses it without doing anything
            let (reply, answered) = bounded(1);
            if host.send(HostCtl::GoOffline { reply }).is_err() || answered.recv().is_err() {
                return;
            }
            if let Some(relay) = relay {
                while !relay.tried() {
                    if relay.fatal().is_some() {
                        return;
                    }
                    thread::sleep(READY_POLL);
                }
            }
            b.update(|s| s.starting = false);
            if let Some(report) = report
                && let Some(record) = tui::report(&b.read()).lines().next()
            {
                report.ready(record);
            }
        })
        .map_err(ctx("cannot start the session thread"))?;
    Ok(())
}

// everything `proj host` does before the session runs; `quiet` keeps stderr clear for a screen that is up
fn prepare_host(
    mut a: HostArgs,
    quiet: bool,
    detached: Option<&Arc<detach::Report>>,
) -> Result<Prepared, Coded> {
    let root = host_root(a.path.as_deref())?;
    let dirs = setup_dirs()?;
    refuse_second_host(&dirs, &root)?;
    let central = if quiet { central_quiet() } else { central()? };
    a.all_interfaces |= central.all_interfaces();
    if !quiet {
        update_hint(&dirs, &central);
    }
    let (identity, _) = load_keys(&dirs)?;
    let approvals = Arc::new(load_approvals(&dirs)?);
    let machine = config::machine_name(None).map_err(|m| coded(EXIT_USAGE, m))?;
    let project = config::project_name(&root);
    Here::look(&dirs)
        .refuse_host(&root, project.as_str())
        .map_err(|m| coded(EXIT_USAGE, m))?;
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
        s.starting = true;
        if a.no_pair {
            s.hint("pairing is disabled (--no-pair): only trusted guests can connect");
        }
    });
    let (cmd_tx, cmd_rx) = bounded(CMD_QUEUE);
    let (hctl_tx, hctl_rx) = bounded(4);
    let uplink = Arc::new(Uplink::new(UplinkCfg {
        dirs: dirs.clone(),
        root: root.clone(),
        project: project.clone(),
        identity: identity.clone(),
        approvals: approvals.clone(),
        vouch: central.relay_vouch(),
        bus: bus.clone(),
        host: hctl_tx.clone(),
    }));
    let ctl = start_ctl(
        &dirs,
        "host",
        &config::path_id(&root),
        &bus,
        host_forget(hctl_tx.clone()),
        Some(host_approve(hctl_tx.clone())),
        Some(uplink.clone()),
        Some(cmd_tx.clone()),
    )
    .map_err(ctx("control socket"))?;
    let front = match detached {
        Some(r) => Some(start_detached(r, &bus, hctl_tx, None)?),
        None => {
            watch_up(None, &bus, hctl_tx, None)?;
            None
        }
    };
    let spec = node_spec(
        &dirs,
        &bus,
        identity.clone(),
        approvals,
        machine,
        root.clone(),
        lan_project_in(&identity.id(), &config::path_id(&root)),
        Transport::Lan,
        None,
    );
    let mut cfg = HostCfg::new(root, dirs.config.clone(), state_dir);
    cfg.project = Some(project);
    cfg.listen = listen;
    cfg.allow_pairing = !a.no_pair;
    cfg.advertise = !a.no_mdns;
    cfg.all_ifaces = a.all_interfaces;
    cfg.ctl = Some(hctl_rx);
    cfg.peer = Some(spec);
    cfg.uplink = Some(uplink.clone());
    let b = bus.clone();
    Ok(Prepared {
        bus,
        wake,
        cmds: cmd_tx,
        work: Box::new(move || {
            let _front = front;
            let out = crate::host::run(cfg, b, cmd_rx);
            uplink.close();
            out
        }),
        ctl: Some(ctl),
    })
}

#[derive(Default)]
struct JoinArgs {
    mountpoint: Option<PathBuf>,
    into: Option<PathBuf>,
    connect: Option<String>,
    host: Option<String>,
    repair: bool,
    allow_other: bool,
    cache_size: Option<u64>,
    name: Option<String>,
    all_interfaces: bool,
    ram: Option<String>,
    // set when another terminal already resolved --ram against its own .proj
    ram_picked: Option<Ram>,
    // set when another terminal already found and paired with the host
    host_key: Option<PublicKeys>,
    project: Option<Name>,
}

// the guest's RAM read cache: Auto means the guest picks its default share of memory
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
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

const CACHE_OFF_HINT: &str =
    "build cache is off (opt-in); only the user turns it on, in their own terminal";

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
fn connect_key(
    trust: &Trust,
    sel: Option<&str>,
    repair: bool,
) -> Result<Option<PublicKeys>, Coded> {
    if repair {
        return Ok(None);
    }
    let hosts = trusted_hosts(trust);
    match sel {
        Some(sel) => Ok(hosts
            .iter()
            .find(|e| entry_matches(e, sel))
            .map(|e| e.public.clone())),
        None => match hosts.as_slice() {
            [] => Ok(None),
            [one] => Ok(Some(one.public.clone())),
            _ => Err(coded(
                EXIT_USAGE,
                "several hosts are trusted: pass --host NAME to pick one (proj trust list shows them)",
            )),
        },
    }
}

// the folder a project mounts in by default: one plain path component whatever the host called the project
pub(crate) fn mount_dir_name(project: &Name) -> Result<String, String> {
    let shown: String = project
        .as_str()
        .chars()
        .map(|c| if view::is_hidden_char(c) { '_' } else { c })
        .collect();
    let kept: String = project
        .as_str()
        .chars()
        .filter(|c| !view::is_hidden_char(*c))
        .collect();
    if !pad_table::names_a_folder(&kept) {
        return Err(format!(
            "the project name {:?} cannot name a folder; pass a mount point",
            view::clean(project.as_str(), 64)
        ));
    }
    let s = pad_table::folder_name(&shown);
    Ok(if s.starts_with('-') {
        format!("_{s}")
    } else {
        s
    })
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
    key: Option<PublicKeys>,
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
            .map(|e| e.public.clone())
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
fn run_guest(
    cfg: GuestCfg,
    bus: Arc<UiBus>,
    cmds: Receiver<UiCmd>,
    peer: Option<NodeSpec>,
) -> io::Result<()> {
    crate::guest::run_with(cfg, bus, cmds, peer)
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
fn run_guest(
    cfg: GuestCfg,
    bus: Arc<UiBus>,
    cmds: Receiver<UiCmd>,
    peer: Option<NodeSpec>,
) -> io::Result<()> {
    let _ = (cfg, bus, cmds, peer);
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

// the padded volume this process has open, which a project joins as a folder
#[cfg(windows)]
type SharedBase = Arc<crate::guest::base::Base>;
#[cfg(not(windows))]
type SharedBase = std::convert::Infallible;

// where a join's project shows on this machine
enum Seat {
    // a volume of its own at this mount point, or ./<project> when None
    Own(Option<PathBuf>),
    // a folder of the padded volume at this base directory, or ./<project> when None
    #[cfg(windows)]
    Padded(Option<PathBuf>),
}

impl Seat {
    // what the screen shows before the session has mounted
    fn shown(&self) -> Option<PathBuf> {
        match self {
            Seat::Own(m) => m.clone(),
            #[cfg(windows)]
            Seat::Padded(b) => b.as_deref().map(padded::root_of),
        }
    }
}

fn place_of(a: &JoinArgs) -> Result<Place, Coded> {
    padded::choose(a.mountpoint.as_deref(), a.into.as_deref(), env::consts::OS)
        .map_err(|m| coded(EXIT_USAGE, m))
}

// the project's name is unknown until the host answers, so a default location cannot be chosen before
fn needs_path(place: &Place) -> bool {
    matches!(place, Place::Own(None) | Place::Padded(None))
}

fn connect_needs_path() -> &'static str {
    if padded::pads_by_default(env::consts::OS) {
        "pass a MOUNTPOINT or --into DIR when using --connect"
    } else {
        "pass a MOUNTPOINT when using --connect"
    }
}

// mounts or reserves the place the user named; a default one waits for the project's name
fn seat_of(place: Place) -> Result<Seat, Coded> {
    Ok(match place {
        Place::Own(m) => Seat::Own(
            m.map(|m| prepare_mount(&m))
                .transpose()
                .map_err(Coded::from)?,
        ),
        #[cfg(windows)]
        Place::Padded(b) => Seat::Padded(
            b.map(|b| resolve_base(&b))
                .transpose()
                .map_err(Coded::from)?,
        ),
        #[cfg(not(windows))]
        Place::Padded(_) => return Err(coded(EXIT_ENV, "padded mounts exist on Windows only")),
    })
}

fn place_path(place: &Place) -> Option<&Path> {
    match place {
        Place::Own(p) | Place::Padded(p) => p.as_deref(),
    }
}

fn check_loop(here: &Here, at: &Path, what: Joining<'_>) -> io::Result<()> {
    here.refuse_join(at, what)
        .map_err(|m| coded_io(EXIT_USAGE, m))
}

#[cfg_attr(not(windows), allow(dead_code))]
// the base directory as every terminal spells it: absolute, its parent canonical where it exists, a drive as "X:"
fn resolve_base(p: &Path) -> io::Result<PathBuf> {
    if let Some(l) = padded::drive_of(p) {
        return Ok(PathBuf::from(format!("{l}:")));
    }
    let abs = if p.is_absolute() {
        p.to_path_buf()
    } else {
        env::current_dir()?.join(p)
    };
    let Some(name) = abs.file_name().map(ToOwned::to_owned) else {
        return Err(coded_io(
            EXIT_USAGE,
            format!("{} has no directory name", abs.display()),
        ));
    };
    let parent = abs.parent().unwrap_or(Path::new("."));
    Ok(match crate::sys::paths::canonicalize(parent) {
        Ok(p) => p.join(name),
        Err(_) => abs,
    })
}

// what stops a base from mounting there, before the screen is up
#[cfg(windows)]
fn base_problem(at: &Path) -> Result<(), Coded> {
    if let Some(l) = padded::drive_of(at) {
        if Path::new(&format!("{l}:\\")).exists() {
            return Err(coded(EXIT_ENV, format!("drive {l}: is already in use")));
        }
        return Ok(());
    }
    match doctor::mount_point_problem(at) {
        None => Ok(()),
        Some((_, why, fix)) => {
            let fix = fix.map(|f| format!(" (fix: {f})")).unwrap_or_default();
            Err(coded(EXIT_ENV, format!("base {} {why}{fix}", at.display())))
        }
    }
}

// the terminal to show a project of the base that a running process owns, or what stops a base from mounting there
#[cfg(windows)]
fn owner_or_check(dirs: &Dirs, at: &Path, spec: &JoinSpec) -> Result<Option<Prepared>, Coded> {
    match hub::find_owner(dirs, at) {
        Some(sock) => Ok(Some(attach_prepared(sock, at.to_path_buf(), spec.clone()))),
        None => base_problem(at).map(|()| None),
    }
}

#[cfg_attr(not(windows), allow(dead_code))]
fn attach_err(e: io::Error) -> io::Error {
    match e.kind() {
        io::ErrorKind::ConnectionAborted => coded_io(EXIT_NOT_RUNNING, e.to_string()),
        _ => e,
    }
}

// a terminal that only shows a project another process mounted into a base
#[cfg_attr(not(windows), allow(dead_code))]
fn attach_prepared(socket: PathBuf, at: PathBuf, spec: JoinSpec) -> Prepared {
    let (bus, wake) = UiBus::new(Role::Guest);
    bus.update(|s| {
        s.mount = Some(padded::root_of(&at));
        s.project = spec.project.as_deref().and_then(|p| Name::new(p).ok());
    });
    let (cmd_tx, cmd_rx) = bounded(CMD_QUEUE);
    let b = bus.clone();
    let work = move || hub::attach(&socket, &at, &spec, &b, &cmd_rx).map_err(attach_err);
    Prepared {
        bus,
        wake,
        cmds: cmd_tx,
        work: Box::new(work),
        ctl: None,
    }
}

// what the command line and the central config decided, for the process that owns the base to run
fn join_spec(a: &JoinArgs, name: &Name, cache_cap: u64, ram: Ram) -> JoinSpec {
    JoinSpec {
        connect: a.connect.clone(),
        host: a.host.clone(),
        host_key: None,
        project: None,
        repair: a.repair,
        allow_other: a.allow_other,
        cache_size: Some(cache_cap),
        name: Some(name.as_str().to_owned()),
        all_interfaces: a.all_interfaces,
        ram: Some(ram),
        cloud: None,
    }
}

// the join an owner runs for an attached terminal: the project goes into its base, whatever the terminal asked for
#[cfg_attr(not(windows), allow(dead_code))]
fn args_of(spec: JoinSpec, at: &Path) -> Result<JoinArgs, Coded> {
    let host_key = match spec.host_key.as_deref() {
        Some(k) => Some(
            PublicKeys::from_export(k)
                .ok_or_else(|| coded(EXIT_USAGE, "the host key of the join request is unusable"))?,
        ),
        None => None,
    };
    let project = match spec.project.as_deref() {
        Some(p) => {
            Some(Name::new(p).map_err(|e| coded(EXIT_USAGE, format!("the project name: {e}")))?)
        }
        None => None,
    };
    Ok(JoinArgs {
        mountpoint: None,
        into: Some(at.to_path_buf()),
        connect: spec.connect,
        host: spec.host,
        repair: spec.repair,
        allow_other: spec.allow_other,
        cache_size: spec.cache_size,
        name: spec.name,
        all_interfaces: spec.all_interfaces,
        ram: None,
        ram_picked: spec.ram,
        host_key,
        project,
    })
}

// the session of a project attached to the base of a terminal that is already running; the base may still be mounting
#[cfg(windows)]
struct BaseLaunch {
    ready: Arc<hub::Ready<SharedBase>>,
    at: PathBuf,
}

#[cfg(windows)]
impl hub::Launch for BaseLaunch {
    fn launch(&self, spec: JoinSpec) -> io::Result<hub::Launched> {
        let cloud = spec.cloud.clone();
        let a = args_of(spec, &self.at).map_err(|c| coded_io(c.code, c.msg))?;
        let base = Some(self.ready.wait(hub::MOUNT_WAIT)?);
        let p = match cloud {
            Some(project) => prepare_join_cloud(&project, a, true, base, false),
            None => prepare_join_in(a, true, base),
        }
        .map_err(|c| coded_io(c.code, c.msg))?;
        let (done, handle) = spawn_session(p.work).map_err(|c| coded_io(c.code, c.msg))?;
        Ok(hub::Launched {
            bus: p.bus,
            cmds: p.cmds,
            done,
            keep: Box::new((p.ctl, handle)),
        })
    }
}

// what differs between a lan and a cloud join once the host is known
struct Hosting {
    dialer: Arc<dyn Dialer>,
    host_key: Option<PublicKeys>,
    repair: bool,
    read_only: bool,
    project_id: String,
    transport: Transport,
    account: Option<Account>,
    host_addr: Option<SocketAddr>,
    relay_host: Option<Arc<dyn RelayHost>>,
    // a cloud project is linked to the directory it mounts on: project name and cloud url
    link: Option<(String, String)>,
    // tells one project of a base from another
    #[cfg_attr(not(windows), allow(dead_code))]
    tag: String,
}

impl Hosting {
    // two hosts can serve projects of one name, so the address is part of what tells them apart
    fn lan_tag(p: &Picked) -> String {
        match &p.project {
            Some(n) => format!("{}@{}", n.as_str(), p.addr),
            None => p.addr.to_string(),
        }
    }

    fn lan(p: &Picked, repair: bool) -> Hosting {
        Hosting {
            dialer: Arc::new(TcpDialer(p.addr)),
            host_key: p.key.clone(),
            repair,
            read_only: false,
            project_id: String::new(),
            transport: Transport::Lan,
            account: None,
            host_addr: Some(p.addr),
            relay_host: None,
            link: None,
            tag: Hosting::lan_tag(p),
        }
    }
}

// the machine side of a join, whichever way it mounts and whoever hosts
struct Joined {
    dirs: Dirs,
    identity: Arc<Identity>,
    trust: Arc<Trust>,
    approvals: Arc<Approvals>,
    name: Name,
    allow_other: bool,
    cache_cap: u64,
    ram: Option<u64>,
    bus: Arc<UiBus>,
    cmd_rx: Receiver<UiCmd>,
    ctl_tx: Sender<UiCmd>,
}

// runs the guest session until it ends; `base` is the padded volume it attaches to instead of mounting itself
fn run_join(
    j: Joined,
    h: Hosting,
    mount: PathBuf,
    sock_id: &str,
    base: Option<SharedBase>,
) -> io::Result<()> {
    j.bus.update(|s| s.mount = Some(mount.clone()));
    let padded = base.is_some();
    // a plain mount is the directory itself; a padded project's folder is only known once the base has mounted it
    if let (Some((name, url)), false) = (&h.link, padded) {
        record_link(&j.dirs, &mount, &h.project_id, name, url);
    }
    #[cfg(windows)]
    let on_mount: Option<crate::config::MountHook> = match (&h.link, padded) {
        (Some((name, url)), true) => {
            let (dirs, id, name, url) = (
                j.dirs.clone(),
                h.project_id.clone(),
                name.clone(),
                url.clone(),
            );
            Some(Arc::new(move |at: &Path| {
                record_link(&dirs, at, &id, &name, &url)
            }))
        }
        _ => None,
    };
    let _ctl = start_ctl(
        &j.dirs,
        "guest",
        sock_id,
        &j.bus,
        guest_forget(j.bus.clone(), j.trust.clone(), j.ctl_tx.clone()),
        None,
        None,
        None,
    )
    .map_err(|e| match e.kind() {
        io::ErrorKind::AddrInUse if padded => coded_io(
            EXIT_USAGE,
            "this project is already attached to this base in another terminal",
        ),
        _ => e,
    })?;
    let approvals = guest_approvals(
        &j.approvals,
        h.transport,
        h.link.as_ref().map(|(_, url)| url.as_str()),
        &h.project_id,
        h.link.as_ref().map_or("", |(name, _)| name.as_str()),
        h.host_key.as_ref(),
    )?;
    let mut spec = node_spec(
        &j.dirs,
        &j.bus,
        j.identity.clone(),
        approvals,
        j.name.clone(),
        mount.clone(),
        h.project_id,
        h.transport,
        h.account,
    );
    spec.host_addr = h.host_addr;
    spec.relay_host = h.relay_host;
    let cfg = GuestCfg {
        mount,
        dialer: h.dialer,
        host_key: h.host_key,
        repair: h.repair,
        read_only: h.read_only,
        allow_other: j.allow_other,
        cache_cap: j.cache_cap,
        ram: j.ram,
        name: j.name,
        identity: j.identity,
        trust: j.trust,
        dirs: j.dirs,
        #[cfg(windows)]
        base,
        #[cfg(windows)]
        on_mount,
    };
    run_guest(cfg, j.bus, j.cmd_rx, Some(spec))
}

// the project goes into the base at `at`: this process owns the base, or hands the project to the one that does.
// owning is decided by who binds the base's control socket first, before anything is mounted
#[cfg(windows)]
fn padded_join(
    j: Joined,
    h: Hosting,
    at: PathBuf,
    shared: Option<SharedBase>,
    handoff: JoinSpec,
) -> io::Result<()> {
    if let Some(base) = shared {
        let id = padded::session_id(&at, &h.tag);
        return run_join(j, h, padded::root_of(&at), &id, Some(base));
    }
    // with its parent made, this spelling is the one every later terminal resolves to
    if let Some(parent) = at.parent().filter(|p| !p.as_os_str().is_empty()) {
        fs::create_dir_all(parent)?;
    }
    let at = resolve_base(&at).unwrap_or(at);
    let id = padded::session_id(&at, &h.tag);
    let roster = hub::Hub::new();
    roster.own(j.bus.clone());
    let ready = hub::Ready::new();
    let launch = Arc::new(BaseLaunch {
        ready: ready.clone(),
        at: at.clone(),
    });
    let served = match hub::serve(&j.dirs, &at, launch, roster.clone()) {
        Ok(s) => s,
        Err(e) if e.kind() == io::ErrorKind::AddrInUse => {
            return match hub::find_owner(&j.dirs, &at) {
                Some(sock) => {
                    hub::attach(&sock, &at, &handoff, &j.bus, &j.cmd_rx).map_err(attach_err)
                }
                None => Err(io::Error::new(
                    e.kind(),
                    format!("control socket of base {}: {e}", at.display()),
                )),
            };
        }
        Err(e) => return Err(io::Error::new(e.kind(), format!("control socket: {e}"))),
    };
    let recreate = padded::drive_of(&at).is_none() && at.is_dir();
    let base = match crate::guest::base::Base::open(&at, j.allow_other, recreate) {
        Ok(b) => b,
        Err(e) => {
            ready.set(Err(e.to_string()));
            roster.close(hub::CLOSE_WAIT);
            return Err(e);
        }
    };
    ready.set(Ok(base.clone()));
    let ran = run_join(j, h, padded::root_of(&at), &id, Some(base.clone()));
    roster.close(hub::CLOSE_WAIT);
    drop(served);
    let closed = base.close();
    ran.and(closed)
}

fn prepare_join(a: JoinArgs, quiet: bool) -> Result<Prepared, Coded> {
    prepare_join_in(a, quiet, None)
}

// everything `proj join` does before the session runs; `quiet` keeps stderr clear for a screen that is up.
// `shared` is the padded volume this process owns, when the owner starts the session of an attached terminal
fn prepare_join_in(
    mut a: JoinArgs,
    quiet: bool,
    shared: Option<SharedBase>,
) -> Result<Prepared, Coded> {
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
    let place = place_of(&a)?;
    if addr.is_some() && needs_path(&place) {
        return Err(coded(EXIT_USAGE, connect_needs_path()));
    }
    let dirs = setup_dirs()?;
    let here = Here::look(&dirs);
    // a mount point beside a hosted folder is not even made before it is known which project goes there
    let late = match (addr, place_path(&place)) {
        (Some(addr), Some(at)) => {
            check_loop(&here, at, Joining::Lan(addr))?;
            None
        }
        (None, Some(at)) if here.near(at) => Some(at.to_path_buf()),
        _ => None,
    };
    let seat = match &late {
        Some(at) if matches!(place, Place::Own(_)) => Seat::Own(Some(at.clone())),
        _ => seat_of(place)?,
    };
    let central = if quiet { central_quiet() } else { central()? };
    apply_join_defaults(&mut a, &central);
    if !quiet {
        update_hint(&dirs, &central);
    }
    let cache_cap = match a.cache_size {
        Some(c) => c,
        None => config::default_cache_cap(&dirs.cache)
            .map_err(ctx("cannot measure free space for the cache"))?,
    };
    // not yet connected: GuestCfg has no ram field until the guest lane lands; set `ram` from this value there
    let ram_pick = match a.ram_picked {
        Some(r) => r,
        None => ram_for_join(a.ram.as_deref(), &central)?,
    };
    let ram = ram_pick
        .cap()
        .map_err(|m| coded(EXIT_USAGE, format!("--ram: {m}")))?;
    let handoff = join_spec(&a, &name, cache_cap, ram_pick);
    #[cfg(windows)]
    if let Seat::Padded(Some(at)) = &seat
        && shared.is_none()
        && let Some(p) = owner_or_check(&dirs, at, &handoff)?
    {
        return Ok(p);
    }
    let (identity, trust) = load_keys(&dirs)?;
    let approvals = Arc::new(load_approvals(&dirs)?);
    let key = match (a.host_key.take(), addr) {
        (Some(k), _) => Some(k),
        // the one trusted host is only a guess, and this machine's own is never in the trust store
        (None, Some(at)) if a.host.is_none() && here.hosted_at(at) => None,
        (None, Some(_)) => connect_key(&trust, a.host.as_deref(), a.repair)?,
        (None, None) => None,
    };
    let (bus, wake) = UiBus::new(Role::Guest);
    bus.update(|s| {
        s.mount = seat.shown();
        s.host_addr = addr.map(|a| a.to_string());
        s.project = a.project.clone();
        s.stats.cache_cap = cache_cap;
    });
    let (cmd_tx, cmd_rx) = bounded(CMD_QUEUE);
    let (b, ctl_tx) = (bus.clone(), cmd_tx.clone());
    #[cfg(not(windows))]
    let _ = (shared, handoff);
    let work = move || -> io::Result<()> {
        let picked = match addr {
            Some(addr) => Picked {
                addr,
                key,
                project: a.project.clone(),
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
        let host = Hosting::lan(&picked, a.repair);
        b.update(|s| {
            s.discovering = false;
            s.host_addr = Some(picked.addr.to_string());
            if s.project.is_none() {
                s.project = picked.project.clone();
            }
        });
        let j = Joined {
            dirs,
            identity,
            trust,
            approvals,
            name,
            allow_other: a.allow_other,
            cache_cap,
            ram,
            bus: b,
            cmd_rx,
            ctl_tx,
        };
        let joining = Joining::Lan(picked.addr);
        if let Some(at) = &late {
            check_loop(&here, at, joining)?;
        }
        match seat {
            Seat::Own(mount) => {
                let mount = match mount {
                    Some(m) if late.is_some() => prepare_mount(&m)?,
                    Some(m) => m,
                    None => {
                        let project = picked
                            .project
                            .as_ref()
                            .ok_or_else(|| coded_io(EXIT_USAGE, "pass a MOUNTPOINT"))?;
                        let dir = mount_dir_name(project).map_err(|m| coded_io(EXIT_USAGE, m))?;
                        check_loop(&here, Path::new(&dir), joining)?;
                        prepare_mount(Path::new(&dir))?
                    }
                };
                let id = config::path_id(&mount);
                run_join(j, host, mount, &id, None)
            }
            #[cfg(windows)]
            Seat::Padded(at) => {
                let at = match at {
                    Some(at) => at,
                    None => {
                        let project = picked.project.as_ref().ok_or_else(|| {
                            coded_io(EXIT_USAGE, "pass a MOUNTPOINT or --into DIR")
                        })?;
                        let dir = mount_dir_name(project).map_err(|m| coded_io(EXIT_USAGE, m))?;
                        check_loop(&here, Path::new(&dir), joining)?;
                        resolve_base(Path::new(&dir))?
                    }
                };
                let handoff = JoinSpec {
                    connect: Some(picked.addr.to_string()),
                    host: None,
                    host_key: picked.key.as_ref().map(PublicKeys::export),
                    project: picked.project.as_ref().map(|p| p.as_str().to_owned()),
                    ..handoff
                };
                padded_join(j, host, at, shared, handoff)
            }
        }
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

pub(crate) fn api_coded(e: ApiError) -> Coded {
    let code = match &e {
        ApiError::NotSignedIn | ApiError::Transport(_) => EXIT_ENV,
        ApiError::PlanRequired { .. } => EXIT_AUTH,
        ApiError::NotFound(_) => EXIT_NO_MATCH,
        _ => EXIT_FAIL,
    };
    let (tag, retryable) = e.tag();
    coded(code, e.to_string()).tagged(&tag, retryable)
}

fn register_coded(e: session::RegisterError) -> Coded {
    match e {
        session::RegisterError::Api(e) => api_coded(e),
        session::RegisterError::NotRelay(name) => coded(
            EXIT_USAGE,
            format!("'{name}' is a cloud project; relay hosting needs a relay project"),
        ),
        e @ session::RegisterError::Renamed { .. } => coded(EXIT_AUTH, e.to_string()),
    }
}

const UNUSABLE_HOST_KEY: &str =
    "the server sent an unusable host key; run `proj login` again on the host";

fn net_coded(e: NetError) -> Coded {
    match e {
        NetError::Handshake(m) if m.contains("unusable host key") => coded(
            EXIT_AUTH,
            format!("{m}; run `proj login` again on the host"),
        ),
        NetError::Handshake(m) | NetError::Ended(m) => coded(EXIT_AUTH, m),
        NetError::Full(m) => coded(EXIT_FAIL, m).tagged("too_many_sessions", true),
        NetError::Io(e) => coded(EXIT_ENV, e.to_string()).tagged("network", true),
        NetError::KeyMismatch => coded(
            EXIT_AUTH,
            "the project host's key does not match; run `proj login` again on the host",
        ),
        other => coded(EXIT_FAIL, format!("{other:?}")),
    }
}

fn login_coded(e: LoginError) -> Coded {
    match e {
        LoginError::Api(e) => api_coded(e),
        LoginError::Denied | LoginError::Expired | LoginError::Rejected(_) => {
            coded(EXIT_AUTH, e.to_string())
        }
        LoginError::Network(m) => coded(EXIT_ENV, m).tagged("network", true),
        LoginError::NoEndpoint { .. } => coded(EXIT_ENV, e.to_string()),
        LoginError::Unreachable(_) => coded(EXIT_ENV, e.to_string()).tagged("network", true),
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

use session::url_host;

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
    if out.json() {
        print_line(&serde_json::json!({
            "signed_in": true,
            "server": cfg.url,
            "machine": done.machine_name,
            "ephemeral": done.ephemeral,
        }));
    } else {
        out.block(&acct_out::enrolled(
            out,
            &done.machine_name,
            url_host(&cfg.url),
            done.ephemeral,
        ));
    }
    Ok(EXIT_OK)
}

// one object on one line, out at once so that a caller can act on it
fn print_line(v: &serde_json::Value) {
    use std::io::Write as _;
    let mut to = io::stdout();
    let _ = writeln!(to, "{}", crate::output::json_for_terminal(&v.to_string()));
    let _ = to.flush();
}

// what `login --json` prints as soon as the code exists; the device code, which buys the token, stays here
fn device_code_object(dc: &login::DeviceCode) -> serde_json::Value {
    serde_json::json!({
        "url": dc.open_url(),
        "code": dc.user_code,
        "expires_in": dc.expires_in,
    })
}

// a token the server no longer takes, or a machine an older proj registered (426): sign in again instead of failing
fn stale_sign_in(e: &ApiError) -> bool {
    matches!(
        e,
        ApiError::NotSignedIn | ApiError::Status { status: 426, .. }
    )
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
                if out.json() {
                    print_line(&serde_json::json!({
                        "signed_in": true,
                        "server": cfg.url,
                        "email": me.user.email,
                        "already": true,
                    }));
                } else {
                    out.block(&acct_out::login_already(
                        out,
                        &me.user.email,
                        url_host(&cfg.url),
                    ));
                }
                return Ok(EXIT_OK);
            }
            Err(e) if stale_sign_in(&e) => {}
            Err(e) => return Err(api_coded(e)),
        }
    }
    let mut waiting = None;
    let signed = login::login(&dirs, &cfg, source, name.as_deref(), &mut |dc| {
        // no browser: the caller passes the link to a person
        if out.json() {
            print_line(&device_code_object(dc));
            return;
        }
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
    if out.json() {
        print_line(&serde_json::json!({
            "signed_in": true,
            "server": cfg.url,
            "email": acct.email,
        }));
    } else {
        out.block(&acct_out::login_done(out, &acct.email, url_host(&cfg.url)));
    }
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
    let id = match cmd {
        Some(MachinesCmd::Live { project }) => {
            return crate::remote::cmd::machines_live(out, project.as_deref());
        }
        Some(MachinesCmd::Show { machine, project }) => {
            return crate::remote::cmd::machines_show(out, project.as_deref(), &machine);
        }
        Some(MachinesCmd::Revoke { id }) => Some(id),
        None => None,
    };
    let dirs = setup_dirs()?;
    let acct = account(&dirs)?;
    let api = acct.api();
    let all = out
        .working("loading machines", || api.machines())
        .map_err(api_coded)?;
    match id {
        None => {
            out.block(&acct_out::machines(
                out,
                &all,
                &acct.machine_id,
                crate::tui::views::common::now_unix(),
            ));
            Ok(EXIT_OK)
        }
        Some(id) => {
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

// whether to ask: a person at a terminal is asked unless --yes; with no terminal, --yes is required
fn reset_epoch_asks(yes: bool, tty: bool) -> Result<bool, Coded> {
    match (yes, tty) {
        (true, _) => Ok(false),
        (false, true) => Ok(true),
        (false, false) => Err(coded(
            EXIT_USAGE,
            "pass --yes to reset the epoch mark without a prompt",
        )),
    }
}

fn reset_epoch_coded(e: crate::cloud::shared::ResetError) -> Coded {
    use crate::cloud::shared::ResetError;
    match e {
        ResetError::NotOwner => coded(EXIT_AUTH, e.to_string()),
        ResetError::NoMark | ResetError::NotBelow { .. } | ResetError::Unlogged(_) => {
            coded(EXIT_FAIL, e.to_string())
        }
        ResetError::Failed(f) => {
            let o = crate::remote::cloud::err(f);
            coded(crate::output::remote::error_exit(o.code), o.message)
                .tagged(o.code, o.code == "offline")
        }
    }
}

fn cmd_shared_reset_epoch(
    out: &Out,
    scope: Option<&str>,
    name: &str,
    yes: bool,
) -> Result<u8, Coded> {
    use std::io::Write as _;
    if scope.is_some() {
        return Err(coded(
            EXIT_USAGE,
            "name the project once: proj shared reset-epoch PROJECT",
        ));
    }
    let ask = reset_epoch_asks(yes, io::stdin().is_terminal() && !out.json())?;
    let dirs = setup_dirs()?;
    let api = account(&dirs)?.api();
    let p = out
        .working("looking up the project", || api.resolve_project(name))
        .map_err(api_coded)?;
    if p.mode != "cloud" {
        return Err(coded(
            EXIT_USAGE,
            format!(
                "'{}' is a relay project; only cloud projects have shared key epochs",
                p.name
            ),
        ));
    }
    let identity = Identity::load(dirs.trust_dir())
        .map_err(|e| coded(EXIT_ENV, format!("identity key: {e}")))?;
    let approvals = Approvals::load(dirs.trust_dir())
        .map_err(|e| coded(EXIT_ENV, format!("approvals store: {e}")))?;
    let shared = crate::cloud::shared::Shared::new(
        Arc::new(api),
        &p.id,
        Arc::new(identity),
        Arc::new(approvals),
        dirs.state.join("shared-spool"),
    );
    let plan = out
        .working("asking the server for its latest epoch", || {
            shared.epoch_reset_plan(&p.role)
        })
        .map_err(reset_epoch_coded)?;
    if !out.json() {
        out.block(&crate::output::remote::epoch_reset_plan(
            &p.name,
            plan.mark,
            plan.server,
        ));
    }
    if ask {
        print!("{}", crate::output::remote::epoch_reset_prompt());
        io::stdout().flush().ok();
        let mut line = String::new();
        io::stdin().read_line(&mut line).map_err(Coded::from)?;
        if !matches!(line.trim().to_ascii_lowercase().as_str(), "y" | "yes") {
            return Err(coded(EXIT_FAIL, "not confirmed; the mark is unchanged"));
        }
    }
    shared
        .reset_epoch(&plan, &p.name, &crate::exec::audit::dir(&dirs))
        .map_err(reset_epoch_coded)?;
    out.block(&crate::output::remote::epoch_reset_done(
        out.json(),
        &p.name,
        plan.mark,
        plan.server,
    ));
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
    if !out.json() {
        out.block(&acct_out::push_scan(
            out,
            plan.files.len(),
            plan.dirs.len(),
            plan.bytes,
        ));
    }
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
            if !out.json() {
                out.block(&acct_out::push_exists(out, name));
            }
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
        let host_key = PublicKeys::from_export(&info.host_key)
            .ok_or_else(|| coded(EXIT_FAIL, UNUSABLE_HOST_KEY))?;
        let hello = HsHello {
            proto: PROTO,
            role: Role::Guest,
            name: config::machine_name(None).map_err(|m| coded(EXIT_USAGE, m))?,
            verify: false,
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
    for n in &report.notes {
        out.warn(&view::clean(n, 200));
    }
    let incomplete = (report.conflicts > 0 || report.failed > 0).then(|| {
        format!(
            "{} entries conflicted, {} were refused and {} failed",
            stats.conflicts, stats.refused, stats.failed
        )
    });
    if out.json() {
        if let Some(why) = incomplete {
            return Err(coded(EXIT_FAIL, why));
        }
        print_json(
            out,
            &serde_json::json!({
                "project": project.name,
                "project_id": project.id,
                "server": acct.url,
                "path": root,
                "files": stats.files,
                "bytes": stats.bytes,
                "dirs": stats.dirs,
                "links": stats.links,
                "unchanged": stats.unchanged,
                "hook_samples": stats.hook_samples,
                "refused": report.refused,
            }),
        );
        return Ok(EXIT_OK);
    }
    out.block(&acct_out::push_summary(out, &project.name, &stats));
    if !report.refused.is_empty() {
        out.block(&acct_out::push_refused(out, &report.refused));
    }
    if let Some(why) = incomplete {
        out.warn(&why);
        return Ok(EXIT_FAIL);
    }
    Ok(EXIT_OK)
}

fn print_json(out: &Out, v: &serde_json::Value) {
    out.block(&format!("{}\n", crate::output::pretty(v)));
}

fn cmd_host_cloud(
    out: &Out,
    name: String,
    path: Option<PathBuf>,
    headless: bool,
    detached: Option<&Arc<detach::Report>>,
) -> Result<u8, Coded> {
    let root = host_root(path.as_deref())?;
    warn_secret_remote(out, &root);
    let dirs = setup_dirs()?;
    refuse_second_host(&dirs, &root)?;
    let central = central()?;
    update_hint(&dirs, &central);
    let (identity, _) = load_keys(&dirs)?;
    let approvals = Arc::new(
        Approvals::load(dirs.trust_dir())
            .map_err(|e| coded(EXIT_ENV, format!("approvals store: {e}")))?,
    );
    let acct = account(&dirs)?;
    let pname = if name.is_empty() {
        config::project_name(&root).as_str().to_owned()
    } else {
        name
    };
    Here::look(&dirs)
        .refuse_host(&root, &pname)
        .map_err(|m| coded(EXIT_USAGE, m))?;
    let proj_name = Name::new(&pname).unwrap_or_else(|_| config::project_name(&root));
    let (bus, wake) = UiBus::new(Role::Host);
    bus.update(|s| {
        s.project = Some(proj_name.clone());
        s.root = Some(root.clone());
        s.starting = true;
    });
    let (cmd_tx, cmd_rx) = bounded(CMD_QUEUE);
    let (hctl_tx, hctl_rx) = bounded(4);
    // the root's control socket is held before anything is registered: a second host of it fails here, so
    // it never gets far enough to end the first one's project. declared first, it is let go of last
    let _ctl = start_ctl(
        &dirs,
        "host",
        &config::path_id(&root),
        &bus,
        host_forget(hctl_tx.clone()),
        Some(host_approve(hctl_tx.clone())),
        None,
        Some(cmd_tx.clone()),
    )
    .map_err(ctx("control socket"))?;
    // hosting from here makes this machine the project's host
    let project = session::register_relay_project(&acct, &pname).map_err(register_coded)?;
    let label = format!("{}/{}", url_host(&acct.url), project.name);
    bus.update(|s| {
        s.host_addr = Some(label.clone());
        s.serves = Some(session::project_ref(&acct.url, &project.id));
    });
    // a relay project is a session: dropped on every way out, it deletes the project and its link
    let end = session::EndGuard::new(&dirs, &acct, &root, &project.id);
    record_link(&dirs, &root, &project.id, &project.name, &acct.url);
    let project_id = project.id.clone();
    let project_key = sandbox::project_key(&project);
    let state_dir = dirs.project_dir(&root);
    config::ensure_private_dir(&state_dir).map_err(ctx("project state directory"))?;
    let machine = config::machine_name(None).map_err(|m| coded(EXIT_USAGE, m))?;
    let approvals = relay_host::host_approvals(&approvals, &acct, &pname);
    let spec = node_spec(
        &dirs,
        &bus,
        identity.clone(),
        approvals.clone(),
        machine,
        root.clone(),
        project.id.clone(),
        Transport::Relay,
        Some(acct.clone()),
    );
    let (front, relay) = relay_host::start(RelayCfg {
        account: acct,
        project_id: project.id,
        project: proj_name.clone(),
        identity: identity.clone(),
        approvals,
        vouch: central.relay_vouch(),
        bus: bus.clone(),
        quit: cmd_tx.clone(),
    })
    .map_err(ctx("cloud connection"))?;
    let answering = match detached {
        Some(r) => Some(start_detached(r, &bus, hctl_tx, Some(relay.clone()))?),
        None => {
            watch_up(None, &bus, hctl_tx, Some(relay.clone()))?;
            None
        }
    };
    let mut cfg = HostCfg::new(root, dirs.config.clone(), state_dir);
    cfg.project = Some(proj_name);
    cfg.front = front;
    cfg.ctl = Some(hctl_rx);
    cfg.peer = Some(spec);
    let (b, r) = (bus.clone(), relay.clone());
    let res = drive(&bus, &wake, &cmd_tx, headless, move || {
        let _answering = answering;
        let out = crate::host::run(cfg, b, cmd_rx);
        r.stop();
        out
    });
    let fatal = relay.fatal();
    // kept for `proj stop --keep` and for a signal to a detached host, which nobody asked to end
    end.finish(
        relay.deposed() || bus.read().keep_relay,
        res.is_err() || fatal.is_some(),
    );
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

fn cmd_join_cloud(spec: &str, a: JoinArgs, headless: bool) -> Result<u8, Coded> {
    let p = prepare_join_cloud(spec, a, false, None, headless)?;
    drive(&p.bus, &p.wake, &p.cmds, headless, p.work)?;
    Ok(EXIT_OK)
}

const STARTUP_WAIT: Duration = Duration::from_secs(120);
const STARTUP_PAUSE_MAX: Duration = Duration::from_secs(15);

// the server cannot be reached or is failing, which a network still coming up at boot also looks like
fn passing(e: &ApiError) -> bool {
    matches!(
        e,
        ApiError::Transport(_)
            | ApiError::Status {
                status: 500..=599,
                ..
            }
    )
}

// repeats a startup call for as long as `again` accepts its failure and `limit` of pauses lasts, then fails as it did
fn outlast<T, E: std::fmt::Debug>(
    limit: Duration,
    pause: &mut dyn FnMut(Duration),
    again: impl Fn(&E) -> bool,
    mut call: impl FnMut() -> Result<T, E>,
) -> Result<T, E> {
    let mut waited = Duration::ZERO;
    let mut step = Duration::from_secs(1);
    loop {
        match call() {
            Err(e) if waited < limit && again(&e) => {
                eprintln!(
                    "proj: waiting for the proj server, trying again in {}s ({e:?})",
                    step.as_secs()
                );
                pause(step);
                waited += step;
                step = (step * 2).min(STARTUP_PAUSE_MAX);
            }
            done => return done,
        }
    }
}

// `join --cloud` up to the session: `quiet` keeps stderr clear for a screen that is up, and `shared` is the padded
// volume this process owns when the owner starts the session of an attached terminal
fn prepare_join_cloud(
    spec: &str,
    mut a: JoinArgs,
    quiet: bool,
    shared: Option<SharedBase>,
    unattended: bool,
) -> Result<Prepared, Coded> {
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
    let place = place_of(&a)?;
    let dirs = setup_dirs()?;
    let here = Here::look(&dirs);
    let late = place_path(&place)
        .filter(|at| here.near(at))
        .map(Path::to_path_buf);
    let mut seat = match &late {
        Some(at) if matches!(place, Place::Own(_)) => Seat::Own(Some(at.clone())),
        _ => seat_of(place)?,
    };
    let central = if quiet { central_quiet() } else { central()? };
    apply_join_defaults(&mut a, &central);
    if !quiet {
        update_hint(&dirs, &central);
    }
    let cache_cap = match a.cache_size {
        Some(c) => c,
        None => config::default_cache_cap(&dirs.cache)
            .map_err(ctx("cannot measure free space for the cache"))?,
    };
    // not yet connected: see prepare_join
    let ram_pick = match a.ram_picked {
        Some(r) => r,
        None => ram_for_join(a.ram.as_deref(), &central)?,
    };
    let ram = ram_pick
        .cap()
        .map_err(|m| coded(EXIT_USAGE, format!("--ram: {m}")))?;
    let handoff = JoinSpec {
        cloud: Some(spec.to_owned()),
        ..join_spec(&a, &name, cache_cap, ram_pick)
    };
    #[cfg(windows)]
    if let Seat::Padded(Some(at)) = &seat
        && shared.is_none()
        && let Some(p) = owner_or_check(&dirs, at, &handoff)?
    {
        return Ok(p);
    }
    let (identity, trust) = load_keys(&dirs)?;
    let approvals = Arc::new(load_approvals(&dirs)?);
    let acct = account(&dirs)?;
    // no signal handler is installed yet, so sigint and sigterm still end a waiting process
    let patience = if unattended {
        STARTUP_WAIT
    } else {
        Duration::ZERO
    };
    let mut pause = std::thread::sleep;
    let project = outlast(patience, &mut pause, passing, || {
        acct.api().resolve_project(spec)
    })
    .map_err(api_coded)?;
    let label = format!("{}/{}", url_host(&acct.url), project.name);
    if let Some(at) = &late {
        let joining = Joining::Cloud {
            id: &project.id,
            label: &label,
        };
        check_loop(&here, at, joining)?;
        if let Seat::Own(Some(m)) = &mut seat {
            *m = prepare_mount(at)?;
        }
    }
    #[cfg(windows)]
    if let Seat::Padded(None) = seat {
        let dir = Name::new(&project.name).map_err(|_| {
            coded(
                EXIT_USAGE,
                "the project name cannot name a folder; pass --into DIR",
            )
        })?;
        let dir = mount_dir_name(&dir).map_err(|m| coded(EXIT_USAGE, m))?;
        let joining = Joining::Cloud {
            id: &project.id,
            label: &label,
        };
        check_loop(&here, Path::new(&dir), joining)?;
        let at = resolve_base(Path::new(&dir)).map_err(Coded::from)?;
        if shared.is_none()
            && let Some(p) = owner_or_check(&dirs, &at, &handoff)?
        {
            return Ok(p);
        }
        seat = Seat::Padded(Some(at));
    }
    let acct_url = acct.url.clone();
    let project_id = project.id.clone();
    let transport = transport_of(&project.mode);
    let node_acct = acct.clone();
    let probe = acct.clone();
    let (bus, wake) = UiBus::new(Role::Guest);
    let dialer = CloudDialer::new(acct, project.id.clone(), label.clone()).with_bus(bus.clone());
    // the dialer's error no longer tells an outage from a refusal, so the server is asked again
    let outage = |e: &NetError| {
        matches!(e, NetError::Io(_))
            && probe
                .api()
                .connect(&project.id)
                .err()
                .is_none_or(|e| passing(&e))
    };
    let info =
        outlast(patience, &mut pause, outage, || dialer.connect_info()).map_err(net_coded)?;
    let host_key = PublicKeys::from_export(&info.host_key)
        .ok_or_else(|| coded(EXIT_FAIL, UNUSABLE_HOST_KEY))?;
    let relay_host = (transport == Transport::Relay)
        .then(|| pinned_relay_host(&dirs, &dialer, info.host_machine.as_deref(), &host_key))
        .flatten();
    let read_only = info.read_only || info.role == "viewer";
    bus.update(|s| {
        s.mount = seat.shown();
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
    #[cfg(not(windows))]
    let _ = (shared, handoff);
    let work = move || -> io::Result<()> {
        let j = Joined {
            dirs,
            identity,
            trust,
            approvals,
            name,
            allow_other: a.allow_other,
            cache_cap,
            ram,
            bus: b,
            cmd_rx,
            ctl_tx,
        };
        let host = Hosting {
            dialer: Arc::new(dialer),
            host_key: Some(host_key),
            repair: false,
            read_only,
            project_id: project_id.clone(),
            transport,
            account: Some(node_acct),
            host_addr: None,
            relay_host,
            link: Some((pname.clone(), acct_url)),
            tag: project_id,
        };
        match seat {
            Seat::Own(mount) => {
                let mount = match mount {
                    Some(m) => m,
                    None => {
                        let dir = Name::new(&pname)
                            .map_err(|_| coded_io(EXIT_USAGE, "pass a MOUNTPOINT"))?;
                        let dir = mount_dir_name(&dir).map_err(|m| coded_io(EXIT_USAGE, m))?;
                        let joining = Joining::Cloud {
                            id: &host.project_id,
                            label: &label,
                        };
                        check_loop(&here, Path::new(&dir), joining)?;
                        prepare_mount(Path::new(&dir))?
                    }
                };
                let id = config::path_id(&mount);
                run_join(j, host, mount, &id, None)
            }
            #[cfg(windows)]
            Seat::Padded(at) => {
                let at =
                    at.ok_or_else(|| coded_io(EXIT_USAGE, "pass a MOUNTPOINT or --into DIR"))?;
                padded_join(j, host, at, shared, handoff)
            }
        }
    };
    Ok(Prepared {
        bus,
        wake,
        cmds: cmd_tx,
        work: Box::new(work),
        ctl: None,
    })
}

fn cmd_sandbox(out: &Out, cmd: SandboxCmd, headless: bool) -> Result<u8, Coded> {
    let dirs = setup_dirs()?;
    // with --json nothing is asked, as without a terminal
    let interactive = !headless && !out.json();
    let r = match cmd {
        SandboxCmd::Up {
            project,
            name,
            mount,
            cd,
            vcpus,
            mem_mib,
            template,
            snapshot,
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
                template,
                snapshot,
                auto_suspend,
                max_run,
            },
            interactive,
        ),
        SandboxCmd::Ls => sandbox::list(out, &dirs),
        SandboxCmd::Options => sandbox::options(out, &dirs),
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
    r.map_err(|f| {
        let tag = f
            .tag()
            .map(|(code, retryable)| (code.to_owned(), retryable));
        let mut c = coded(f.code(), f.into_msg());
        c.tag = tag;
        c
    })
}

fn cmd_share(out: &Out, project: &str, email: Option<&str>, role: ShareRole) -> Result<u8, Coded> {
    let dirs = setup_dirs()?;
    let api = account(&dirs)?.api();
    let p = out
        .working("looking up the project", || api.resolve_project(project))
        .map_err(api_coded)?;
    match email {
        None => {
            let roster = out
                .working("loading members", || api.roster(&p.id))
                .map_err(api_coded)?;
            if out.json() {
                let members: Vec<_> = roster
                    .members
                    .iter()
                    .map(|m| {
                        serde_json::json!({"user_id": m.user_id, "email": m.email, "role": m.role})
                    })
                    .collect();
                let invites: Vec<_> = roster
                    .invites
                    .iter()
                    .map(|i| serde_json::json!({"id": i.id, "email": i.email, "role": i.role}))
                    .collect();
                print_json(
                    out,
                    &serde_json::json!({
                        "project": p.name,
                        "project_id": p.id,
                        "members": members,
                        "invites": invites,
                    }),
                );
            } else {
                out.block(&acct_out::members(out, &roster.members, &roster.invites));
            }
        }
        Some(e) => {
            let roster = out
                .working("loading members", || api.roster(&p.id))
                .map_err(api_coded)?;
            let was = roster
                .members
                .iter()
                .find(|m| m.email.eq_ignore_ascii_case(e))
                .map(|m| m.role.as_str());
            out.working(
                if was.is_some() {
                    "changing the role"
                } else {
                    "inviting"
                },
                || api.add_member(&p.id, e, role.as_str()),
            )
            .map_err(api_coded)?;
            if out.json() {
                print_json(
                    out,
                    &serde_json::json!({
                        "project": p.name,
                        "project_id": p.id,
                        "email": e,
                        "role": role.as_str(),
                        "previous_role": was,
                        // a new invitee has access once they accept
                        "invited": was.is_none(),
                    }),
                );
            } else {
                out.block(&match was {
                    Some(was) => acct_out::role_set(out, e, &p.name, role.as_str(), was),
                    None => acct_out::shared(out, e, &p.name, role.as_str()),
                });
            }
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
    let roster = out
        .working("loading members", || api.roster(&p.id))
        .map_err(api_coded)?;
    if let Some(m) = roster
        .members
        .iter()
        .find(|m| m.email.eq_ignore_ascii_case(email))
    {
        out.working("removing access", || api.remove_member(&p.id, &m.user_id))
            .map_err(api_coded)?;
    } else if let Some(i) = roster
        .invites
        .iter()
        .find(|i| i.email.eq_ignore_ascii_case(email))
    {
        out.working("withdrawing the invitation", || {
            api.withdraw_invite(&p.id, &i.id)
        })
        .map_err(api_coded)?;
    } else {
        return Err(coded(
            EXIT_NO_MATCH,
            format!("{email} has no access to '{}'", p.name),
        ));
    }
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
                .working("creating the token", || api.create_cache_token(&name, None))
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
    let cfg = buildcache::effective_config(&root, &defaults).map_err(|m| coded(EXIT_USAGE, m))?;
    if !cfg.enabled {
        eprintln!("{}", warn_line(CACHE_OFF_HINT));
        return Ok(None);
    }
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
            let r = r.trim();
            if let Some(e) = r.strip_prefix("error ") {
                out.warn(&format!(
                    "a running session could not forget '{}': {}",
                    view::clean(sel, 64),
                    view::clean(e, 200)
                ));
            }
            live += r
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
    // a relay host that is not running still denies the key, so the next start refuses it
    let store = load_approvals(&dirs)?;
    let mut named: Vec<(PeerKey, Name)> = store
        .matching(sel)
        .into_iter()
        .map(|a| (a.key, a.name))
        .collect();
    // a machine never approved here is denied by its full key id
    if named.is_empty()
        && let Some(k) = PeerKey::from_b64(sel.trim())
        && !store.denied().iter().any(|d| d.key == k)
    {
        named.push((
            k,
            Name::new(&k.fpr_hex()).map_err(|e| coded(EXIT_FAIL, format!("{e:?}")))?,
        ));
    }
    let mut denied = 0usize;
    for (key, name) in &named {
        let r = store
            .revoke(key, name, trust::now_unix())
            .map_err(ctx("cannot update the approvals"))?;
        let gone = std::iter::once((*key, name.clone()))
            .chain(r.vouched.into_iter().map(|a| (a.key, a.name)));
        for (k, n) in gone {
            out.block(&local_out::trusted(
                out,
                "denied",
                if k == *key {
                    "relay guest"
                } else {
                    "vouched by it"
                },
                &view::clean(n.as_str(), 64),
                &k.fpr_hex(),
            ));
            denied += 1;
        }
    }
    if gone.is_empty() && denied == 0 {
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
        Role::Peer => "peer",
    }
}

fn cmd_trust_add(out: &Out, key: &str, role: RoleArg, name: Option<&str>) -> Result<u8, Coded> {
    let public = PublicKeys::from_export(key).ok_or_else(|| {
        let why = if PeerKey::from_b64(key).is_some() {
            "that is a key from an older proj: run proj update on the other machine, then pass the proj-pub3: line of proj key show --export"
        } else {
            "not a proj public key: expected the proj-pub3: line of proj key show --export"
        };
        coded(EXIT_USAGE, why)
    })?;
    let key = public.id();
    let role = match role {
        RoleArg::Host => Role::Host,
        RoleArg::Guest => Role::Guest,
    };
    let dirs = setup_dirs()?;
    let (identity, trust) = load_keys(&dirs)?;
    if public == identity.public {
        return Err(coded(
            EXIT_USAGE,
            "that is this machine's own key: joining a project it hosts itself needs no trust; to trust another machine, run proj key show on that one",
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
            public,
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
    let (slot, shown, id) = match pinned_id {
        Some(id) => (
            cloud::dialer::PinSlot::Project(id.clone()),
            spec.to_owned(),
            id,
        ),
        None => {
            let acct = account(&dirs)?;
            let api = acct.api();
            let p = api.resolve_project(spec).map_err(api_coded)?;
            let shown = format!("{}/{}", p.owner_email, p.name);
            // a relay project's host is pinned per machine, for every project it hosts
            let machine = match p.mode.as_str() {
                "relay" => Some(api.host(&p.id).map_err(api_coded)?.machine_id.ok_or_else(
                    || coded(EXIT_NO_MATCH, format!("'{shown}' has no host machine now")),
                )?),
                _ => None,
            };
            let label = format!("{}/{}", url_host(&acct.url), p.name);
            let dialer = CloudDialer::new(acct, p.id.clone(), label);
            let slot = dialer.slot(machine.as_deref()).map_err(net_coded)?;
            (slot, shown, p.id)
        }
    };
    let reset = pins
        .reset_at(&slot)
        .map_err(ctx("cannot update the pinned cloud keys"))?;
    // the project may be hosted by another machine, or by proj cloud, from now on
    let unbound = pins
        .unbind(&id)
        .map_err(ctx("cannot update the pinned cloud keys"))?;
    if reset || unbound {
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

fn load_approvals(dirs: &Dirs) -> Result<Approvals, Coded> {
    Approvals::load(dirs.trust_dir()).map_err(|e| coded(EXIT_ENV, format!("approvals store: {e}")))
}

// how a machine was approved, where the approval holds and when it lapses
fn via_word(g: &approvals::Grant) -> String {
    let via = match &g.approval.via {
        approvals::Via::Vouch(k) => format!("vouch:{}", k.fpr_hex()),
        other => other.encode(),
    };
    let scope = match &g.scope {
        Some(p) => format!("project {}", view::clean(p, 40)),
        None => "lan".to_owned(),
    };
    match g.until {
        Some(u) => format!("{via}, {scope}, until {}", crate::cloud::shared::rfc3339(u)),
        None => format!("{via}, {scope}"),
    }
}

fn cmd_trust_list(out: &Out) -> Result<u8, Coded> {
    let dirs = setup_dirs()?;
    let trust =
        Trust::load(dirs.trust_dir()).map_err(|e| coded(EXIT_ENV, format!("trust store: {e}")))?;
    let store = load_approvals(&dirs)?;
    let entries = trust.entries();
    let (approved, denied) = (store.grants(), store.denied());
    if entries.is_empty() && approved.is_empty() && denied.is_empty() {
        out.note("no trusted peers");
        return Ok(EXIT_NO_MATCH);
    }
    if !entries.is_empty() {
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
    }
    // a deny overrides an approval still on file, so a denied key shows once, as denied
    let mut rows: Vec<(String, String, String, String)> = approved
        .iter()
        .filter(|g| !denied.iter().any(|d| d.key == g.approval.key))
        .map(|g| {
            (
                approvals::ceiling_word(g.approval.ceiling).to_owned(),
                g.approval.key.fpr_hex(),
                view::clean(g.approval.name.as_str(), 64),
                via_word(g),
            )
        })
        .collect();
    rows.extend(denied.iter().map(|d| {
        (
            "denied".to_owned(),
            d.key.fpr_hex(),
            view::clean(d.name.as_str(), 64),
            "proj trust allow".to_owned(),
        )
    }));
    if !rows.is_empty() {
        out.block(&local_out::relay_list(out, &rows));
    }
    Ok(EXIT_OK)
}

fn allow_in(store: &Approvals, sel: &str) -> Result<Vec<approvals::Denial>, Coded> {
    store.allow(sel).map_err(ctx("cannot update the approvals"))
}

fn cmd_trust_allow(out: &Out, sel: &str) -> Result<u8, Coded> {
    let dirs = setup_dirs()?;
    let lifted = allow_in(&load_approvals(&dirs)?, sel)?;
    if lifted.is_empty() {
        out.note(&format!(
            "no denied machine matches '{}'",
            view::clean(sel, 64)
        ));
        return Ok(EXIT_NO_MATCH);
    }
    for d in &lifted {
        out.block(&local_out::trusted(
            out,
            "allowed",
            "relay guest",
            &view::clean(d.name.as_str(), 64),
            &d.key.fpr_hex(),
        ));
    }
    out.note("each must be approved again by its code the next time it connects");
    Ok(EXIT_OK)
}

// account ids come from the server and end up in a hash, never in a path, but stay plain
fn account_ok(a: &str) -> bool {
    !a.is_empty()
        && a.len() <= 64
        && a.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

// the pin slot a host machine of this account is pinned under, for the server the account signs in to
fn host_pin_slot(
    server_url: &str,
    account: &str,
    machine: &str,
) -> Result<cloud::dialer::PinSlot, Coded> {
    if !account_ok(account) {
        return Err(coded(
            EXIT_USAGE,
            format!("'{account}' is not an account id"),
        ));
    }
    Ok(cloud::dialer::PinSlot::Host {
        account: cloud::dialer::account_tag(server_url, account),
        machine: machine.to_owned(),
    })
}

// true when it pinned the key; a different key already pinned is refused and kept
fn pin_host_into(
    pins: &Pins,
    slot: &cloud::dialer::PinSlot,
    public: &PublicKeys,
    machine: &str,
) -> Result<bool, Coded> {
    let verdict = pins
        .check_at(slot, public)
        .map_err(|e| coded(EXIT_USAGE, format!("host machine {machine}: {e}")))?;
    match verdict {
        cloud::dialer::PinCheck::Match => Ok(false),
        cloud::dialer::PinCheck::New => {
            pins.pin_at(slot, public)
                .map_err(ctx("cannot store the pinned host key"))?;
            Ok(true)
        }
        cloud::dialer::PinCheck::Mismatch(old) => Err(coded(
            EXIT_AUTH,
            format!(
                "host machine {} is pinned with another key ({}, given {}); the pin is kept. \
                 If the host was set up again, `proj trust reset-cloud PROJECT` clears it first",
                view::clean(machine, 64),
                old.fpr_hex(),
                public.fpr_hex()
            ),
        )),
    }
}

fn cmd_trust_pin_host(out: &Out, account: &str, machine: &str, key: &str) -> Result<u8, Coded> {
    let public = PublicKeys::from_export(key.trim()).ok_or_else(|| {
        coded(
            EXIT_USAGE,
            "not a proj public key: expected the proj-pub3: line of proj key show --export",
        )
    })?;
    let dirs = setup_dirs()?;
    let env = settings::env_url();
    let (cfg, _) = CloudCfg::resolve(None, env.as_deref(), central()?.server())
        .map_err(|m| coded(EXIT_USAGE, m))?;
    let slot = host_pin_slot(&cfg.url, account, machine)?;
    if pin_host_into(&Pins::new(&dirs.state), &slot, &public, machine)? {
        out.block(&local_out::trusted(
            out,
            "pinned",
            "host machine",
            &view::clean(machine, 64),
            &public.fpr_hex(),
        ));
    } else {
        out.note(&format!(
            "host machine {} is pinned already",
            view::clean(machine, 64)
        ));
    }
    Ok(EXIT_OK)
}

fn cmd_key_show(out: &Out, export: bool) -> Result<u8, Coded> {
    let dirs = setup_dirs()?;
    let id = Identity::load_or_create(dirs.trust_dir())
        .map_err(|e| coded(EXIT_ENV, format!("identity key: {e}")))?;
    let value = if export {
        id.public.export()
    } else {
        id.public.fpr_hex()
    };
    out.block(&local_out::key_show(out, &value, !export));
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
                    let listen = val(line, "listen");
                    let host = val(line, "host");
                    match (listen.is_empty(), host.is_empty()) {
                        (false, false) => format!("listening on {listen}, online as {host}"),
                        (true, false) => format!("online as {host}"),
                        _ => format!("listening on {listen}"),
                    }
                } else {
                    format!("host {}", val(line, "host"))
                };
                out.push_str(&format!(
                    "{role} {}  {place}  {addr}  pid {}",
                    val(line, "project"),
                    val(line, "pid")
                ));
                let version = val(line, "version");
                if !version.is_empty() {
                    out.push_str(&format!("  proj {version}"));
                }
                out.push('\n');
                if val(line, "detached") == "true" {
                    let log = field(line, "log")
                        .map(|v| view::clean(&tui::unescape(v), 4096))
                        .unwrap_or_default();
                    out.push_str(&format!("  detached, log {log}\n"));
                }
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
    let reports: Vec<String> = ctl::reports(&dirs.ctl_sockets(), &never())
        .into_iter()
        .map(|(_, r)| r)
        .filter(|r| r.starts_with("session "))
        .collect();
    let installed = env!("CARGO_PKG_VERSION");
    if out.json() {
        let objs: Vec<String> = reports
            .iter()
            .map(|r| tui::report_json(&mark_outdated(r, installed)))
            .collect();
        println!("[{}]", objs.join(","));
    } else if reports.is_empty() {
        out.note("no running proj session");
    } else if out.styled() {
        out.block(&status_out::status(out, &reports));
    } else {
        let text: Vec<String> = reports.iter().map(|r| human_status(r)).collect();
        print!("{}", text.join("\n"));
    }
    if !out.json() {
        for note in reports.iter().filter_map(|r| outdated_note(r, installed)) {
            out.note(&note);
        }
    }
    Ok(if reports.is_empty() {
        EXIT_NOT_RUNNING
    } else {
        EXIT_OK
    })
}

// the session record of a report whose session runs an older proj than `installed`, with that version when it
// says one: a record without a version is from before sessions said it
fn older_session<'a>(report: &'a str, installed: &str) -> Option<(&'a str, Option<&'a str>)> {
    let line = report.lines().find(|l| l.starts_with("session "))?;
    let Some(v) = field(line, "version") else {
        return Some((line, None));
    };
    let older = update::parse_version(v)? < update::parse_version(installed)?;
    older.then_some((line, Some(v)))
}

fn mark_outdated(report: &str, installed: &str) -> String {
    match older_session(report, installed) {
        Some((line, _)) => report.replacen(
            line,
            &format!("{line} outdated=true installed={installed}"),
            1,
        ),
        None => report.to_owned(),
    }
}

fn outdated_note(report: &str, installed: &str) -> Option<String> {
    let (line, version) = older_session(report, installed)?;
    let name = field(line, "project").map_or_else(|| "a project".to_owned(), tui::unescape);
    let runs = version.map_or_else(|| "an older proj".to_owned(), |v| format!("proj {v}"));
    Some(format!(
        "the session of {} runs {} and proj {installed} is installed; restart it to pick the new version up",
        view::clean(&name, 64),
        view::clean(&runs, 40),
    ))
}

// one session's records as a host prints them, or the block of `status` for a person
fn print_session(out: &Out, report: &str) {
    let report = format!("{}\n", report.trim_end());
    if out.json() {
        println!("{}", tui::report_json(&report));
    } else if out.styled() {
        out.block(&status_out::status(out, &[report]));
    } else {
        out.block(&report);
    }
}

// the command line of the launcher: the same host, with nothing left to resolve from this directory
fn launch_args(a: &HostArgs, cloud: Option<&str>, root: &Path, report: &Path) -> Vec<OsString> {
    let mut v: Vec<OsString> = vec!["--no-tui".into(), "host".into()];
    if a.no_pair {
        v.push("--no-pair".into());
    }
    if let Some(l) = a.listen {
        v.push(format!("--listen={l}").into());
    }
    if a.no_mdns {
        v.push("--no-mdns".into());
    }
    if a.all_interfaces {
        v.push("--all-interfaces".into());
    }
    match cloud {
        Some("") => v.push("--cloud".into()),
        Some(name) => v.push(format!("--cloud={name}").into()),
        None => {}
    }
    let mut launch = OsString::from(detach::LAUNCH_FLAG);
    launch.push(report);
    v.push(launch);
    v.push("--".into());
    v.push(root.into());
    v
}

// an older host does not know the request and has nothing to say about starting
fn wait_until_up(sock: &Path) -> Result<(), Coded> {
    loop {
        match ctl::request_session(sock, &SessionReq::Up) {
            Ok(r) if r == "starting\n" => thread::sleep(FOLLOW_EVERY),
            Ok(_) => return Ok(()),
            Err(e) => {
                return Err(coded(
                    EXIT_FAIL,
                    format!(
                        "the other host of this directory ended before it was up ({e}); run this again"
                    ),
                ));
            }
        }
    }
}

const ENDS_WITH_ITS_COMMAND: &str = "that host ends with the command that started it, which `--detach` here does not change; stop it and run this again for one that keeps running";

// what the running host's own report leaves to be said to a `--detach` caller
fn hosted_notes(sock: &Path, report: &str, cloud: bool) -> Vec<&'static str> {
    let mut notes = Vec::new();
    let detached = report.lines().next().and_then(|l| field(l, "detached")) == Some("true");
    if !detached {
        notes.push(ENDS_WITH_ITS_COMMAND);
    }
    if cloud && uplink::parse_host(sock.to_path_buf(), report).is_some_and(|h| h.online.is_none()) {
        notes.push("it serves the lan only; `proj host --upgrade` takes it online");
    }
    notes
}

fn already_hosted(out: &Out, sock: &Path, cloud: bool) -> Result<u8, Coded> {
    out.working("waiting for the running host", || wait_until_up(sock))?;
    let report =
        ctl::request(sock, &CtlReq::Status).map_err(ctx("the running host did not answer"))?;
    print_session(out, &report);
    for note in hosted_notes(sock, &report, cloud) {
        out.note(note);
    }
    Ok(EXIT_OK)
}

// `host --detach`: checks what can be checked here, then leaves the session to a process of its own
fn cmd_host_detach(out: &Out, a: HostArgs, cloud: Option<String>) -> Result<u8, Coded> {
    let root = host_root(a.path.as_deref())?;
    warn_secret_remote(out, &root);
    let dirs = setup_dirs()?;
    central()?;
    let running = || detach::running_at(&dirs, &root).map_err(ctx("control socket"));
    if let Some(sock) = running()? {
        return already_hosted(out, &sock, cloud.is_some());
    }
    if cloud.is_some() {
        account(&dirs)?;
    }
    let state_dir = dirs.project_dir(&root);
    config::ensure_private_dir(&state_dir).map_err(ctx("project state directory"))?;
    let mut tag = [0u8; 6];
    getrandom::fill(&mut tag).map_err(|e| coded(EXIT_FAIL, e.to_string()))?;
    let report = state_dir.join(format!("detach-{}.report", trust::hex(&tag)));
    let args = launch_args(&a, cloud.as_deref(), &root, &report);
    let sockets = dirs
        .ctl_socket_candidates("host", &config::path_id(&root))
        .map_err(ctx("control socket"))?;
    let (outcome, warning) = detach::start(&report, &args, &sockets).map_err(Coded::from)?;
    if let Some(w) = warning {
        out.warn(&view::clean(&w, 400));
    }
    match outcome {
        detach::Outcome::Ready(record) => {
            print_session(out, &record);
            Ok(EXIT_OK)
        }
        // another command may have hosted the root in the meantime
        detach::Outcome::Failed { code, msg } => match running()? {
            Some(sock) => already_hosted(out, &sock, cloud.is_some()),
            None => Err(coded(code, msg)),
        },
    }
}

const OLD_HOST: &str = "runs an older proj that does not take this request; restart it (quit it, then `proj host` again)";
const READY_POLL: Duration = Duration::from_millis(50);
const STOP_WAIT: Duration = Duration::from_secs(30);
const FOLLOW_EVERY: Duration = Duration::from_millis(250);

fn stopped_text(project: &str, online: Option<&str>, keep: bool, gone: bool) -> String {
    let head = if gone {
        format!("stopped the host of {project}")
    } else {
        format!("asked the host of {project} to stop; it is still shutting down")
    };
    // what the host was asked for; whether the server heard it is not known here
    match online {
        Some(label) if keep => format!(
            "{head}; it was asked to keep the relay project {label}: hosting it again within 24 hours takes back the same project and its shares, if it is still there"
        ),
        Some(label) => format!(
            "{head}; it deletes the relay project {label} and its shares if it can reach the server and still hosts it, which `proj projects` shows"
        ),
        None => head,
    }
}

// what `stop --json` prints; only a relay project can be kept
fn stopped_object(
    host: &uplink::RunningHost,
    pid: Option<u32>,
    keep: bool,
    gone: bool,
) -> serde_json::Value {
    serde_json::json!({
        "project": host.project,
        "root": host.root,
        "pid": pid,
        "kept": keep && host.online.is_some(),
        // false while it is still shutting down
        "stopped": gone,
    })
}

// what `accept --json` and `reject --json` print
fn answered_object(id: &str, answer: Answer, project: &str) -> serde_json::Value {
    let mut v = serde_json::json!({"id": id, "project": project});
    match answer {
        Answer::Accept { role, remember } => {
            v["answer"] = "accepted".into();
            if let Some(role) = role {
                v["role"] = approvals::ceiling_word(role).into();
            }
            if remember {
                v["remember"] = true.into();
            }
        }
        Answer::Reject { forever } => {
            v["answer"] = "rejected".into();
            if forever {
                v["forever"] = true.into();
            }
        }
    }
    v
}

fn cmd_stop(out: &Out, project: Option<&str>, keep: bool) -> Result<u8, Coded> {
    let dirs = Dirs::discover().map_err(ctx("cannot locate the proj directories"))?;
    let hosts = uplink::running_hosts(&dirs);
    let cwd = env::current_dir().ok();
    let host = uplink::pick_host(&hosts, project, cwd.as_deref())
        .map_err(|m| coded(EXIT_NOT_RUNNING, m))?;
    // asked while it still answers
    let pid = ctl::request(&host.sock, &CtlReq::Status)
        .ok()
        .and_then(|r| field(r.lines().next()?, "pid")?.parse().ok());
    let reply = ctl::request_session(&host.sock, &SessionReq::Stop { keep })
        .map_err(ctx("the host did not answer"))?;
    if ctl::is_unknown_request(&reply) {
        return Err(coded(
            EXIT_FAIL,
            format!("the host of {} {OLD_HOST}", host.project),
        ));
    }
    if reply != "stopping\n" {
        let why = reply.trim();
        return Err(coded(
            EXIT_FAIL,
            why.strip_prefix("error ").unwrap_or(why).to_owned(),
        ));
    }
    let gone = out.working("stopping the host", || {
        let until = std::time::Instant::now() + STOP_WAIT;
        while ctl::request(&host.sock, &CtlReq::Status).is_ok() {
            if std::time::Instant::now() >= until {
                return false;
            }
            thread::sleep(READY_POLL);
        }
        true
    });
    if out.json() {
        print_json(out, &stopped_object(host, pid, keep, gone));
    } else {
        out.note(&stopped_text(
            &host.project,
            host.online.as_deref(),
            keep,
            gone,
        ));
    }
    Ok(EXIT_OK)
}

// the log path a running host reports, None when it is not detached
fn log_of(sock: &Path) -> Option<PathBuf> {
    let report = ctl::request(sock, &CtlReq::Status).ok()?;
    let line = report.lines().next()?;
    field(line, "log").map(|v| PathBuf::from(tui::unescape(v)))
}

fn cmd_logs(project: Option<&str>, follow: bool) -> Result<u8, Coded> {
    use std::io::Write as _;
    let dirs = Dirs::discover().map_err(ctx("cannot locate the proj directories"))?;
    let hosts = uplink::running_hosts(&dirs);
    let cwd = env::current_dir().ok();
    // a running host named or around this directory, then the log an ended one left, then the only one running
    let picked = uplink::pick_host(&hosts, project, cwd.as_deref());
    let around = |h: &&uplink::RunningHost| cwd.as_ref().is_some_and(|c| c.starts_with(&h.root));
    let mut running = picked
        .as_ref()
        .ok()
        .copied()
        .filter(|h| project.is_some() || around(h));
    let mut stopped = None;
    if running.is_none() {
        stopped = detach::stopped_log(&dirs, project, cwd.as_deref());
        if stopped.is_none() {
            running = picked.as_ref().ok().copied();
        }
    }
    let (log, sock) = match (running, stopped) {
        (Some(h), _) => {
            let log = log_of(&h.sock).ok_or_else(|| {
                coded(
                    EXIT_NO_MATCH,
                    format!(
                        "the host of {} is not detached: its output is where it was started",
                        h.project
                    ),
                )
            })?;
            (log, Some(&h.sock))
        }
        (None, Some(log)) => (log, None),
        (None, None) => {
            return Err(coded(
                EXIT_NOT_RUNNING,
                picked.err().unwrap_or_else(|| "no host log".to_owned()),
            ));
        }
    };
    let mut reader = detach::Follower::new(log);
    let mut to = io::stdout();
    let shown = to.is_terminal();
    loop {
        // asked before reading, so the last lines of a host that just ended are not missed
        let more = follow && sock.is_some_and(|s| ctl::request(s, &CtlReq::Status).is_ok());
        let chunk = reader.read(!more).map_err(ctx("cannot read the log"))?;
        let wrote = if shown {
            let text = crate::output::style::safe_text(&String::from_utf8_lossy(&chunk));
            to.write_all(text.as_bytes())
        } else {
            to.write_all(&chunk)
        };
        // whoever read this went away
        if wrote.and_then(|()| to.flush()).is_err() || !more {
            return Ok(EXIT_OK);
        }
        thread::sleep(FOLLOW_EVERY);
    }
}

// the sessions `sync` means: every joined one of that name, or the one at that path; else the one around this
// directory, else the only one
fn sync_sessions<'a>(
    all: &'a [project_ctx::Session],
    wanted: Option<&str>,
    cwd: Option<&Path>,
) -> Result<Vec<&'a project_ctx::Session>, Coded> {
    let none = |why: String| coded(EXIT_NOT_RUNNING, why);
    if let Some(spec) = wanted {
        let at = crate::sys::paths::canonicalize(Path::new(spec)).ok();
        let named = |s: &&project_ctx::Session| s.project.as_deref() == Some(spec);
        // a host has nothing of its own to deliver, so the name means the mounts beside it
        let joined: Vec<_> = all
            .iter()
            .filter(|s| named(s) && s.role != "host")
            .collect();
        if !joined.is_empty() {
            return Ok(joined);
        }
        let hits: Vec<_> = all
            .iter()
            .filter(|s| named(s) || at.as_ref() == Some(&s.root))
            .collect();
        return match hits.as_slice() {
            [_] => Ok(hits),
            [] => Err(none(format!("no running proj session is called '{spec}'"))),
            _ => Err(coded(
                EXIT_USAGE,
                format!(
                    "several running sessions are called '{spec}'; give the root or mount instead"
                ),
            )),
        };
    }
    if let Some(s) = cwd.and_then(|c| project_ctx::deepest(c, all)) {
        return Ok(vec![s]);
    }
    match all {
        [one] => Ok(vec![one]),
        [] => Err(none("no running proj session".to_owned())),
        _ => Err(coded(
            EXIT_USAGE,
            "several sessions are running; name one, or run this inside its directory",
        )),
    }
}

// longest wait for the kernel to hand over what it holds, when the timeout is shorter
const FLUSH_WAIT: Duration = Duration::from_secs(5);

fn flush_kernel(mount: &Path, wait: Duration) -> Result<(), Coded> {
    let (tx, rx) = bounded(1);
    let at = mount.to_path_buf();
    thread::spawn(move || {
        let _ = tx.send(crate::sys::flush_mount(&at));
    });
    match rx.recv_timeout(wait) {
        Ok(Ok(())) => Ok(()),
        // nothing is mounted there yet, so the kernel holds nothing for it
        Ok(Err(e)) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Ok(Err(e)) => Err(coded(
            EXIT_FAIL,
            format!("cannot flush {}: {e}", mount.display()),
        )),
        Err(_) => Err(coded(
            EXIT_FAIL,
            "the kernel is still writing to the mount; edits are waiting",
        )
        .tagged("timeout", true)),
    }
}

fn sync_end(s: &project_ctx::Session, timeout: Duration) -> Result<settle::End, Coded> {
    let name = s.project.as_deref().unwrap_or("this project");
    let started = std::time::Instant::now();
    if s.role != "host" {
        flush_kernel(&s.root, timeout.max(FLUSH_WAIT))?;
    }
    settle::wait(timeout.saturating_sub(started.elapsed()), |pass| {
        let reply = ctl::request_session(&s.socket, &SessionReq::Sync { pass })?;
        if ctl::is_unknown_request(&reply) {
            return Err(io::Error::new(io::ErrorKind::Unsupported, "older session"));
        }
        settle::Left::parse(&reply)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "malformed answer"))
    })
    .map_err(|e| match e.kind() {
        io::ErrorKind::Unsupported => coded(
            EXIT_FAIL,
            format!(
                "the session of {name} runs an older proj that does not take this request; restart it (quit it, then join or host again)"
            ),
        ),
        _ => coded(
            EXIT_NOT_RUNNING,
            format!("the session of {name} did not answer: {e}"),
        ),
    })
}

// waits for all of them at once; what is left is the sum, and a refusal says more than a wait
fn sync_with(sessions: &[&project_ctx::Session], timeout: Duration) -> Result<(), Coded> {
    let ends: Vec<_> = thread::scope(|sc| {
        let asked: Vec<_> = sessions
            .iter()
            .map(|s| sc.spawn(|| sync_end(s, timeout)))
            .collect();
        asked
            .into_iter()
            .map(|t| t.join().expect("a sync wait does not panic"))
            .collect()
    });
    let (mut waiting, mut refused) = (0, 0);
    for end in ends {
        match end? {
            settle::End::Settled => {}
            settle::End::Waiting(n) => waiting += n,
            settle::End::Refused(n) => refused += n,
        }
    }
    match (refused, waiting) {
        (0, 0) => Ok(()),
        (0, n) => Err(coded(
            EXIT_FAIL,
            format!("edits still waiting to reach the host: {n}"),
        )
        .tagged("timeout", true)),
        (n, _) => Err(coded(
            EXIT_FAIL,
            format!(
                "edits that did not reach the host: {n}; it refused them or they failed, `proj status` names them"
            ),
        )
        .tagged("refused", false)),
    }
}

fn cmd_sync(out: &Out, project: Option<&str>, timeout: u64) -> Result<u8, Coded> {
    let dirs = Dirs::discover().map_err(ctx("cannot locate the proj directories"))?;
    let sessions = project_ctx::sessions(&dirs.ctl_sockets());
    let cwd = env::current_dir()
        .ok()
        .map(|c| crate::sys::paths::canonicalize(&c).unwrap_or(c));
    let picked = sync_sessions(&sessions, project, cwd.as_deref())?;
    out.working("waiting for the host", || {
        sync_with(&picked, Duration::from_secs(timeout))
    })?;
    let Some(s) = picked.first() else {
        return Ok(EXIT_OK);
    };
    if out.json() {
        print_json(
            out,
            &serde_json::json!({
                "synced": true, "project": s.project, "role": s.role, "sessions": picked.len(),
            }),
        );
    } else if s.role == "host" {
        out.note("this machine hosts the project: its files are the project, so nothing is queued");
    } else if picked.len() > 1 {
        out.note(&format!(
            "every edit made in the {} mounts has reached the host",
            picked.len()
        ));
    } else {
        out.note("every edit made here has reached the host");
    }
    Ok(EXIT_OK)
}

// the command line without what is hidden: the shell generators list hidden commands and flags too
fn visible(c: &clap::Command) -> clap::Command {
    // names have to be static, and one script is written per run
    let name: &'static str = Box::leak(c.get_name().to_owned().into_boxed_str());
    let mut shown =
        clap::Command::new(name).args(c.get_arguments().filter(|a| !a.is_hide_set()).cloned());
    if let Some(about) = c.get_about() {
        shown = shown.about(about.clone());
    }
    for sub in c.get_subcommands().filter(|s| !s.is_hide_set()) {
        shown = shown.subcommand(visible(sub));
    }
    shown
}

fn completion_script(shell: clap_complete::Shell) -> Vec<u8> {
    let mut cmd = visible(&Cli::command()).version(env!("CARGO_PKG_VERSION"));
    let mut script = Vec::new();
    clap_complete::generate(shell, &mut cmd, "proj", &mut script);
    script
}

fn cmd_completions(shell: clap_complete::Shell) -> Result<u8, Coded> {
    use std::io::Write as _;
    // whoever read this may have gone away
    let _ = io::stdout().write_all(&completion_script(shell));
    Ok(EXIT_OK)
}

fn cmd_pending(out: &Out) -> Result<u8, Coded> {
    let dirs = Dirs::discover().map_err(ctx("cannot locate the proj directories"))?;
    let hosts = uplink::running_hosts(&dirs);
    let mut records = String::new();
    for h in &hosts {
        match ctl::request_session(&h.sock, &SessionReq::Pending) {
            Ok(r) if ctl::is_unknown_request(&r) => {
                out.warn(&format!("the host of {} {OLD_HOST}", h.project));
            }
            Ok(r) => records.push_str(&r),
            Err(e) => out.warn(&format!("the host of {} did not answer: {e}", h.project)),
        }
    }
    if out.json() {
        if hosts.is_empty() {
            return Err(coded(
                EXIT_NOT_RUNNING,
                "no host is running on this machine",
            ));
        }
        println!("{}", tui::records_json(&records));
    } else if hosts.is_empty() {
        out.note("no host is running on this machine");
    } else if records.is_empty() {
        out.note("no request is waiting");
    } else if out.styled() {
        out.block(&status_out::pending(out, &records));
    } else {
        out.block(&records);
    }
    Ok(if hosts.is_empty() {
        EXIT_NOT_RUNNING
    } else {
        EXIT_OK
    })
}

fn cmd_answer(out: &Out, id: &str, answer: Answer) -> Result<u8, Coded> {
    let dirs = Dirs::discover().map_err(ctx("cannot locate the proj directories"))?;
    let hosts = uplink::running_hosts(&dirs);
    if hosts.is_empty() {
        return Err(coded(
            EXIT_NOT_RUNNING,
            "no host is running on this machine",
        ));
    }
    let gone = || {
        coded(
            EXIT_NO_MATCH,
            format!(
                "no request '{}' is waiting; `proj pending` lists the open ones",
                view::clean(id, 64)
            ),
        )
    };
    if !ctl::request_id_ok(id) {
        return Err(gone());
    }
    let req = SessionReq::Answer {
        id: id.to_owned(),
        answer,
    };
    let mut old = None;
    for h in &hosts {
        let Ok(reply) = ctl::request_session(&h.sock, &req) else {
            continue;
        };
        if ctl::is_unknown_request(&reply) {
            old = Some(h);
            continue;
        }
        match reply.trim() {
            "ok" => {
                if out.json() {
                    print_json(out, &answered_object(id, answer, &h.project));
                } else {
                    let done = match answer {
                        Answer::Accept { .. } => "accepted",
                        Answer::Reject { .. } => "rejected",
                    };
                    out.note(&format!("{done} {id} on the host of {}", h.project));
                }
                return Ok(EXIT_OK);
            }
            "unknown" => {}
            why => {
                return Err(coded(
                    EXIT_USAGE,
                    why.strip_prefix("error ").unwrap_or(why).to_owned(),
                ));
            }
        }
    }
    Err(match old {
        Some(h) => coded(EXIT_FAIL, format!("the host of {} {OLD_HOST}", h.project)),
        None => gone(),
    })
}

// an install is update::run's, which prints its own progress lines
// the update replaces this binary on disk, so the skill this run embeds is the old release's: only an
// installed copy that was already behind is known here, and the next run of the new binary says the rest
fn cmd_update(out: &Out, check: bool, version: Option<String>) -> Result<u8, Coded> {
    let code = update_flow(out, check, version)?;
    if !check && code == EXIT_OK && config::home().is_ok_and(|h| skills::any_outdated(&h)) {
        out.note(skills::REFRESH_HINT);
    }
    Ok(code)
}

fn update_flow(out: &Out, check: bool, version: Option<String>) -> Result<u8, Coded> {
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
    fn startup_waits_out_an_unreachable_server_and_then_fails_as_before() {
        let down = || ApiError::Transport("no route".into());
        let mut waits = Vec::new();
        let mut calls = 0;
        let ok: Result<u8, ApiError> = outlast(
            STARTUP_WAIT,
            &mut |d| waits.push(d.as_secs()),
            passing,
            || {
                calls += 1;
                if calls < 4 { Err(down()) } else { Ok(7) }
            },
        );
        assert_eq!(ok.unwrap(), 7);
        assert_eq!(waits, [1, 2, 4]);

        let mut waited = Duration::ZERO;
        let never: Result<(), ApiError> =
            outlast(STARTUP_WAIT, &mut |d| waited += d, passing, || Err(down()));
        assert_eq!(api_coded(never.unwrap_err()).code, EXIT_ENV);
        assert!(waited >= STARTUP_WAIT && waited < STARTUP_WAIT + STARTUP_PAUSE_MAX);
    }

    #[test]
    fn startup_does_not_wait_on_an_answer_or_with_a_console_up() {
        let status = |status| ApiError::Status {
            status,
            code: "c".into(),
            message: "m".into(),
        };
        assert!(passing(&status(503)));
        assert!(!passing(&status(409)));
        assert!(!passing(&ApiError::NotSignedIn));
        for (limit, err) in [(STARTUP_WAIT, status(403)), (Duration::ZERO, status(503))] {
            let mut pauses = 0;
            let mut err = Some(err);
            let r: Result<(), ApiError> = outlast(limit, &mut |_| pauses += 1, passing, || {
                Err(err.take().unwrap())
            });
            assert!(r.is_err());
            assert_eq!(pauses, 0);
        }
    }

    #[test]
    fn cli_definition_is_consistent() {
        Cli::command().debug_assert();
    }

    #[test]
    fn a_pinned_relay_host_is_trusted_only_while_its_pin_holds_and_as_editor_only_while_the_policy_says_so()
     {
        let t = crate::cloud::relay_host::tests::TmpDir::new();
        let (state, config) = (t.0.join("state"), t.0.join("config"));
        for d in [&state, &config] {
            crate::config::ensure_private_dir(d).unwrap();
        }
        let (host, other) = (trust::test_keys(1), trust::test_keys(2));
        let slot = cloud::dialer::PinSlot::Host {
            account: cloud::dialer::account_tag("https://proj.test", "u1"),
            machine: "m_42".into(),
        };
        let pin = PinnedHost::new(host.clone(), slot.clone(), &state, &config);
        assert_eq!(pin.ceiling(), None, "nothing pinned yet");
        let pins = Pins::new(&state);
        pins.pin_at(&slot, &host).unwrap();
        assert_eq!(pin.ceiling(), Some(Ceiling::Viewer));
        let policy = crate::exec::policy::PolicyStore::new(&config);
        policy
            .edit(|p| {
                p.init_sandbox(Some((host.id(), None)), false);
                Ok(())
            })
            .unwrap();
        assert_eq!(pin.ceiling(), Some(Ceiling::Editor), "the box's creator");
        policy.remove(&host.id(), None).unwrap();
        assert_eq!(
            pin.ceiling(),
            Some(Ceiling::Viewer),
            "the policy no longer lets it run anything"
        );
        pins.reset_at(&slot).unwrap();
        assert_eq!(
            pin.ceiling(),
            None,
            "`proj trust reset-cloud` cleared the pin"
        );
        pins.pin_at(&slot, &other).unwrap();
        assert_eq!(pin.ceiling(), None, "the slot pins another key");
        let project = PinnedHost::new(
            host.clone(),
            cloud::dialer::PinSlot::Project("prj_1".into()),
            &state,
            &config,
        );
        pins.pin_at(&cloud::dialer::PinSlot::Project("prj_1".into()), &host)
            .unwrap();
        assert_eq!(
            project.ceiling(),
            None,
            "a proj cloud pin is not a relay host"
        );
    }

    #[test]
    fn a_guest_reads_approvals_only_in_a_scope_it_verified_or_named() {
        let t = crate::cloud::relay_host::tests::TmpDir::new();
        let store = Approvals::load(&t.0).unwrap();
        let (h1, h2) = (trust::test_keys(1), trust::test_keys(2));
        let url = Some("https://proj.sh");
        let scope = |transport, url, id: &str, name: &str, host| {
            guest_approvals(&store, transport, url, id, name, host)
                .map(|a| a.scope().map(str::to_owned))
        };
        assert_eq!(scope(Transport::Lan, None, "x", "x", None).unwrap(), None);
        let relay = scope(Transport::Relay, url, "s1", "web", Some(&h1)).unwrap();
        assert!(relay.is_some());
        assert_eq!(
            scope(Transport::Relay, url, "s2", "web", Some(&h1)).unwrap(),
            relay,
            "a new session of the project keeps its approvals"
        );
        for other in [
            scope(Transport::Relay, url, "s1", "web", Some(&h2)).unwrap(),
            scope(Transport::Relay, url, "s1", "secret", Some(&h1)).unwrap(),
            scope(
                Transport::Relay,
                Some("https://evil.example"),
                "s1",
                "web",
                Some(&h1),
            )
            .unwrap(),
        ] {
            assert_ne!(other, relay);
        }
        let cloud = scope(Transport::Cloud, url, "p1", "web", None).unwrap();
        assert_ne!(
            cloud,
            scope(
                Transport::Cloud,
                Some("https://evil.example"),
                "p1",
                "web",
                None
            )
            .unwrap()
        );
        // nothing to scope by is refused, never read as the lan or the project id
        assert!(scope(Transport::Relay, url, "s1", "web", None).is_err());
        assert!(scope(Transport::Relay, None, "s1", "web", Some(&h1)).is_err());
        assert!(scope(Transport::Cloud, None, "p1", "web", None).is_err());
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
        match parse(&["trust", "allow", "laptop"]) {
            Cmd::Trust {
                cmd: TrustCmd::Allow { selector },
            } => assert_eq!(selector, "laptop"),
            other => panic!("{other:?}"),
        }
        assert!(Cli::try_parse_from(["proj", "trust", "allow"]).is_err());
        match parse(&["trust", "pin-host", "u-1", "m_2", "proj-pub3:AAAA"]) {
            Cmd::Trust {
                cmd:
                    TrustCmd::PinHost {
                        account,
                        machine,
                        key,
                    },
            } => assert_eq!(
                (account.as_str(), machine.as_str(), key.as_str()),
                ("u-1", "m_2", "proj-pub3:AAAA")
            ),
            other => panic!("{other:?}"),
        }
        assert!(Cli::try_parse_from(["proj", "trust", "pin-host", "u-1", "m_2"]).is_err());
        assert!(
            Cli::try_parse_from(["proj", "host", ".", "--no-pair", "--listen", "127.0.0.1:0"])
                .is_ok()
        );
        assert!(Cli::try_parse_from(["proj", "status", "--json"]).is_ok());
        assert!(Cli::try_parse_from(["proj", "bench", "--quick"]).is_ok());
    }

    #[test]
    fn pin_host_pins_where_the_dialer_looks_and_never_replaces_a_pin() {
        let t = crate::cloud::relay_host::tests::TmpDir::new();
        let pins = Pins::new(&t.0);
        let (host, other) = (trust::test_keys(1), trust::test_keys(2));
        let slot = host_pin_slot("https://proj.example.com/", "u-1", "m_2").unwrap();
        assert!(pin_host_into(&pins, &slot, &host, "m_2").unwrap());
        assert!(
            !pin_host_into(&pins, &slot, &host, "m_2").unwrap(),
            "pinned already"
        );
        let e = pin_host_into(&pins, &slot, &other, "m_2").unwrap_err();
        assert_eq!(e.code, EXIT_AUTH);
        assert!(e.msg.contains("the pin is kept"), "{}", e.msg);
        assert_eq!(pins.pinned_at(&slot).unwrap(), Some(host.clone()));

        // the box signs in to the same server and account, so its joins find this pin
        let acct = Account {
            url: "https://proj.example.com".into(),
            machine_id: "box".into(),
            token: "pjm_x".into(),
            email: String::new(),
            user_id: "u-1".into(),
        };
        let dialer = CloudDialer::new(acct, "p1".into(), "web".into()).with_pins(Pins::new(&t.0));
        assert_eq!(dialer.slot(Some("m_2")).unwrap(), slot);
        assert!(host_pin_slot("https://proj.example.com", "u 1", "m_2").is_err());
        assert!(
            pin_host_into(
                &pins,
                &host_pin_slot("https://proj.example.com", "u-1", "../m").unwrap(),
                &host,
                "../m"
            )
            .is_err()
        );
    }

    #[test]
    fn trust_allow_lifts_a_deny_and_leaves_the_key_unapproved() {
        let t = crate::cloud::relay_host::tests::TmpDir::new();
        let store = Approvals::load(&t.0).unwrap();
        let k = trust::test_keys(3);
        store
            .approve(crate::cloud::relay_host::tests::approval_of(
                &k,
                Ceiling::Editor,
                approvals::Via::Sas,
            ))
            .unwrap();
        store
            .deny(&k.id(), Name::new("laptop").unwrap(), 1)
            .unwrap();
        assert!(allow_in(&store, "nobody").unwrap().is_empty());
        let lifted = allow_in(&store, &k.id().fpr_hex()[..6]).unwrap();
        assert_eq!(lifted.len(), 1);
        assert!(matches!(
            Approvals::load(&t.0).unwrap().standing(&k.id()),
            approvals::Standing::Unknown
        ));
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
    fn a_failure_object_names_the_cause_and_whether_to_try_again() {
        let object = |c: Coded| serde_json::from_str::<serde_json::Value>(&c.object()).unwrap();
        let limited = object(api_coded(ApiError::Status {
            status: 429,
            code: "rate_limited".into(),
            message: "slow down".into(),
        }));
        assert_eq!(limited["error"]["code"], "rate_limited");
        assert_eq!(limited["error"]["retryable"], true);
        for (e, code, retryable) in [
            (ApiError::NotSignedIn, "not_signed_in", false),
            (ApiError::Transport("down".into()), "network", true),
            (ApiError::NotFound("x".into()), "not_found", false),
        ] {
            let v = object(api_coded(e));
            assert_eq!(v["error"]["code"], code);
            assert_eq!(v["error"]["retryable"], retryable);
        }
        let v = object(coded(EXIT_NOT_RUNNING, "nothing runs"));
        assert_eq!(v["error"]["code"], "no_session");
        assert_eq!(v["error"]["message"], "nothing runs");
        // the tag survives the trip through a worker thread's io::Error
        let back = Coded::from(io::Error::other(
            coded(EXIT_ENV, "x").tagged("network", true),
        ));
        assert_eq!(back.tag, Some(("network".to_owned(), true)));
    }

    #[test]
    fn a_line_clap_refuses_gets_an_object_only_where_json_was_asked() {
        let e = Cli::try_parse_from(["proj", "stop", "--bogus"]).unwrap_err();
        let v: serde_json::Value = serde_json::from_str(&usage_object(&e).unwrap()).unwrap();
        assert_eq!(v["error"]["code"], "usage");
        assert!(v["error"]["message"].as_str().unwrap().contains("--bogus"));
        let help = Cli::try_parse_from(["proj", "--help"]).unwrap_err();
        assert_eq!(usage_object(&help), None);
        let args = |a: &[&str]| a.iter().map(OsString::from).collect::<Vec<_>>();
        assert!(asked_json(args(&["status", "--json"])));
        assert!(!asked_json(args(&["exec", "--", "ls", "--json"])));
    }

    #[test]
    fn stop_and_answers_each_say_what_they_did_in_one_object() {
        for args in [
            &["stop"][..],
            &["accept", "pair-1-ab"],
            &["reject", "exec-1-ab"],
        ] {
            assert!(supports_json(&parse(args)), "{args:?}");
        }
        let mut host = uplink::RunningHost {
            sock: "s.sock".into(),
            project: "web".into(),
            root: "/src/web".into(),
            lan: true,
            online: None,
        };
        assert_eq!(
            stopped_object(&host, Some(42), true, true),
            serde_json::json!({
                "project": "web", "root": "/src/web", "pid": 42, "kept": false, "stopped": true,
            })
        );
        host.online = Some("proj.sh/web".into());
        assert_eq!(stopped_object(&host, None, true, false)["kept"], true);
        assert_eq!(stopped_object(&host, None, false, true)["kept"], false);

        let accept = |role, remember| Answer::Accept { role, remember };
        assert_eq!(
            answered_object("pair-1-ab", accept(Some(Ceiling::Viewer), false), "web"),
            serde_json::json!({
                "id": "pair-1-ab", "project": "web", "answer": "accepted", "role": "viewer",
            })
        );
        assert_eq!(
            answered_object("exec-1-ab", accept(None, true), "web"),
            serde_json::json!({
                "id": "exec-1-ab", "project": "web", "answer": "accepted", "remember": true,
            })
        );
        assert_eq!(
            answered_object("exec-1-ab", Answer::Reject { forever: false }, "web"),
            serde_json::json!({"id": "exec-1-ab", "project": "web", "answer": "rejected"})
        );
    }

    #[test]
    fn the_device_code_object_holds_the_link_and_never_the_device_code() {
        let v = device_code_object(&login::DeviceCode {
            device_code: "secret".into(),
            user_code: "WXYZ".into(),
            verification_uri: "https://proj.sh/device".into(),
            verification_uri_complete: Some("https://proj.sh/device?user_code=WXYZ".into()),
            expires_in: 900,
            interval: 5,
        });
        assert_eq!(
            v,
            serde_json::json!({
                "url": "https://proj.sh/device?user_code=WXYZ",
                "code": "WXYZ",
                "expires_in": 900,
            })
        );
    }

    #[test]
    fn completions_cover_every_shell_and_leave_out_what_is_hidden() {
        use clap_complete::Shell;
        for shell in [
            Shell::Bash,
            Shell::Zsh,
            Shell::Fish,
            Shell::PowerShell,
            Shell::Elvish,
        ] {
            let script = String::from_utf8(completion_script(shell)).unwrap();
            assert!(
                script.contains("sync") && script.contains("detach"),
                "{shell}"
            );
            for hidden in ["detach-launch", "detached", "gocache"] {
                assert!(!script.contains(&format!("--{hidden}")), "{shell} {hidden}");
            }
            assert!(!script.contains("gocache"), "{shell}");
        }
    }

    #[test]
    fn a_session_older_than_the_installed_proj_is_named() {
        let report = |v: &str| format!("session role=host project=my%20web{v} pid=1\n");
        let old = report(" version=0.4.3");
        let note = outdated_note(&old, "0.4.4").unwrap();
        assert!(
            note.contains("my web") && note.contains("proj 0.4.3"),
            "{note}"
        );
        assert!(note.contains("restart"), "{note}");
        assert!(tui::report_json(&mark_outdated(&old, "0.4.4")).contains("\"outdated\":true"));
        // a record with no version is from before sessions said it
        assert!(outdated_note(&report(""), "0.4.4").is_some());
        for current in [" version=0.4.4", " version=0.5.0"] {
            let r = report(current);
            assert_eq!(outdated_note(&r, "0.4.4"), None);
            assert_eq!(mark_outdated(&r, "0.4.4"), r);
        }
    }

    // a session on a control socket whose one open file is acknowledged when let through
    struct OneWrite(
        std::sync::Mutex<Option<std::sync::mpsc::Receiver<()>>>,
        std::sync::atomic::AtomicBool,
    );

    impl settle::Outbox for OneWrite {
        fn open(&self) -> Vec<u64> {
            if self.1.load(std::sync::atomic::Ordering::Acquire) {
                Vec::new()
            } else {
                vec![1]
            }
        }
        fn deliver(&self, _: u64) -> settle::Sent {
            let held = self.0.lock().unwrap().take();
            match held.map(|rx| rx.recv()) {
                Some(Ok(())) => {
                    self.1.store(true, std::sync::atomic::Ordering::Release);
                    settle::Sent::Done
                }
                _ => settle::Sent::Waiting,
            }
        }
        fn queued(&self) -> u64 {
            0
        }
        fn lost(&self) -> u64 {
            0
        }
    }

    #[test]
    fn sync_waits_for_the_session_and_says_when_it_has_to_be_restarted() {
        let mut r = [0u8; 4];
        getrandom::fill(&mut r).unwrap();
        let d = std::env::temp_dir().join(format!("proj-sy-{}", trust::hex(&r)));
        crate::sys::private::create_dir(&d).unwrap();
        let session = |name: &str| project_ctx::Session {
            socket: d.join(name),
            role: "guest".into(),
            project: Some("web".into()),
            root: d.clone(),
            room: None,
        };

        let (bus, _wake) = UiBus::new(Role::Guest);
        let (let_through, held) = std::sync::mpsc::channel();
        bus.set_outbox(Arc::new(OneWrite(
            std::sync::Mutex::new(Some(held)),
            std::sync::atomic::AtomicBool::new(false),
        )));
        let new = session("n.sock");
        let srv = ctl::serve(
            &new.socket,
            ctl_handler(bus, guest_free(), None, None, None),
        )
        .unwrap();
        let waiting = sync_with(&[&new], Duration::ZERO).unwrap_err();
        assert_eq!(waiting.code, EXIT_FAIL);
        assert!(waiting.msg.ends_with(": 1"), "{}", waiting.msg);
        let release = thread::spawn(move || {
            thread::sleep(Duration::from_millis(300));
            let_through.send(()).unwrap();
        });
        sync_with(&[&new], Duration::from_secs(20)).unwrap();
        release.join().unwrap();

        let old = session("o.sock");
        let older = ctl::serve(&old.socket, ctl::Handler::text(|_| "ok\n".into())).unwrap();
        let e = sync_with(&[&old], Duration::ZERO).unwrap_err();
        assert!(e.msg.contains("restart it"), "{}", e.msg);
        drop((srv, older));
        let gone = sync_with(&[&old], Duration::ZERO).unwrap_err();
        assert_eq!(gone.code, EXIT_NOT_RUNNING);
        let _ = std::fs::remove_dir_all(&d);
    }

    fn named_session(role: &str, project: &str, root: &str) -> project_ctx::Session {
        project_ctx::Session {
            socket: PathBuf::from(root).join("s.sock"),
            role: role.into(),
            project: Some(project.into()),
            root: root.into(),
            room: None,
        }
    }

    #[test]
    fn sync_by_name_means_every_mount_of_it_and_never_the_host_beside_them() {
        let tmp = crate::cloud::relay_host::tests::TmpDir::new();
        let dir = crate::sys::paths::canonicalize(&tmp.0).unwrap();
        let there = dir.to_str().unwrap();
        let all = [
            named_session("host", "web", "/srv/web"),
            named_session("guest", "web", "/mnt/one"),
            named_session("guest", "web", there),
            named_session("guest", "api", "/mnt/api"),
        ];
        let roots = |wanted: Option<&str>, cwd: Option<&Path>| {
            sync_sessions(&all, wanted, cwd)
                .map(|v| v.iter().map(|s| s.root.clone()).collect::<Vec<_>>())
        };
        assert_eq!(
            roots(Some("web"), None).unwrap(),
            [PathBuf::from("/mnt/one"), dir.clone()]
        );
        let only = std::slice::from_ref(&dir);
        assert_eq!(roots(Some(there), None).unwrap(), only);
        assert_eq!(roots(None, Some(&dir.join("src"))).unwrap(), only);
        assert_eq!(roots(None, None).unwrap_err().code, EXIT_USAGE);
        assert_eq!(roots(Some("no"), None).unwrap_err().code, EXIT_NOT_RUNNING);

        let hosts = [
            named_session("host", "web", "/a/web"),
            named_session("host", "web", "/b/web"),
        ];
        let e = sync_sessions(&hosts, Some("web"), None).unwrap_err();
        assert!(e.msg.contains("several running sessions"), "{}", e.msg);
        assert_eq!(
            sync_sessions(&hosts[..1], Some("web"), None).unwrap().len(),
            1
        );
    }

    #[test]
    fn sync_of_several_mounts_reports_what_waits_in_all_of_them() {
        let d = crate::cloud::relay_host::tests::TmpDir::new();
        let serve = |n: &str, reply: &'static str| {
            let sock = d.0.join(n);
            let h = ctl::Handler::text(|_| "ok\n".into()).with_session(move |_| reply.to_owned());
            let srv = ctl::serve(&sock, h).unwrap();
            let s = project_ctx::Session {
                socket: sock,
                ..named_session("guest", "web", d.0.to_str().unwrap())
            };
            (s, srv)
        };
        let left = |waiting, refused, done| {
            settle::Left {
                waiting,
                refused,
                done,
                ..Default::default()
            }
            .record()
        };
        let texts: Vec<&'static str> = [left(2, 0, true), left(3, 0, true), left(0, 4, true)]
            .into_iter()
            .chain([left(0, 0, true)])
            .map(|t| &*Box::leak(t.into_boxed_str()))
            .collect();
        let (a, _sa) = serve("a.sock", texts[0]);
        let (b, _sb) = serve("b.sock", texts[1]);
        let (c, _sc) = serve("c.sock", texts[2]);
        let (e, _se) = serve("e.sock", texts[3]);
        let waits = sync_with(&[&a, &b, &e], Duration::ZERO).unwrap_err();
        assert!(waits.msg.ends_with(": 5"), "{}", waits.msg);
        let refused = sync_with(&[&a, &c, &e], Duration::ZERO).unwrap_err();
        assert!(refused.msg.contains("host: 4;"), "{}", refused.msg);
        sync_with(&[&e, &e], Duration::ZERO).unwrap();
    }

    #[test]
    fn commands_for_hosts_do_not_see_a_mount_of_the_same_name() {
        // short enough for the control sockets, or the sessions of other tests would be in sight
        let mut r = [0u8; 4];
        getrandom::fill(&mut r).unwrap();
        let base = std::env::temp_dir().join(format!("pc{}", trust::hex(&r)));
        crate::sys::private::create_new_dir(&base).unwrap();
        let d = crate::cloud::relay_host::tests::TmpDir(base);
        let dirs = Dirs::under(&d.0);
        dirs.ensure().unwrap();
        assert!(dirs.ctl_socket("guest", "one").unwrap().starts_with(&d.0));
        let root = d.0.join("web");
        std::fs::create_dir(&root).unwrap();
        let serve = |role: Role, id: &str| {
            let (bus, _wake) = UiBus::new(role);
            bus.update(|s| {
                s.project = Name::new("web").ok();
                match role {
                    Role::Host => s.root = Some(root.clone()),
                    _ => s.mount = Some(d.0.join(id)),
                }
            });
            let word = if role == Role::Host { "host" } else { "guest" };
            ctl::serve(
                &dirs.ctl_socket(word, id).unwrap(),
                ctl_handler(bus, guest_free(), None, None, None),
            )
            .unwrap()
        };
        let _held = (
            serve(Role::Host, "h"),
            serve(Role::Guest, "one"),
            serve(Role::Guest, "two"),
        );
        let hosts = uplink::running_hosts(&dirs);
        assert_eq!(hosts.len(), 1);
        for sel in [Some("web"), None] {
            assert_eq!(uplink::pick_host(&hosts, sel, None).unwrap().root, root);
        }
        assert_eq!(project_ctx::sessions(&dirs.ctl_sockets()).len(), 3);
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
        match parse(&[
            "sandbox",
            "up",
            "--template",
            "android@v2",
            "--vcpus",
            "8",
            "--mem-mib",
            "16384",
        ]) {
            Cmd::Sandbox {
                cmd:
                    SandboxCmd::Up {
                        template,
                        snapshot,
                        vcpus,
                        mem_mib,
                        ..
                    },
            } => assert_eq!(
                (template.as_deref(), snapshot, vcpus, mem_mib),
                (Some("android@v2"), None, Some(8), Some(16384))
            ),
            other => panic!("{other:?}"),
        }
        match parse(&["sandbox", "up", "web", "--snapshot", "my-snap"]) {
            Cmd::Sandbox {
                cmd:
                    SandboxCmd::Up {
                        project,
                        template,
                        snapshot,
                        ..
                    },
            } => assert_eq!(
                (project.as_deref(), template, snapshot.as_deref()),
                (Some("web"), None, Some("my-snap"))
            ),
            other => panic!("{other:?}"),
        }
        assert!(matches!(
            parse(&["sandbox", "up"]),
            Cmd::Sandbox {
                cmd: SandboxCmd::Up {
                    template: None,
                    snapshot: None,
                    ..
                }
            }
        ));
        let both = Cli::try_parse_from([
            "proj",
            "sandbox",
            "up",
            "--template",
            "android",
            "--snapshot",
            "my-snap",
        ]);
        assert_eq!(
            both.unwrap_err().kind(),
            clap::error::ErrorKind::ArgumentConflict
        );
        assert!(Cli::try_parse_from(["proj", "sandbox", "up", "--template"]).is_err());
        assert!(Cli::try_parse_from(["proj", "sandbox", "up", "--snapshot"]).is_err());
        assert!(
            Cli::try_parse_from(["proj", "sandbox", "up", "--snapshot", "s", "--vcpus", "2"])
                .is_err(),
            "a size still needs its memory"
        );
        assert!(matches!(
            parse(&["sandbox", "ls"]),
            Cmd::Sandbox {
                cmd: SandboxCmd::Ls
            }
        ));
        assert!(matches!(
            parse(&["sandbox", "options"]),
            Cmd::Sandbox {
                cmd: SandboxCmd::Options
            }
        ));
        assert!(Cli::try_parse_from(["proj", "sandbox", "options", "extra"]).is_err());
        assert!(Cli::try_parse_from(["proj", "sandbox", "options", "--template", "x"]).is_err());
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
        assert!(supports_json(&parse(&["sandbox", "options"])));
        for args in [
            &["sandbox", "up"][..],
            &["sandbox", "down", "b"],
            &["sandbox", "rm", "b"],
            &["sandbox", "key", "set"],
            &["sandbox", "key", "rm"],
        ] {
            assert!(supports_json(&parse(args)), "{args:?}");
        }
        assert!(!supports_json(&parse(&["sandbox", "key", "status"])));
        assert!(Cli::try_parse_from(["proj", "sandbox", "exec", "b", "--", "ls"]).is_err());
    }

    #[test]
    fn sandbox_up_help_points_at_the_options_command() {
        let c = Cli::command();
        let up = c
            .find_subcommand("sandbox")
            .and_then(|s| s.find_subcommand("up"))
            .expect("sandbox up");
        let help = |id: &str| {
            up.get_arguments()
                .find(|a| a.get_id() == id)
                .and_then(|a| a.get_help())
                .map(ToString::to_string)
                .unwrap_or_else(|| panic!("no help for --{id}"))
        };
        for id in ["vcpus", "template", "snapshot"] {
            assert!(help(id).contains("proj sandbox options"), "{id}");
        }
        assert!(help("template").contains("latest version"));
        assert!(help("snapshot").contains("id or name"));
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
    fn parses_the_host_upgrade_and_offline_forms() {
        match parse(&["host", "--upgrade"]) {
            Cmd::Host {
                upgrade, offline, ..
            } => assert_eq!((upgrade.as_deref(), offline), (Some(""), None)),
            other => panic!("{other:?}"),
        }
        match parse(&["host", "--offline", "web"]) {
            Cmd::Host {
                upgrade, offline, ..
            } => assert_eq!((upgrade, offline.as_deref()), (None, Some("web"))),
            other => panic!("{other:?}"),
        }
        match parse(&["host", "/src/web", "--upgrade"]) {
            Cmd::Host { upgrade, path, .. } => assert_eq!(
                host_selector(upgrade.unwrap(), path).as_deref(),
                Some("/src/web")
            ),
            other => panic!("{other:?}"),
        }
        assert_eq!(
            host_selector("web".into(), Some("/x".into())).as_deref(),
            Some("web")
        );
        assert_eq!(host_selector(String::new(), None), None);
        for bad in [
            &["host", "--upgrade", "--offline"][..],
            &["host", "--upgrade", "--no-pair"],
            &["host", "--offline", "--listen", "127.0.0.1:1"],
            &["host", "--upgrade", "--cloud"],
        ] {
            let mut argv = vec!["proj"];
            argv.extend_from_slice(bad);
            assert!(Cli::try_parse_from(argv).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn the_control_socket_of_a_signed_out_lan_host_answers_go_online_with_the_login_hint() {
        let dir = crate::cloud::relay_host::tests::TmpDir::new();
        let (bus, _wake) = UiBus::new(Role::Host);
        let (host, _ctl) = bounded(4);
        let up = Arc::new(Uplink::new(UplinkCfg {
            dirs: Dirs::under(&dir.0),
            root: dir.0.join("web"),
            project: Name::new("web").unwrap(),
            identity: Arc::new(Identity::load_or_create(&dir.0).unwrap()),
            approvals: Arc::new(Approvals::load(&dir.0).unwrap()),
            vouch: crate::settings::Vouch::Ask,
            bus: bus.clone(),
            host,
        }));
        let (tx, _rx) = bounded(4);
        let sock = dir.0.join("h.sock");
        let srv = ctl::serve(
            &sock,
            ctl_handler(bus.clone(), host_forget(tx), None, Some(up), None),
        )
        .unwrap();
        let on = ctl::request(&sock, &CtlReq::GoOnline).unwrap();
        assert_eq!(on, "error not signed in; run `proj login`\n");
        let off = ctl::request(&sock, &CtlReq::GoOffline).unwrap();
        assert_eq!(off, "error this host is not online\n");
        drop(srv);

        let plain = ctl::serve(&sock, ctl_handler(bus, guest_free(), None, None, None)).unwrap();
        let none = ctl::request(&sock, &CtlReq::GoOnline).unwrap();
        assert!(
            none.starts_with("error this session cannot go online"),
            "{none}"
        );
        drop(plain);
    }

    fn guest_free() -> ForgetFn {
        Box::new(|_| Ok(0))
    }

    // a host's control socket whose commands land on the returned channel
    fn host_socket(
        bus: &Arc<UiBus>,
    ) -> (
        crate::cloud::relay_host::tests::TmpDir,
        PathBuf,
        ctl::CtlServer,
        Receiver<UiCmd>,
    ) {
        let dir = crate::cloud::relay_host::tests::TmpDir::new();
        let sock = dir.0.join("h.sock");
        let (tx, rx) = bounded(4);
        let srv = ctl::serve(
            &sock,
            ctl_handler(bus.clone(), guest_free(), None, None, Some(tx)),
        )
        .unwrap();
        (dir, sock, srv, rx)
    }

    #[test]
    fn stop_quits_the_session_and_only_keep_holds_on_to_the_relay_project() {
        for keep in [false, true] {
            let (bus, _wake) = UiBus::new(Role::Host);
            let (_dir, sock, _srv, cmds) = host_socket(&bus);
            let r = ctl::request_session(&sock, &SessionReq::Stop { keep }).unwrap();
            assert_eq!(r, "stopping\n");
            assert!(matches!(cmds.try_recv(), Ok(UiCmd::Quit)));
            assert_eq!(bus.read().keep_relay, keep);
        }
        let kept = stopped_text("web", Some("proj.sh/web"), true, true);
        assert!(
            kept.contains("asked to keep") && !kept.contains("delete"),
            "{kept}"
        );
        // a host that is offline, deposed or still shutting down may delete nothing, so none is claimed
        for gone in [true, false] {
            let ended = stopped_text("web", Some("proj.sh/web"), false, gone);
            assert!(
                ended.contains("if it can reach the server") && !ended.contains("are deleted"),
                "{ended}"
            );
        }
        assert_eq!(
            stopped_text("web", None, false, true),
            "stopped the host of web"
        );
    }

    #[test]
    fn a_stop_that_could_not_be_sent_leaves_keeping_as_it_was() {
        let (bus, _wake) = UiBus::new(Role::Host);
        let (tx, rx) = bounded(1);
        drop(rx);
        let r = session_reply(&bus, &tx, SessionReq::Stop { keep: true });
        assert!(r.starts_with("error "), "{r}");
        assert!(!bus.read().keep_relay);

        let (tx, _rx) = bounded(2);
        session_reply(&bus, &tx, SessionReq::Stop { keep: true });
        assert!(bus.read().keep_relay);
        session_reply(&bus, &tx, SessionReq::Stop { keep: false });
        assert!(!bus.read().keep_relay, "a later plain stop deletes");
    }

    #[test]
    fn a_second_detach_waits_for_a_starting_host_and_names_a_plain_one() {
        let (bus, _wake) = UiBus::new(Role::Host);
        bus.update(|s| s.starting = true);
        let (_dir, sock, _srv, _cmds) = host_socket(&bus);
        assert_eq!(
            ctl::request_session(&sock, &SessionReq::Up).unwrap(),
            "starting\n"
        );
        let (b, began) = (bus.clone(), std::time::Instant::now());
        let up = thread::spawn(move || {
            thread::sleep(Duration::from_millis(400));
            b.update(|s| s.starting = false);
        });
        wait_until_up(&sock).unwrap();
        assert!(began.elapsed() >= Duration::from_millis(400));
        up.join().unwrap();
        assert_eq!(
            wait_until_up(&sock.with_file_name("gone.sock"))
                .unwrap_err()
                .code,
            EXIT_FAIL
        );

        let plain = "session role=host pid=1 detached=false\n";
        assert_eq!(hosted_notes(&sock, plain, false), [ENDS_WITH_ITS_COMMAND]);
        let kept = "session role=host pid=1 detached=true\n";
        assert!(hosted_notes(&sock, kept, false).is_empty());
    }

    #[test]
    fn a_request_is_listed_and_answered_from_outside_and_a_stale_id_answers_nothing() {
        let (bus, _wake) = UiBus::new(Role::Host);
        let prompt = |expires_ms| crate::tui::PairPrompt {
            peer: 1,
            name: Name::new("vm").unwrap(),
            sas: Some(*b"ABCDEFGH"),
            expires_ms,
            relay: None,
        };
        bus.update(|s| s.pairing = Some(prompt(10)));
        let (_dir, sock, _srv, cmds) = host_socket(&bus);
        let listed = ctl::request_session(&sock, &SessionReq::Pending).unwrap();
        let id = field(listed.trim_end(), "id").unwrap().to_owned();
        let accept = SessionReq::Answer {
            id,
            answer: Answer::Accept {
                role: None,
                remember: false,
            },
        };
        assert_eq!(ctl::request_session(&sock, &accept).unwrap(), "ok\n");
        assert!(matches!(cmds.try_recv(), Ok(UiCmd::Accept(1, None))));
        bus.update(|s| s.pairing = Some(prompt(20)));
        assert_eq!(ctl::request_session(&sock, &accept).unwrap(), "unknown\n");
        assert!(cmds.try_recv().is_err(), "the newer request was answered");
    }

    #[test]
    fn a_launched_host_gets_the_same_flags_and_the_resolved_root() {
        let a = HostArgs {
            path: None,
            no_pair: false,
            listen: None,
            no_mdns: false,
            all_interfaces: false,
        };
        for (cloud, want) in [
            (Some(""), Some("")),
            (Some("-web"), Some("-web")),
            (None, None),
        ] {
            let args = launch_args(&a, cloud, Path::new("/r"), Path::new("/s/x.report"));
            let cli =
                Cli::try_parse_from(std::iter::once(OsString::from("proj")).chain(args)).unwrap();
            match cli.cmd {
                Some(Cmd::Host {
                    cloud,
                    path,
                    detach,
                    detach_launch,
                    ..
                }) => {
                    assert_eq!(cloud.as_deref(), want);
                    assert_eq!(path, Some(PathBuf::from("/r")));
                    assert!(!detach);
                    assert_eq!(detach_launch, Some(PathBuf::from("/s/x.report")));
                }
                other => panic!("{other:?}"),
            }
        }
        let lan = HostArgs {
            no_pair: true,
            listen: Some("127.0.0.1:1".parse().unwrap()),
            no_mdns: true,
            all_interfaces: true,
            ..a
        };
        let args = launch_args(&lan, None, Path::new("/r"), Path::new("/s/x.report"));
        match Cli::try_parse_from(std::iter::once(OsString::from("proj")).chain(args))
            .unwrap()
            .cmd
        {
            Some(Cmd::Host {
                no_pair,
                listen,
                no_mdns,
                all_interfaces,
                ..
            }) => {
                assert!(no_pair && no_mdns && all_interfaces);
                assert_eq!(listen, lan.listen);
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn parses_the_detach_and_request_commands() {
        assert!(supports_json(&parse(&["host", "--detach"])));
        assert!(supports_json(&parse(&["host", "--cloud", "--detach"])));
        assert!(supports_json(&parse(&["pending"])));
        assert!(!supports_json(&parse(&["host"])));
        assert!(Cli::try_parse_from(["proj", "host", "--detach", "--upgrade"]).is_err());
        assert!(matches!(
            parse(&["stop", "web", "--keep"]),
            Cmd::Stop { project: Some(p), keep: true } if p == "web"
        ));
        assert!(matches!(
            parse(&["logs", "-f"]),
            Cmd::Logs {
                project: None,
                follow: true
            }
        ));
        assert!(matches!(
            parse(&["accept", "pair-1-ab", "viewer"]),
            Cmd::Accept {
                role: Some(ShareRole::Viewer),
                remember: false,
                ..
            }
        ));
        assert!(matches!(
            parse(&["reject", "exec-1-ab", "--forever"]),
            Cmd::Reject { forever: true, .. }
        ));
        assert!(Cli::try_parse_from(["proj", "accept", "x", "editor", "--remember"]).is_err());
    }

    #[test]
    fn human_status_names_the_version_and_log_of_a_detached_session() {
        let r = "session role=host pid=1 version=1.2.3 detached=true log=/s/a%20b/host.log project=p root=/r\n";
        let h = human_status(r);
        assert!(
            h.contains("pid 1  proj 1.2.3\n  detached, log /s/a b/host.log\n"),
            "{h}"
        );
    }

    #[test]
    fn human_status_names_a_host_that_also_serves_through_the_cloud() {
        let both = "session role=host pid=1 project=p root=/r listen=0.0.0.0:1 host=proj.sh/p online=true\n";
        let h = human_status(both);
        assert!(
            h.contains("listening on 0.0.0.0:1, online as proj.sh/p"),
            "{h}"
        );
        let cloud = "session role=host pid=1 project=p root=/r host=proj.sh/p online=true\n";
        assert!(human_status(cloud).contains("online as proj.sh/p"));
        let lan = "session role=host pid=1 project=p root=/r listen=0.0.0.0:1 online=false\n";
        assert!(
            human_status(lan).contains("listening on 0.0.0.0:1")
                && !human_status(lan).contains("online as")
        );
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
                    allow_other,
                    cache_size,
                    all_interfaces,
                    ..JoinArgs::default()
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
    fn join_into_names_a_base_and_excludes_a_mountpoint() {
        match parse(&["join", "--into", r"C:\base"]) {
            Cmd::Join {
                into, mountpoint, ..
            } => {
                assert_eq!(into, Some(PathBuf::from(r"C:\base")));
                assert_eq!(mountpoint, None);
            }
            other => panic!("{other:?}"),
        }
        assert!(matches!(
            parse(&["join", "--into", "X:", "--cloud", "orbit"]),
            Cmd::Join {
                into: Some(_),
                cloud: Some(_),
                ..
            }
        ));
        assert!(Cli::try_parse_from(["proj", "join", "here", "--into", "there"]).is_err());
        assert!(Cli::try_parse_from(["proj", "join", "--into"]).is_err());
    }

    #[test]
    fn join_help_explains_the_base_and_the_attach() {
        let c = Cli::command();
        let join = c.find_subcommand("join").expect("join subcommand");
        let into = join
            .get_arguments()
            .find(|a| a.get_id() == "into")
            .expect("--into");
        let long = into.get_long_help().expect("long help").to_string();
        assert!(long.contains("mount point"), "{long}");
        assert!(long.contains("already mounted"), "{long}");
        assert!(long.contains("unmounts the base"), "{long}");
        let mp = join
            .get_arguments()
            .find(|a| a.get_id() == "mountpoint")
            .and_then(|a| a.get_help())
            .map(ToString::to_string)
            .expect("mountpoint help");
        assert!(mp.contains("--into"), "{mp}");
    }

    #[test]
    fn a_plain_join_picks_its_place_by_platform_and_into_is_refused_off_windows() {
        let place = place_of(&JoinArgs::default()).unwrap();
        assert_eq!(
            place,
            if cfg!(windows) {
                Place::Padded(None)
            } else {
                Place::Own(None)
            }
        );
        assert!(needs_path(&place));
        let own = place_of(&JoinArgs {
            mountpoint: Some(PathBuf::from("proj1")),
            ..JoinArgs::default()
        })
        .unwrap();
        assert_eq!(own, Place::Own(Some(PathBuf::from("proj1"))));
        assert!(!needs_path(&own));
        let into = place_of(&JoinArgs {
            into: Some(PathBuf::from("base")),
            ..JoinArgs::default()
        });
        match (cfg!(windows), into) {
            (true, Ok(p)) => assert_eq!(p, Place::Padded(Some(PathBuf::from("base")))),
            (false, Err(e)) => {
                assert_eq!(e.code, EXIT_USAGE);
                assert!(
                    e.msg.contains(env::consts::OS) && e.msg.contains("MOUNTPOINT"),
                    "{}",
                    e.msg
                );
            }
            (_, other) => panic!("unexpected outcome, ok: {}", other.is_ok()),
        }
        assert!(connect_needs_path().contains("MOUNTPOINT"));
        assert_eq!(
            connect_needs_path().contains("--into"),
            cfg!(windows),
            "only a platform with bases offers --into"
        );
    }

    #[test]
    fn a_base_path_is_absolute_with_a_canonical_parent_and_a_drive_stays_a_drive() {
        assert_eq!(resolve_base(Path::new("x:")).unwrap(), PathBuf::from("X:"));
        let tmp = crate::sys::paths::canonicalize(env::temp_dir()).unwrap();
        let base = tmp.join("proj-resolve-base");
        assert_eq!(resolve_base(&base).unwrap(), base);
        let dotted = tmp.join("a").join("..").join("proj-resolve-base");
        #[cfg(unix)]
        assert_eq!(
            resolve_base(&dotted).unwrap(),
            dotted,
            "a missing parent is kept as spelled"
        );
        // win32 drops `a\..` by its text before looking, so the parent is the temp directory itself
        #[cfg(windows)]
        assert_eq!(resolve_base(&dotted).unwrap(), base);
        let rel = resolve_base(Path::new("proj-resolve-rel")).unwrap();
        assert!(rel.is_absolute());
        assert_eq!(rel.file_name().unwrap(), "proj-resolve-rel");
        assert!(resolve_base(Path::new("/")).is_err());
    }

    #[test]
    fn what_a_terminal_hands_the_owner_runs_as_a_join_into_the_owners_base() {
        let a = JoinArgs {
            connect: Some("10.0.0.2:7777".into()),
            host: Some("mini".into()),
            repair: true,
            allow_other: true,
            cache_size: Some(5),
            all_interfaces: true,
            ram: Some("4G".into()),
            ..JoinArgs::default()
        };
        let name = Name::new("laptop").unwrap();
        let spec = join_spec(&a, &name, 7, Ram::Size(1 << 30));
        assert_eq!(spec.cache_size, Some(7), "the resolved cap, not the flag");
        assert_eq!(
            spec.ram,
            Some(Ram::Size(1 << 30)),
            "the resolved ram, not the flag"
        );
        assert_eq!(spec.name.as_deref(), Some("laptop"));
        assert!(spec.cloud.is_none() && spec.host_key.is_none() && spec.project.is_none());
        let wire = serde_json::to_string(&spec).unwrap();
        let back = args_of(serde_json::from_str(&wire).unwrap(), Path::new(r"C:\base")).unwrap();
        assert_eq!(back.into, Some(PathBuf::from(r"C:\base")));
        assert!(back.mountpoint.is_none());
        assert_eq!(back.connect.as_deref(), Some("10.0.0.2:7777"));
        assert_eq!(back.host.as_deref(), Some("mini"));
        assert!(back.repair && back.allow_other && back.all_interfaces);
        assert_eq!(
            (back.cache_size, back.ram_picked),
            (Some(7), Some(Ram::Size(1 << 30)))
        );
        assert_eq!(back.ram, None);
        assert_eq!(back.name.as_deref(), Some("laptop"));
    }

    #[test]
    fn a_picked_host_travels_with_its_key_and_project() {
        let key = crate::crypto::trust::test_keys(5);
        let spec = JoinSpec {
            connect: Some("10.0.0.2:7777".into()),
            host_key: Some(key.export()),
            project: Some("site".into()),
            ..JoinSpec::default()
        };
        let a = args_of(spec, Path::new("base")).unwrap();
        assert_eq!(a.host_key, Some(key));
        assert_eq!(a.project.as_ref().map(Name::as_str), Some("site"));
        let bad = JoinSpec {
            host_key: Some("not a key".into()),
            ..JoinSpec::default()
        };
        assert_eq!(
            args_of(bad, Path::new("base")).err().map(|e| e.code),
            Some(EXIT_USAGE)
        );
        let bad = JoinSpec {
            project: Some("a/b".into()),
            ..JoinSpec::default()
        };
        assert_eq!(
            args_of(bad, Path::new("base")).err().map(|e| e.code),
            Some(EXIT_USAGE)
        );
    }

    #[test]
    fn the_default_folder_of_a_hostile_project_name_is_one_plain_component() {
        let dir = |n: &str| mount_dir_name(&Name::new(n).unwrap());
        for hostile in [
            r"..\..\x",
            "C:foo",
            r"\\evil\share",
            "CON",
            "nul.txt",
            "COM1",
            "trail. ",
            "a|b?c*d",
            "x\u{7}y",
            &"n".repeat(255),
        ] {
            let d = dir(hostile).unwrap_or_else(|e| panic!("{hostile:?}: {e}"));
            assert!(!d.is_empty() && d.len() <= 240 + 1, "{hostile:?} -> {d:?}");
            assert!(
                !d.contains(['\\', '/', ':', '*', '?', '"', '<', '>', '|']),
                "{d:?}"
            );
            assert!(!d.chars().any(char::is_control), "{d:?}");
            assert!(!d.ends_with(['.', ' ']), "{d:?}");
            assert!(!d.starts_with('-'), "{d:?}");
            let p = Path::new(&d);
            assert_eq!(p.components().count(), 1, "{d:?}");
            assert!(
                matches!(p.components().next(), Some(std::path::Component::Normal(_))),
                "{d:?}"
            );
            assert_eq!(
                resolve_base(p).unwrap().parent().unwrap(),
                crate::sys::paths::canonicalize(env::current_dir().unwrap()).unwrap()
            );
        }
        assert_eq!(dir(r"..\..\x").unwrap(), ".._.._x");
        assert_eq!(dir("C:foo").unwrap(), "C_foo");
        assert_eq!(dir(r"\\evil\share").unwrap(), "__evil_share");
        assert_eq!(dir("CON").unwrap(), "_CON");
    }

    #[test]
    fn a_project_name_with_nothing_to_make_a_folder_of_is_refused() {
        for none in ["...", "***", "<>|", " ", "\u{202e}", "\u{7}\u{7}"] {
            let e = Name::new(none).map(|n| mount_dir_name(&n));
            assert!(
                matches!(e, Ok(Err(ref m)) if m.contains("cannot name a folder")),
                "{none:?}: {e:?}"
            );
        }
    }

    #[test]
    fn ordinary_project_names_keep_their_folder() {
        for (name, dir) in [
            ("site", "site"),
            ("my project", "my project"),
            ("日本", "日本"),
            ("a.b", "a.b"),
            ("-site", "_-site"),
        ] {
            assert_eq!(mount_dir_name(&Name::new(name).unwrap()).unwrap(), dir);
        }
    }

    #[test]
    fn two_hosts_serving_one_project_name_get_different_sessions_in_a_base() {
        let pick = |addr: &str| Picked {
            addr: addr.parse().unwrap(),
            key: None,
            project: Name::new("site").ok(),
        };
        let (a, b) = (pick("10.0.0.2:47474"), pick("10.0.0.3:47474"));
        assert_ne!(Hosting::lan(&a, false).tag, Hosting::lan(&b, false).tag);
        assert_eq!(Hosting::lan(&a, false).tag, Hosting::lan(&a, true).tag);
        let base = Path::new(r"C:\base");
        let id = |p: &Picked| padded::session_id(base, &Hosting::lan(p, false).tag);
        assert_ne!(id(&a), id(&b));
        assert_eq!(id(&a), id(&a));
    }

    #[test]
    fn a_terminal_whose_owner_went_away_exits_as_not_running() {
        let gone = io::Error::new(io::ErrorKind::ConnectionAborted, "the owner exited");
        let c = Coded::from(attach_err(gone));
        assert_eq!(c.code, EXIT_NOT_RUNNING);
        assert_eq!(c.msg, "the owner exited");
        let other = Coded::from(attach_err(io::Error::other("no host answers")));
        assert_eq!(other.code, EXIT_FAIL);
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
            &["share", "web"],
            &["cloud", "push", "web"],
            &["sync"],
        ] {
            assert!(supports_json(&parse(args)), "{args:?}");
        }
        for args in [
            &["logout"][..],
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
    fn login_signs_in_again_when_the_server_wants_an_upgrade() {
        let body = r#"{"error":{"code":"upgrade_required","message":"this machine was registered by an older proj; run `proj update` then `proj login`"}}"#;
        let upgrade = crate::cloud::api::map_status("https://proj.sh", 426, body);
        assert!(matches!(&upgrade, ApiError::Status { status: 426, .. }));
        assert!(stale_sign_in(&upgrade));
        assert!(stale_sign_in(&ApiError::NotSignedIn));
        assert!(!stale_sign_in(&ApiError::Transport("down".into())));
        assert!(!stale_sign_in(&crate::cloud::api::map_status(
            "https://proj.sh",
            500,
            ""
        )));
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

    fn fails(args: &[&str]) -> ErrorKind {
        let mut v = vec!["proj"];
        v.extend_from_slice(args);
        match Cli::try_parse_from(v) {
            Ok(c) => panic!("{args:?} parsed: {:?}", c.cmd),
            Err(e) => e.kind(),
        }
    }

    fn exec_run(args: &[&str]) -> ExecRun {
        match parse(args) {
            Cmd::Exec { cmd: None, run } => run,
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn exec_takes_its_command_only_after_a_double_dash() {
        let r = exec_run(&["exec", "--on", "box", "--", "cargo", "build", "--release"]);
        assert_eq!(r.on.as_deref(), Some("box"));
        assert_eq!(r.argv, ["cargo", "build", "--release"]);
        let r = exec_run(&["exec", "--on", "box", "--", "ls", "--", "-la"]);
        assert_eq!(
            r.argv,
            ["ls", "--", "-la"],
            "everything after the first -- is the command"
        );
        assert_eq!(
            fails(&["exec", "--on", "box", "ls"]),
            ErrorKind::UnknownArgument
        );
        assert_eq!(
            fails(&["exec", "--on", "box"]),
            ErrorKind::MissingRequiredArgument
        );
        assert_eq!(
            fails(&["exec", "--", "ls"]),
            ErrorKind::MissingRequiredArgument
        );
        let r = exec_run(&["exec", "--on", "auto", "--shell", "make clean && make"]);
        assert_eq!(r.shell.as_deref(), Some("make clean && make"));
        assert!(r.argv.is_empty());
        assert_eq!(
            fails(&["exec", "--on", "box", "--shell", "x", "--", "ls"]),
            ErrorKind::ArgumentConflict
        );
    }

    #[test]
    fn exec_flags_parse_and_conflict_as_documented() {
        let r = exec_run(&[
            "exec",
            "--on",
            "auto",
            "--os",
            "linux",
            "--arch",
            "arm64",
            "--include-self",
            "-i",
            "--pty",
            "--cwd",
            "src",
            "--env",
            "A=1",
            "--env",
            "B=x=y",
            "--label",
            "build",
            "--timeout",
            "30m",
            "--cpu",
            "10m",
            "--mem",
            "2G",
            "--raw",
            "--project",
            "web",
            "--",
            "make",
        ]);
        assert_eq!(
            (r.os.as_deref(), r.arch.as_deref()),
            (Some("linux"), Some("arm64"))
        );
        assert!(r.include_self && r.interactive && r.pty && r.raw && !r.detach);
        assert_eq!(r.env, ["A=1", "B=x=y"]);
        assert_eq!(
            (r.cwd.as_deref(), r.label.as_deref(), r.project.as_deref()),
            (Some("src"), Some("build"), Some("web"))
        );
        assert_eq!(
            (r.timeout.as_deref(), r.cpu.as_deref(), r.mem.as_deref()),
            (Some("30m"), Some("10m"), Some("2G"))
        );
        assert!(exec_run(&["exec", "--on", "m", "-d", "--", "sleep", "9"]).detach);
        assert_eq!(
            fails(&["exec", "--on", "m", "-d", "-i", "--", "cat"]),
            ErrorKind::ArgumentConflict
        );

        let req = |args: &[&str]| {
            crate::remote::cmd::spawn_request(&exec_run(args), Some("sub/dir".into()), None)
        };
        let v = req(&[
            "exec",
            "--on",
            "m",
            "--env",
            "A=1",
            "--timeout",
            "2h",
            "--mem",
            "1G",
            "--",
            "ls",
        ])
        .unwrap();
        assert_eq!(v["argv"], serde_json::json!(["ls"]));
        assert_eq!(
            v["cwd"], "sub/dir",
            "the cwd follows this one into the project"
        );
        assert_eq!(v["env"], serde_json::json!([["A", "1"]]));
        assert_eq!(
            (v["wall_s"].as_u64(), v["mem"].as_u64()),
            (Some(7200), Some(1 << 30))
        );
        assert!(v.get("shell").is_none() && v.get("pty").is_none());
        let v = crate::remote::cmd::spawn_request(
            &exec_run(&["exec", "--on", "m", "--cwd", ".", "--pty", "--", "vi"]),
            None,
            Some((40, 120)),
        )
        .unwrap();
        assert_eq!(
            (v["cwd"].as_str(), v["pty"].clone()),
            (Some("."), serde_json::json!([40, 120]))
        );
        assert!(
            req(&["exec", "--on", "m", "--os", "linux", "--", "ls"])
                .unwrap_err()
                .contains("--on auto")
        );
        assert!(req(&["exec", "--on", "m", "--env", "=x", "--", "ls"]).is_err());
        assert!(req(&["exec", "--on", "m", "--timeout", "soon", "--", "ls"]).is_err());
        assert!(req(&["exec", "--on", "m", "--mem", "2T", "--", "ls"]).is_err());
    }

    #[test]
    fn exec_policy_subcommands_need_no_target() {
        let policy = |args: &[&str]| match parse(args) {
            Cmd::Exec {
                cmd: Some(ExecCmd::Policy { cmd }),
                ..
            } => cmd,
            other => panic!("{other:?}"),
        };
        assert!(matches!(
            policy(&["exec", "policy", "show"]),
            PolicyCmd::Show
        ));
        assert!(matches!(
            policy(&["exec", "policy", "mode", "allow-list", "--caller", "laptop"]),
            PolicyCmd::Mode { mode, caller: Some(c) } if mode == "allow-list" && c == "laptop"
        ));
        assert_eq!(
            fails(&["exec", "policy", "mode", "everything"]),
            ErrorKind::InvalidValue
        );
        assert!(matches!(
            policy(&["exec", "policy", "allow", "laptop", "cargo test **"]),
            PolicyCmd::Allow { caller, pattern } if caller == "laptop" && pattern == "cargo test **"
        ));
        assert!(matches!(
            policy(&["exec", "policy", "deny", "laptop", "git -c *"]),
            PolicyCmd::Deny { .. }
        ));
        assert!(matches!(
            policy(&["exec", "policy", "shell", "laptop", "make clean && make"]),
            PolicyCmd::Shell { string, .. } if string == "make clean && make"
        ));
        assert!(matches!(
            policy(&["exec", "policy", "rm", "laptop"]),
            PolicyCmd::Rm { pattern: None, .. }
        ));
        assert!(matches!(
            policy(&["exec", "policy", "rm", "laptop", "-x *"]),
            PolicyCmd::Rm { pattern: Some(p), .. } if p == "-x *"
        ));
        assert!(matches!(
            policy(&["exec", "policy", "test", "laptop", "--", "git", "-c", "x"]),
            PolicyCmd::Test { argv, .. } if argv == ["git", "-c", "x"]
        ));
        assert_eq!(
            fails(&["exec", "policy", "test", "laptop", "git"]),
            ErrorKind::UnknownArgument
        );
        assert!(matches!(
            policy(&["exec", "policy", "init", "--sandbox", "--creator", "k"]),
            PolicyCmd::Init { sandbox: true, creator: Some(c) } if c == "k"
        ));
        assert_eq!(
            fails(&["exec", "policy", "init"]),
            ErrorKind::MissingRequiredArgument
        );
        assert!(matches!(
            policy(&["exec", "policy", "audit"]),
            PolicyCmd::Audit { tail: 20 }
        ));
        assert!(matches!(
            policy(&["exec", "policy", "audit", "--tail", "5"]),
            PolicyCmd::Audit { tail: 5 }
        ));
        fails(&["exec", "--on", "m", "policy", "show"]);
    }

    #[test]
    fn jobs_subcommands_and_their_flags() {
        let jobs = |args: &[&str]| match parse(args) {
            Cmd::Jobs {
                cmd,
                on,
                all,
                project,
            } => (cmd, on, all, project),
            other => panic!("{other:?}"),
        };
        assert!(matches!(jobs(&["jobs"]), (None, None, false, None)));
        assert!(
            matches!(jobs(&["jobs", "--on", "box"]), (None, Some(m), false, None) if m == "box")
        );
        assert!(
            matches!(jobs(&["jobs", "--all", "--project", "web"]), (None, None, true, Some(p)) if p == "web")
        );
        assert_eq!(
            fails(&["jobs", "--on", "box", "--all"]),
            ErrorKind::ArgumentConflict
        );
        assert!(matches!(
            jobs(&["jobs", "logs", "box:ab12", "-f", "--tail", "100", "--raw"]).0,
            Some(JobsCmd::Logs { job, follow: true, from: None, tail: Some(100), raw: true }) if job == "box:ab12"
        ));
        assert!(matches!(
            jobs(&["jobs", "logs", "ab12", "--from", "7"]).0,
            Some(JobsCmd::Logs {
                from: Some(7),
                follow: false,
                ..
            })
        ));
        assert_eq!(
            fails(&["jobs", "logs", "ab", "--from", "1", "--tail", "2"]),
            ErrorKind::ArgumentConflict
        );
        assert!(matches!(
            jobs(&["jobs", "attach", "ab12"]).0,
            Some(JobsCmd::Attach { raw: false, .. })
        ));
        assert!(matches!(
            jobs(&["jobs", "input", "ab12", "--eof"]).0,
            Some(JobsCmd::Input { eof: true, .. })
        ));
        assert!(
            matches!(jobs(&["jobs", "signal", "ab12", "TERM"]).0, Some(JobsCmd::Signal { sig, .. }) if sig == "TERM")
        );
        assert!(matches!(
            jobs(&["jobs", "kill", "ab12"]).0,
            Some(JobsCmd::Kill { .. })
        ));
        assert!(matches!(
            jobs(&["jobs", "wait", "ab12", "--timeout", "5m"]).0,
            Some(JobsCmd::Wait { timeout: Some(t), .. }) if t == "5m"
        ));
        assert!(matches!(
            jobs(&["jobs", "forget", "ab12"]).0,
            Some(JobsCmd::Forget { .. })
        ));
        assert!(
            matches!(jobs(&["jobs", "wait", "ab12", "--project", "web"]).3, Some(p) if p == "web")
        );
        assert_eq!(
            fails(&["jobs", "signal", "ab12"]),
            ErrorKind::MissingRequiredArgument
        );
    }

    #[test]
    fn shared_subcommands_and_their_conflicts() {
        let shared = |args: &[&str]| match parse(args) {
            Cmd::Shared {
                cmd: SharedSub::Files(cmd),
                project,
            } => (cmd, project),
            other => panic!("{other:?}"),
        };
        assert!(matches!(
            shared(&["shared", "put", "a.txt", "--name", "notes", "--tmp"]).0,
            SharedCmd::Put { name: Some(n), tmp: true, keep: None, .. } if n == "notes"
        ));
        assert!(matches!(
            shared(&["shared", "put", "a.txt", "--keep", "7d"]).0,
            SharedCmd::Put { tmp: false, keep: Some(k), .. } if k == "7d"
        ));
        assert_eq!(
            fails(&["shared", "put", "a", "--tmp", "--keep", "1d"]),
            ErrorKind::ArgumentConflict
        );
        assert!(matches!(
            shared(&["shared", "get", "notes", "--to", "/x", "--force"]).0,
            SharedCmd::Get {
                to: Some(_),
                force: true,
                tmp: false,
                downloads: false,
                ..
            }
        ));
        assert!(matches!(
            shared(&["shared", "get", "notes", "--tmp"]).0,
            SharedCmd::Get { tmp: true, .. }
        ));
        assert!(matches!(
            shared(&["shared", "get", "notes", "--downloads"]).0,
            SharedCmd::Get {
                downloads: true,
                ..
            }
        ));
        assert!(matches!(
            shared(&["shared", "get", "notes"]).0,
            SharedCmd::Get {
                to: None,
                tmp: false,
                downloads: false,
                ..
            }
        ));
        assert_eq!(
            fails(&["shared", "get", "n", "--tmp", "--to", "/x"]),
            ErrorKind::ArgumentConflict
        );
        assert_eq!(
            fails(&["shared", "get", "n", "--downloads", "--to", "/x"]),
            ErrorKind::ArgumentConflict
        );
        assert_eq!(
            fails(&["shared", "get", "n", "--tmp", "--downloads"]),
            ErrorKind::ArgumentConflict
        );
        assert_eq!(
            fails(&["shared", "get", "n", "--force"]),
            ErrorKind::MissingRequiredArgument
        );
        assert!(
            matches!(shared(&["shared", "ls", "--project", "web"]), (SharedCmd::Ls, Some(p)) if p == "web")
        );
        assert!(matches!(
            shared(&["shared", "rm", "notes"]).0,
            SharedCmd::Rm { .. }
        ));
        assert!(matches!(
            shared(&["shared", "tmp", "--name", "out.log"]).0,
            SharedCmd::Tmp { name: Some(_) }
        ));
        assert!(matches!(shared(&["shared", "usage"]).0, SharedCmd::Usage));
        assert!(matches!(shared(&["shared", "clean"]).0, SharedCmd::Clean));
        assert_eq!(
            fails(&["shared", "grant", "m"]),
            ErrorKind::InvalidSubcommand
        );
    }

    #[test]
    fn shared_reset_epoch_takes_one_project_and_an_optional_yes() {
        let reset = |args: &[&str]| match parse(args) {
            Cmd::Shared {
                cmd: SharedSub::ResetEpoch { name, yes },
                project,
            } => (name, yes, project),
            other => panic!("{other:?}"),
        };
        assert_eq!(
            reset(&["shared", "reset-epoch", "web"]),
            ("web".to_owned(), false, None)
        );
        assert_eq!(
            reset(&["shared", "reset-epoch", "web", "--yes"]),
            ("web".to_owned(), true, None)
        );
        assert_eq!(
            fails(&["shared", "reset-epoch"]),
            ErrorKind::MissingRequiredArgument
        );
    }

    #[test]
    fn reset_epoch_asks_a_person_and_refuses_a_script_without_yes() {
        assert!(reset_epoch_asks(false, true).unwrap());
        assert!(!reset_epoch_asks(true, true).unwrap());
        assert!(!reset_epoch_asks(true, false).unwrap());
        let e = reset_epoch_asks(false, false).unwrap_err();
        assert_eq!(e.code, EXIT_USAGE);
        assert!(e.msg.contains("--yes"), "{}", e.msg);
    }

    #[test]
    fn reset_epoch_refusals_use_the_auth_and_failure_exit_codes() {
        use crate::cloud::shared::ResetError;
        let code = |e| reset_epoch_coded(e).code;
        assert_eq!(code(ResetError::NotOwner), EXIT_AUTH);
        assert_eq!(code(ResetError::NoMark), EXIT_FAIL);
        assert_eq!(
            code(ResetError::NotBelow {
                mark: 3,
                server: Some(3)
            }),
            EXIT_FAIL
        );
        let down = crate::cloud::shared::Error::Api(crate::cloud::api::SharedError::Transport(
            "down".into(),
        ));
        assert_eq!(code(ResetError::Failed(down)), EXIT_NOT_RUNNING);
    }

    #[test]
    fn machines_keeps_its_listing_and_gains_live_and_show() {
        assert!(matches!(parse(&["machines"]), Cmd::Machines { cmd: None }));
        assert!(matches!(
            parse(&["machines", "revoke", "m_1"]),
            Cmd::Machines {
                cmd: Some(MachinesCmd::Revoke { .. })
            }
        ));
        assert!(matches!(
            parse(&["machines", "live", "--project", "web"]),
            Cmd::Machines { cmd: Some(MachinesCmd::Live { project: Some(p) }) } if p == "web"
        ));
        assert!(matches!(
            parse(&["machines", "show", "box"]),
            Cmd::Machines { cmd: Some(MachinesCmd::Show { machine, project: None }) } if machine == "box"
        ));
        for args in [
            &["machines", "live"][..],
            &["machines", "show", "box"],
            &["exec", "--on", "m", "--", "ls"],
            &["exec", "policy", "show"],
            &["jobs"],
            &["jobs", "logs", "ab"],
            &["shared", "ls"],
            &["shared", "usage"],
        ] {
            assert!(supports_json(&parse(args)), "{args:?}");
        }
    }

    #[test]
    fn human_status_cleans_peer_strings() {
        let r = "session role=host pid=1 project=p root=/r listen=0.0.0.0:1\npeer id=1 name=a%1B%5B2Jb fpr=00 state=live rtt_us=2000\n";
        let h = human_status(r);
        assert!(h.contains("peer a[2Jb"), "{h}");
        assert!(!h.contains('\x1b'));
    }
}
