<div align="center">

<img src="https://raw.githubusercontent.com/CoreTools-Org/proj/main/.github/assets/hero.svg" alt="proj: a host and a guest joined by a direct LAN link and by relays through proj Cloud, all carrying one Noise session" width="880">

**One working tree on every machine.**

[![CI](https://img.shields.io/github/actions/workflow/status/CoreTools-Org/proj/ci.yml?branch=main&style=flat-square&labelColor=08090a&label=CI)](https://github.com/CoreTools-Org/proj/actions/workflows/ci.yml)
[![License: MIT](https://img.shields.io/badge/license-MIT-ff6b2c?style=flat-square&labelColor=08090a)](https://github.com/CoreTools-Org/proj/blob/main/LICENSE)
[![Rust 1.89+](https://img.shields.io/badge/rust-1.89%2B-ff6b2c?style=flat-square&labelColor=08090a)](https://www.rust-lang.org)
![Host](https://img.shields.io/badge/host-macOS%20%7C%20Linux%20%7C%20Windows-8a8a90?style=flat-square&labelColor=08090a)
![Guest](https://img.shields.io/badge/guest-Linux%20(FUSE)%20%7C%20macOS%20(experimental)%20%7C%20Windows%20(WinFsp)-8a8a90?style=flat-square&labelColor=08090a)

[Install](#install) · [Use](#use) · [proj Cloud](#proj-cloud) · [Console](#the-console) · [Remote](#remote-machines-and-shared-files) · [Builds](#builds-and-build-cache) · [How it works](#how-it-works) · [Speed](#speed) · [Security](#security) · [Docs](#docs)

<img src="https://raw.githubusercontent.com/CoreTools-Org/proj/main/.github/assets/divider.svg" alt="" width="880">

</div>

<br>

proj lets two coding agents, or you and an agent, work on one project at the same time from different machines. One
machine holds the real files. The others mount them as a normal directory, so `cargo build`, `rg`, `git status` and
editors work there without a copy that can drift. Edits from either side show up on the other side within
milliseconds, including inotify events, so file watchers keep working.

The machine that holds the files can be a Mac, Linux or Windows box on your network, or proj Cloud, which can host the files
for you or relay between your machines. The same engine, the same Noise-encrypted protocol and the same merge rules
run in every case. The machines of a project can also run commands for each other and share files, see
[remote machines](#remote-machines-and-shared-files).

<table>
<tr>
<td width="25%" valign="top"><b>One source of truth</b><br><sub>The host's disk is the project. A guest is a FUSE mount with a cache, not a second copy, and the host tells it what changed.</sub></td>
<td width="25%" valign="top"><b>Gitignore is exact</b><br><sub>Ignored paths never leave the machine that made them. <code>target/</code> on the guest is a Linux build; <code>target/</code> on the Mac is a macOS build.</sub></td>
<td width="25%" valign="top"><b>Merge or refuse</b><br><sub>Non-overlapping edits merge. Overlapping ones refuse the later edit. No <code>.orig</code>, <code>.bak</code> or conflict-marker files, ever.</sub></td>
<td width="25%" valign="top"><b>Encrypted and pinned</b><br><sub>Noise handshake, then pinned keys. On a LAN you compare a short code once. A guest can touch only the synced project.</sub></td>
</tr>
</table>

## Install

**macOS and Linux**

```sh
curl -fsSL https://proj.sh | sh
```

The script downloads the latest release for your machine, checks it against the `.sha256` file published beside it and installs `proj` to `~/.local/bin`
(`PROJ_INSTALL_DIR` changes that, `PROJ_VERSION` pins a release). Prebuilt binaries cover macOS (Apple silicon and
Intel) and Linux (x86_64 and arm64, static).

On macOS 27 and later the script installs the native app, `~/Applications/Proj.app`, and links `proj` to the command
line tool inside it; enable "proj" once under System Settings > General > Login Items & Extensions > File System
Extensions. `PROJ_NO_APP=1` installs only the bare binary there.

**Windows**

```powershell
irm https://proj.sh/install.ps1 | iex
```

The script does the same for Windows 10 and 11 (x86_64 and arm64): it checks the `.sha256` file, installs `proj.exe` to
`~\.local\bin` (the same `PROJ_INSTALL_DIR` and `PROJ_VERSION` apply) and adds that directory to your user `PATH`.

The install scripts check only that `.sha256` file. They cannot verify the ML-DSA-65 half of the release signature, so
the check shows that the download is intact, not who published it. `proj update` does verify the signed release
manifest, as described below and in [SECURITY.md](SECURITY.md).

**Update**

```sh
proj update
```

This installs the latest release over the running binary. It fetches from the GitHub release over HTTPS only and
checks the signed release manifest: `SHA256SUMS.sig` holds an Ed25519 and an ML-DSA-65 signature over the release tag
and `SHA256SUMS`, both must verify against the keys built into the running binary (`release-keys.txt`), and the archive
must match its line in that manifest. The per-asset `.sha256` file is not used. Then it checks the archive's contents
and runs the new binary once before it replaces the old one. A release without a valid signed manifest, which includes
releases published before signing started, is refused. `proj update --check` prints the current and latest versions and exits with 10 when an update is
available; `proj update --version X` installs a specific release, older ones included; `--json` prints the result as
JSON. It needs `curl` and `tar` (Windows ships both in System32). When `proj` runs from `Proj.app`, `proj update` replaces the whole app (it needs
`ditto` and `codesign`, which macOS has) with the same checks plus the Developer ID signature.
Running host and join sessions keep the old version until you restart them. A binary that a package manager owns, or
in a directory you cannot write, is left alone with a message.

Protocol version 3 is a hard cut: a host and guest on different sides of it refuse each other with a message to run
`proj update`, so update both machines. The sessions that machines of one project open for commands and shared files
have a version of their own, peer protocol 2, with the same rule: two machines on different versions refuse each
other, so update every machine of a project. The first run after the update creates a new post-quantum identity and
sets the old one aside; run `proj login` again, pair LAN peers again, and expect the first join of each relay host to
compare a code again.

**From source**

```sh
cargo install --git https://github.com/CoreTools-Org/proj
```

A Linux guest needs `fuse3` (`fusermount3`). On Debian or Ubuntu: `sudo apt install fuse3`.

A macOS guest is experimental. On macOS 27 or later it mounts through proj's own FSKit module, `ProjFS`, a user-space
app extension inside `Proj.app` (the install script puts the app in `~/Applications`). It needs no macFUSE; enable it
once in System Settings > General > Login Items & Extensions > File System Extensions (the app's Health screen has a
button for it). The native backend has been verified on real mounts on macOS 27.2.

Otherwise a macOS guest needs macFUSE 5.5 or later (https://macfuse.github.io), which has not been verified against a
real mount yet. It mounts with macFUSE's FSKit backend (macOS 15.4 or later, with its extension enabled in the same
System Settings pane). `auto` uses the native module whenever `Proj.app` is installed and never touches macFUSE then; it uses macFUSE FSKit only without the app;
`mount.macos_backend` in the config file forces one. A Mac that only runs `proj host` needs none of this.

A Windows guest mounts through WinFsp's native API (https://winfsp.dev, `winget install WinFsp.WinFsp`). The mount
point is a directory that does not exist yet, or a free drive letter such as `proj join P:`. Symlinks in the project
need Developer Mode (Settings > System > For developers) on a Windows host; a Windows guest creates them without it.

Tools such as Claude refuse to run when the working directory is itself a mount point, so a plain `proj join` on Windows
mounts a base at `.\<project>` and shows the project as the folder `.\<project>\<project>` inside it. `proj join --into DIR`
(or `--into X:`) chooses the base. A second `proj join` into a base that is already mounted attaches its project to the
terminal that owns the base and shows it in a full console of its own; quitting the owner unmounts the base and ends
every project in it. `proj join PATH` still mounts the project at `PATH` itself.

Run `proj doctor` on each machine to check the setup; it prints a fix for anything missing.

## Use

On the machine that has the project, for example a Mac:

```sh
proj host
```

On the machine that should mount it, for example a Linux box:

```sh
proj join
```

The guest lists the hosts it finds on the network (mDNS). Pick one and press Enter. Both screens show the same
short code. Check that they match, press `a` on the host and `y` on the guest, and the project is mounted at
`./<project>`.

<p align="center"><img src="https://raw.githubusercontent.com/CoreTools-Org/proj/main/.github/assets/pairing.svg" alt="Joining takes four steps: the host waits, the guest joins, both compare a code and the host accepts, and the keys are pinned" width="880"></p>

The code is only asked for once. After that the two machines recognise each other by key, so `proj join` mounts
straight away. Across a VPN or when mDNS is blocked, use `proj join --connect HOST:47474` (and `proj host
--no-mdns`). `proj trust add` and `proj key show --export` set up keys by hand, without a code, for CI.

<p align="center"><img src="https://raw.githubusercontent.com/CoreTools-Org/proj/main/.github/assets/tui-pairing.svg" alt="The host screen with a pairing request: the guest name, a large verification code and a countdown" width="720"></p>

Once paired, both sides open on the Sync view: counters for files, bytes, fetches, commits, merges and refusals, the
peers with their path and round trip, and a ledger of every change and who made it. Select a row and press Enter to
see a diff of that change. A guest diffs the version before the change against the one after it; the host keeps no
history, so it compares the working tree against git HEAD and labels it that way.

<table>
<tr>
<td width="50%"><img src="https://raw.githubusercontent.com/CoreTools-Org/proj/main/.github/assets/tui-sync.svg" alt="The Sync view of a host with one live guest, counters and a ledger that includes a merged and a refused edit"></td>
<td width="50%"><img src="https://raw.githubusercontent.com/CoreTools-Org/proj/main/.github/assets/tui-guest.svg" alt="The Sync view of a Linux guest that has mounted the project"></td>
</tr>
</table>

The screens are captures of a macOS host and a Linux guest running against each other, using a throwaway project. The
interface animates only while something is changing and stops all timers when the terminal loses focus, so an idle
`proj` costs nothing.

**Scripting.** Without a terminal, or with `--no-tui`, `host` and `join` print one record per line and take commands
on stdin (`accept`, `confirm yes`, `join N`, `status`, `quit`), which is what scripts and agents use. `--json` makes
`whoami`, `machines` (also `machines live` and `show`), `projects`, `cache token`, `config list`, `links`, `doctor`,
`status`, `sync`, `login`, `share`, `cloud push`, `pending`, `accept`, `reject`, `stop`, the `sandbox` commands, `exec`, `jobs`, `shared` and `bench` print JSON and
nothing else, and a command that fails prints one `{"error":{"code","message","retryable"}}` object. `proj skills install` teaches
Claude Code and Codex how to drive all of it. Exit codes are listed in
[docs/configuration.md](docs/configuration.md#exit-codes).

**Hosting in the background.** A `proj host` ends with the command that started it. `proj host --detach` (with or
without `--cloud`) returns once the host is up and leaves it running on its own, which is what an agent needs when its
tool kills commands after a time limit:

```sh
proj host --detach          # prints the session and where its log is
proj logs -f                # follow it
proj pending                # pairing and approval requests, answered with proj accept ID or proj reject ID
proj stop                   # end it; on a relay host this deletes the project and its shares (--keep holds on)
```

**More than once on one device.** `proj join` can run several times for one project, each into a folder of its own, and
also on the machine that hosts it. The machine recognises its own keys, so joining your own project needs no code. The
mount point has to be outside the hosted folder.

```sh
proj join --cloud orbit ./one
proj join --cloud orbit ./two       # in another terminal
```

**Knowing the host has it.** On a joined project `proj sync` returns once every edit made so far has reached the host.

**Shell completions.** `proj completions bash|zsh|fish|powershell|elvish` prints the script for your shell.
Save it where the shell looks, for example `proj completions zsh > "${fpath[1]}/_proj"` (see `proj completions --help`).

## proj Cloud

With a paid plan, proj Cloud works when the machines are not on one network, or when nobody's laptop should have to
stay awake. Free LAN `proj host` and `proj join` work as before and never contact proj Cloud.

```sh
proj login                              # device code: prints a code and a link, registers this machine
proj cloud push orbit                   # create a cloud project and upload the tree, honouring .gitignore
proj join --cloud orbit ./orbit         # mount it from any machine
```

- **Cloud projects.** The files live on proj Cloud, which runs the host engine itself. A mount lists the tree at once
  and fetches file contents the first time they are read. Compare-and-set, merge and ignore rules are the ones a LAN
  host applies. `proj share orbit EMAIL --role editor` (or `viewer`, which is read-only) invites someone else: membership is
  by invitation only and starts when they accept it from the console, the dashboard or Proj.app, so nothing is shared
  before that. An invitation expires after 7 days. Inviting an address that is already a member changes its role at once.
- **Relay projects.** `proj host --cloud orbit` hosts the project from one of your machines, and guests run
  `proj join --cloud orbit`. proj Cloud only relays: the Noise session is end to end between the host and each guest.
  When the network allows, the pair upgrades to a direct QUIC path, authenticated with a P-384 certificate whose hash
  was exchanged over the signalling channel, and falls back to the relay without dropping the session. A relay project
  is a session: it exists while it is hosted, and proj Cloud deletes it, with its shares, when the host quits or
  has been gone for 24 hours. `proj stop --keep`, and a signal to a detached host, let it go without deleting it, so
  hosting again within that time takes back the same project. A host that comes back after the project was deleted registers it again under the
  same name, so its approvals carry over. Share it again for the next session.
- **Going online from a LAN host.** A plain `proj host` can also become a relay project while it runs, so a machine
  that only reaches the cloud, such as a sandbox, can join it: `proj host --upgrade` (the `o` key in the console, or
  the Go online button in Proj.app) needs `proj login`, keeps every LAN guest connected and re-pairs nothing, and the
  relay guests are approved on this machine as usual. It creates a new relay project named like the folder and fails
  when a project of that name exists already. `proj host --offline` takes the cloud front down again and leaves the LAN
  host running. `proj sandbox up` offers the upgrade when it finds that only a LAN host serves the project.
- **Relay approval.** Sharing puts a machine on the roster, but the host decides. The first time a machine joins, the
  host shows its name, fingerprint, role and a code, and the guest shows the same code: press `a` to approve (or `v` to
  approve it read-only, `r` to reject) and `y` on the guest. The approval is kept on the host per machine key, and the
  guest pins the host machine, so later sessions connect without a code. `x` revokes a guest and denies its key until
  `proj trust allow`; `proj trust list` shows approved and denied machines.
- **Git in shared projects.** A guest cannot write `.git` on a LAN host. On cloud projects, one editor session at a
  time holds a git claim and may change `.git`; it frees itself after 30 seconds without a change by default, or
  when you press `g`. A guard refuses hooks, config keys outside an allowlist, and gitlink files that point outside a `.git`
  tree, because git would run them on every member's machine.
- **Directory links.** `proj link`, `proj unlink` and `proj links` record which cloud project a directory belongs to;
  `cloud push`, `host --cloud` and `join --cloud` record it themselves.

### Sandboxes on instabox

`proj sandbox` provisions an [instabox](https://instabox.sh) sandbox and joins it to a cloud or relay project in the
background, so an agent or a second shell can work on the project from a cloud VM. The instabox API key is yours and
stays on this machine: `proj sandbox key set` stores it in a private file in the config directory (`INSTABOX_API_KEY`
overrides it) and it is never sent to proj Cloud.

```sh
proj sandbox key set                    # paste the instabox API key (ibk_...)
proj sandbox up orbit                   # new box, proj installed, project mounted at ~/orbit
proj sandbox options                    # the sizes, templates and snapshots your instabox plan can start from
proj sandbox up orbit --snapshot my-dev --template universal   # (pick one) start from a snapshot or another template
proj sandbox ls                         # boxes proj made, with their project, state and proj version
proj sandbox down box-name              # disconnect, then delete, pause or keep the box (asks)
```

`up` asks proj Cloud for a single-use enrollment key that expires after 30 minutes and hands it to the box over the
exec channel only. The box installs proj, signs in as an ephemeral machine and runs `proj join` as a systemd service, so
the mount survives reconnects and restarts of the box, and the service keeps retrying while the network is not up. For a relay project the box is approved before it joins, with no
code to compare: the box pins the host this machine verified, and the host approves the box directly when this machine
is the host. When this machine is an editor guest, it vouches for the box and the host shows a prompt for a sandbox
that guest is creating; approve it there, or set `relay.vouch = auto` on the host to take such vouches without a prompt.
Revoking a guest on the host revokes every box it vouched for. The box's approval on the host lapses after 24 hours
unless the box is attached, which renews it every 10 minutes. The box's sign-in is limited to that one project, at editor role or lower, whatever the rest of your account can reach.
It runs the install script of the server you use and is approved as an editor, so create sandboxes only with a server
you trust. The box starts with an exec policy that runs commands from machines approved there as editors without a prompt (see
[remote machines](#remote-machines-and-shared-files)). Join the project once from this machine first so it has verified the host. Deleting a box with `proj sandbox down` or `rm` revokes its machine; a paused box keeps it, and an ephemeral machine
that stays disconnected for 24 hours is deleted from your account. `--mount PATH` picks another mount point, `--cd` makes shells in the box start in the project, and
`--name` reuses a box proj made before. `--template TEMPLATE[@VERSION]` starts from another built-in instabox template and
`--snapshot SNAPSHOT` (an id or a name) from one of your own snapshots instead of the default `agent-browser`;
`proj sandbox options` lists what your plan offers, and a size, template or snapshot it does not allow is refused before
anything is created. A snapshot taken at a fixed size starts at that size. When a relay host quits, proj asks what to do with the sandboxes joined to it.

`proj machines` lists and revokes the machines on your account (`proj machines live` shows the ones online in a
project), and `proj logout` revokes this one. For local
development, `proj config set server http://localhost:3000` points `proj login` at a dev stack. Every command is in
[docs/configuration.md](docs/configuration.md#cloud-commands).

## The console

Run `proj` in a project, or anywhere for the home screen, and a full-screen console opens with eight views. `proj host`
and `proj join` open the same console on the Sync view. Keys `1` to `8` switch views, `?` opens the keyboard sheet for
the current view, and `q` quits.

<table>
<tr>
<td width="50%" valign="top"><img src="https://raw.githubusercontent.com/CoreTools-Org/proj/main/.github/assets/tui-home.svg" alt="The home screen with the proj mark, a sign-in prompt and the list of recent projects"><br><b>Home and Overview.</b> Home offers sign-in and your recent projects. Inside a project, Overview shows sync, git, builds and cloud state on one page.</td>
<td width="50%" valign="top"><img src="https://raw.githubusercontent.com/CoreTools-Org/proj/main/.github/assets/tui-git.svg" alt="The Git workbench with staged, unstaged and untracked files and the diff of the selected file"><br><b>Git.</b> A workbench: stage hunks or single lines, commit, pull, push, branches, stash, log, and GitHub pull requests, issues, workflow runs, releases and review threads through the <code>gh</code> CLI or a token.</td>
</tr>
<tr>
<td width="50%" valign="top"><img src="https://raw.githubusercontent.com/CoreTools-Org/proj/main/.github/assets/tui-builds.svg" alt="The Builds view with three make tasks, their run times and the log of the selected task"><br><b>Builds.</b> Tasks found in the project (Cargo, package.json scripts, make targets, Gradle, Go, Bazel), run with history and a live log, and with the build cache wired in when you have turned it on (it is opt-in).</td>
<td width="50%" valign="top"><img src="https://raw.githubusercontent.com/CoreTools-Org/proj/main/.github/assets/tui-help.svg" alt="The Help view showing the Sync keyboard sheet with each key drawn as a keycap"><br><b>Help.</b> A keycap sheet for every view, generated from the code that handles the keys, and the settings of the config file. Account, Sync and the rest are one key away.</td>
</tr>
</table>

Machines lists the project's machines that are online, with what each has free, and edits this machine's exec policy
rules for them; Jobs shows the jobs running here for other machines and the ones this machine started elsewhere, with
their output, and can signal, kill or forget them. Account lists your projects, machines, invites, build cache tokens
and plan, and lets you share, host, mount, revoke and purge. `proj dash` opens the console on the dashboard; with
`--no-tui` it prints one JSON document instead.

## Remote machines and shared files

While `proj host` or `proj join` runs for a project, its machine can answer the project's other machines. They open
end-to-end sessions with each other, using the same keys and handshake as the sync. On a LAN project the host forwards
their encrypted traffic, and on relay and cloud projects proj Cloud does, until a direct path takes over where the
network allows. The forwarder cannot read it or start anything.

```sh
proj machines live                              # machines online in the project, with free CPU and memory
proj exec --on build-box -- cargo test          # run a command there; the command follows `--`
proj exec --on auto --os linux -d -- make -j8   # proj picks the machine; -d prints the job instead of attaching
proj jobs logs -f build-box:1f3a                # follow it; also wait, attach, input, signal, kill, forget
proj shared put ./report.pdf                    # share a file with the project's machines
proj shared get report.pdf --to ~/Downloads     # pull it; --tmp and --downloads are the other places
```

- **Exec is off by default and the target decides.** A machine runs another's command only for a key it approved itself
  as an editor for that project (an approval holds in one place only), and only under its own `exec-policy.toml`, which `proj exec policy` and the Machines view edit and
  nothing sent over the network can. Modes are `off`, `ask` (always prompt), `allow-list` (listed commands run, the rest
  prompt) and `allow-all`; patterns match the argument list, not a shell string, and deny rules win in every mode. A
  prompt shows the caller, the whole command, its folder, environment names and limits: `a` allows once, `A` allows and
  remembers the exact command, `r` rejects and `d` rejects and denies the machine. With nobody to answer, the request
  is refused. A sandbox box starts in `allow-all` for approved editors, so its creator needs no prompt. See
  [SECURITY.md](SECURITY.md) for what that does and does not protect.
- **Jobs belong to the machine they run on.** `exec -d` starts one and `proj jobs` lists, follows, steers and ends it;
  stopping `proj exec` only detaches. Jobs end when that machine's `proj host` or `proj join` quits, and revoking the
  caller kills its jobs. When a node dies uncleanly, the next node to start on that machine ends the jobs it left
  behind. `proj exec` and `proj jobs wait` exit with the command's own code, and 255 when proj failed. `--on auto` picks
  only machines this one has approved that take commands and have a free slot, and a viewer of the project may use it
  only with `--include-self`. Windows targets run jobs on pipes only, without `--pty`.
- **Shared files are not in the mount.** On relay and LAN projects a file stays on the machine that shared it and is
  served while that machine's session runs, and is kept for as long as the project exists: a relay project ends with
  its host's session, so its files go with it, and `--tmp` files go when the session ends. Only the machine that
  shared a file can remove it. On a cloud project the file is encrypted on
  your machine before it leaves, names included, so the proj server holds ciphertext, sizes and timestamps. It needs the
  project owner's `cache` plan, is limited to 4 GiB a file and 1000 files a project, and counts against the owner's
  cache allowance in a counter of its own; the build cache is not involved. The owner sets how long files are kept in
  the web dashboard: `keep`, `after-session:<n>h|d` (the default is 24 hours, for temporary files) or `age:<n>h|d`.
- **Pulls** go to the current directory or `--to PATH` (never cleaned up by proj; an existing file is replaced only
  with `--force`, which needs `--to`), the downloads folder with `--downloads`, or with `--tmp` a private path that the
  running session deletes when it ends.
- **The project key needs no command.** A machine that holds it hands it to the project's machines it has approved; for
  one it has not approved, the console shows a short code to compare.

## Builds and build cache

The build cache is opt-in and off by default: `proj run CMD...`, `proj shell` and the Builds view run plainly until you
enable it with `proj config set build_cache.enabled true` (every project) or `enabled = true` under `[cache]` in a
project's `.proj`. Once enabled, `proj run CMD...` runs a command with proj Cloud's build cache wired in through
environment variables. Nothing tracked is edited, and only tools whose marker files exist in the current directory are
enabled:

| Marker | Cache |
|---|---|
| `Cargo.toml` | sccache |
| `CMakeLists.txt`, `meson.build`, `configure.ac`, or a `Makefile` with C-family sources | sccache or ccache, including plain make |
| `go.mod` | Go `GOCACHEPROG` through `proj gocache` |
| `build.gradle(.kts)`, `settings.gradle(.kts)` | Gradle HTTP build cache |
| `pom.xml` | Maven build cache (needs the Maven build-cache extension) |
| `WORKSPACE`, `MODULE.bazel`, `.bazelversion` | Bazel remote cache |
| `turbo.json`, `nx.json` | Turborepo, Nx |

Cache keys are kept free of machine paths, so a second checkout or machine hits what the first one built. Without the
`cache` plan, or when signed out, the command runs plainly after one notice. A `.proj` file in the project root
turns the cache on for that project and overrides detection, `proj shell` or `proj run -- zsh` starts a session shell where cargo, go, npm and the
other build tools go through the cache on their own, and `eval "$(proj env)"` does the same for direnv.

When frust is installed (`fcargo` on your `PATH`), `proj run` and the Builds view use `fcargo` and
`fclippy` instead of cargo and clippy, with the same arguments and exit codes. `FRUST_BYPASS=1`, or
`build.prefer_frust = false`, turns that off.

## Config, skills and the RAM cache

- `proj config` edits `~/.config/proj/config.toml`: the cloud `server`, cache sizes, the macOS mount backend, terminal
  motion and theme, a daily update hint and build cache defaults. A flag beats the project's `.proj`, which beats the
  file, which beats the built-in default; `proj config list` shows where each value comes from.
- `proj skills install` writes a short guide for Claude Code (`~/.claude/skills/proj`) and Codex or other agents
  (`~/.agents/skills/proj`) covering the line protocol, cloud, remote machines and shared files, `proj run` and the exit
  codes.
- `proj join --ram[=SIZE]` keeps a RAM tier in front of the guest's disk blob cache: identical files share one
  copy, and it shrinks under memory pressure. `cache.ram` and `.proj` turn it on by default.

## How it works

<p align="center"><img src="https://raw.githubusercontent.com/CoreTools-Org/proj/main/.github/assets/flow.svg" alt="The host watches the disk and keeps an index; the guest mounts it over FUSE with an in-memory tree, a blob cache and a local overlay; one Noise session travels over the LAN, a relay through proj Cloud, or a direct QUIC path" width="880"></p>

The host runs one file-system watcher on the project root (FSEvents on macOS, inotify on Linux, ReadDirectoryChangesExW on Windows) and keeps an index of
every synced file. It indexes by stat keys alone and hashes file contents lazily in the background. The guest receives
that index when it joins, so `stat`, `readdir` and `git status` are answered from memory without a network round trip.
File contents are fetched on first read, checked against their hash and kept in an on-disk cache. When a file changes
on the host, the host pushes an invalidation, and the guest drops the stale data and raises the matching inotify
event. Paths that gitignore excludes live in a plain directory on the guest's own disk and never cross the link.
Neither the cache nor that directory outlives the session: quitting the guest unmounts and then deletes both, so every
join starts from a fresh snapshot of the host and a file the host deleted on purpose can never come back. Pairing is
not affected.

`.git` is read-only on the guest of a LAN host: you can run `git log`, `git diff` and `git status` there, but only the
host changes history. `git status` on the guest is fast with no extra git settings.

## Conflicts

<p align="center"><img src="https://raw.githubusercontent.com/CoreTools-Org/proj/main/.github/assets/merge.svg" alt="Both sides edit a file: non-overlapping hunks merge cleanly, overlapping hunks refuse the later edit with ECANCELED and leave no extra files" width="880"></p>

Every write is a compare-and-swap against the version the writer started from. If the file moved on, the guest
fetches the new version, runs a three-way merge, and tries again. If the merge is clean, both edits land. If it is
not, the later edit is refused: the writing program gets `ECANCELED`, the guest shows the host's content again, and
nothing else is written anywhere. Editors that save through a temporary file and a rename are handled the same way.

## Speed

<p align="center"><img src="https://raw.githubusercontent.com/CoreTools-Org/proj/main/.github/assets/speed.svg" alt="Medians of three runs on a hosted runner: find, git status and rg through the mount compared with native, first run and repeat, then latency for edits, writes, saves and joining, and throughput for bulk changes and a 512 MiB file" width="880"></p>

Measured end to end by the `bench` workflow (`scripts/bench-e2e.sh`): a real host and a real FUSE guest in one container on a GitHub-hosted runner, over loopback, on a checkout of 15,959 files (the source of proj's own dependencies). Medians of three runs, with the fastest and slowest shown as whiskers. "Native" is the same command run directly on the host's directory. Every join starts with an empty cache, so "first run" is what a new session sees and "repeat" is a repeat inside the same session.

The runner is a small shared machine and the host, the guest and the background hasher all run on its few cores, so the first-run numbers swing from run to run (the first `find` took between 1,189 and 1,733 ms). Real networks add their round-trip time to the first reads of uncached files. Writing a large file to the host is the slowest path here, at about 51 MiB/s against about 960 MiB/s for reading one.

A 30,000-file write storm inside an ignored `target/` directory costs the host 0 ms of CPU on Linux. On macOS the host uses a single FSEvents stream on the project root with the usual build directories excluded; with a project open, `fseventsd` uses about the same CPU as it would without proj. `proj bench` runs the micro-benchmarks. These numbers are for the LAN path over loopback; cloud and relay paths add the network between the machines.

## Security

<p align="center"><img src="https://raw.githubusercontent.com/CoreTools-Org/proj/main/.github/assets/security.svg" alt="Six layers of protection: Noise pairing, pinned keys, confinement to the project root, gitignored files stay home, a guarded .git, bounded parsing" width="880"></p>

Connections use the Noise protocol (X25519, ChaCha20-Poly1305, BLAKE2s) with ML-KEM-768 mixed in, so recorded traffic
stays secret against a future quantum computer as long as either X25519 or ML-KEM holds. First contact on a LAN is a
Noise XXpsk3 handshake that you confirm by comparing a short code on both screens; later connections use the pinned
keys (IKpsk2). Cloud projects pin the project's server key. On relay projects the host machine is the trust root: a guest
attaches only when the host approved its key by the same code flow and the server lists it, and the guest pins the
host machine after comparing that code; the server can drop a guest but never add one.
A paired guest can read and write the synced project and nothing else: paths are opened relative to the project root without following
symlinks, gitignored files are never served, `.git` is read-only or claim-guarded, and every length in the protocol is
bounded before anything is allocated. A guest cannot widen what is synced by editing a `.gitignore`. Remote commands
run only under the target machine's own policy, which is off until its user turns it on, and a cloud project's shared
files are encrypted before they leave your machine. Releases carry a manifest signed with Ed25519 and ML-DSA-65 that
`proj update` verifies; the install scripts check only a plain SHA-256 file. Details and the threat model are in
[SECURITY.md](SECURITY.md).
Report problems privately through GitHub security advisories.

## Limits

- The guest runs on Linux, on Windows through WinFsp, and experimentally on macOS through proj's own FSKit module
  (macOS 27 or later) or macFUSE 5.5 or later; only the native module has been verified on real mounts there, and the
  performance numbers here are from a Linux guest. Linux and Windows hosts work as well as a Mac.
- On a Windows guest, POSIX permission bits other than the owner's write bit (shown as the read-only attribute) are
  kept but not shown, files are owned by the mounting user, and `rename` with `RENAME_EXCHANGE` is refused.
- One project per `proj host` process.
- Paths deeper than 128 directories, and symlinks that would point outside the project root, are refused.
- Kernel passthrough, used for ignored files and for synced files while a guest writes them, needs `CAP_SYS_ADMIN`
  and a supporting file system; without it, their data goes through the daemon.
- In the synced tree a hard link becomes an independent copy, extended attributes are not supported on the guest,
  and `flock` and `fcntl` locks are not shared with the host. FIFOs and sockets can live only in ignored directories.
- Writes need the host to be reachable. Cached files stay readable if the link drops, and uncommitted guest writes
  are retried when it comes back.
- Nothing is kept between guest sessions. Quitting deletes the blob cache and the ignored-path overlay (build
  outputs, `node_modules`, virtual environments), so the next join downloads the project again and rebuilds them. A
  guest that was killed or lost power is cleaned up the next time it joins that host.
- Two mounts of one project on a device are two guests: ignored paths such as `node_modules` are separate in each, and a
  device can have 16 sessions with one host, or 4 with one cloud project.
- Cloud projects and relay hosting need an active paid plan, and the build cache and the shared files of cloud
  projects need the `cache` plan; without one, sign-in, `whoami` and machine management still work. Remote commands and
  shared files on LAN projects need no plan. Direct QUIC paths gather IPv4 candidates only.

## Docs

[How it works](docs/how-it-works.md) · [Configuration and commands](docs/configuration.md) · [Contributing](CONTRIBUTING.md) · [Security](SECURITY.md) · [Changelog](CHANGELOG.md)

<br>

<p align="center"><sub>MIT licensed &middot; &copy; 2026 Zak Noble-Clarke &middot; <a href="https://proj.sh">proj.sh</a> &middot; <a href="https://www.buymeacoffee.com/seggy116">Buy me a coffee</a></sub></p>
