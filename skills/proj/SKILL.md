---
name: proj
description: Use when a task involves the `proj` command line tool or a project that is synced, mounted or shared with it - hosting or joining a project between machines (`proj host`, `proj join`), proj Cloud (`proj login`, `cloud push`, `join --cloud`, `share`), cached builds with `proj run` or `proj env`, scripting proj through `--no-tui`, directory links, `proj doctor` problems, or the proj config file. Not for generic file sync or rsync questions.
---

# proj

proj keeps a project directory in sync between machines. A host (macOS or Linux) serves the project; a guest (Linux, or macOS with proj's FSKit module or macFUSE 5.5 or later) mounts it with FUSE and sees the files at once. The host directory is the source of truth. Guests read and write synced files through the mount; `.git` is read-only on a LAN guest, and files that `.gitignore` excludes stay on the machine that has them.

proj Cloud adds hosted projects, relay hosting, sharing by email and a remote build cache. Every cloud feature needs `proj login` and a paid plan. Free LAN `host` and `join` never contact the cloud.

Run `proj --help` and `proj <command> --help` for the authoritative flags. This skill lists what an agent needs most.

## Safety rules

- Never print, log or commit tokens. `cloud.json` in the proj config directory holds the account and build cache tokens; do not `cat` it. `proj cache token create NAME` prints a token once: treat the output as a secret and do not echo it back.
- Never run `proj cloud delete`, `proj machines revoke`, `proj forget`, `proj logout` or `proj unshare` unless the user asked for that exact action. `cloud delete` removes every stored file; pass `-y` only when the user said so.
- Pairing is a trust decision. Do not `accept` or `confirm yes` a pairing request unless the user has compared the code (`sas`) on both machines.
- `proj update` replaces the running binary. Use `proj update --check` to look; install only when asked.
- Do not edit files on a guest mount that the host user is also editing without telling them; conflicting edits are merged or refused, not overwritten.

## Host and join on a LAN

```sh
proj host [PATH]                  # serve PATH (default: current directory)
proj join [MOUNTPOINT]            # discover hosts over mDNS and mount
proj join MOUNTPOINT --connect HOST:47474   # skip discovery (VPN, mDNS blocked)
```

Useful flags: `host --no-pair` (only already trusted guests), `host --no-mdns`, `host --listen ADDR`, `join --host NAME` (pick a host by name, project or fingerprint prefix), `join --repair` (pair again after a key change), `join --cache-size 4G`, `join --ram[=SIZE]` (RAM read cache), `--all-interfaces`, `join --allow-other`.

The first connection pairs the machines: both show the same short code; the host accepts and the guest confirms. After that they recognise each other by key. To pair without a prompt (CI), run `proj key show` on each machine, then `proj trust add KEY --role host` on the guest and `proj trust add KEY --role guest` on the host. `proj trust list` and `proj forget SELECTOR` manage peers. `proj status [--json]` describes running sessions on this machine.

## Scripting with --no-tui

Without a terminal on stdin and stdout, or with `--no-tui`, `host` and `join` print one record per line on stdout and read commands from stdin. Always use this mode from an agent: an interactive screen cannot be driven.

```sh
proj --no-tui host . < commands.fifo
```

Records are `kind key=value ...`. Values are percent-escaped, so split a line on spaces and decode `%XX` in values. Diagnostics go to stderr. Records you will meet: `session`, `mounted`, `unmounted`, `peer`, `pairing`, `found`, `notice`, `stats`, `gitclaim`, `hint`, `signal`, `error`, `help`. Commands (one per line, at most 4096 bytes): `accept [ID]`, `reject [ID]`, `confirm yes|no`, `join N`, `revoke ID`, `release`, `status`, `help`, `quit`.

A host that gets a guest prints `pairing peer=ID name=... sas=... reply=accept|reject`; wait for the user to confirm the code before replying. A guest listing hosts prints `found index=N ...`; choose with `join N` or skip discovery with `--connect`. See `references/line-protocol.md` for every field.

## Exit codes

0 ok, 1 failure, 2 usage (bad arguments, invalid config), 3 environment (FUSE, mount point, missing macFUSE, unsupported platform, not signed in, failed doctor check), 4 trust or pairing refused (also plan required or permission denied), 5 no running session (`status`), 6 nothing matched (`forget`, `trust list`, `unlink`, unknown project), 10 update available (`update --check`), 130 interrupted. `proj run CMD` exits with the exit code of CMD (127 when CMD is not found).

## proj Cloud

```sh
proj login [--url URL]            # device sign-in; prints a code and a link
proj whoami                       # account, plan, usage
proj projects                     # owned and shared projects
proj cloud push NAME [PATH]       # create or update a cloud project from a tree
proj join --cloud PROJECT [MOUNTPOINT]    # mount a project (id, name or owner/name)
proj cloud create NAME [--relay]  # empty cloud project, or a relay project
proj host --cloud [NAME] [PATH]   # host PATH as a relay project from this machine
proj share PROJECT [EMAIL] [--role viewer|editor]   # list or add members
proj unshare PROJECT EMAIL
proj machines [revoke ID]         # this account's machines
proj dash                         # dashboard; prints JSON with --no-tui
proj logout
```

A viewer's mount is read-only. `cloud push` honours `.gitignore` like a host and never overwrites existing files with other content.

The cloud URL comes from `--url`, then `PROJ_CLOUD_URL`, then the `server` key of the config file, then `https://proj.sh`. For a local server use `proj config set server http://localhost:3000`. If `proj login` says the server has no sign-in endpoint, the URL is wrong; the message names the URL and where it came from.

### Git claim

A cloud project hosted with a git claim lets one session at a time write to `.git`. A guest sees `gitclaim state=free|held|busy` (`off` when the host has no claim; every LAN host). While another session holds it, writes to `.git` are refused and a `notice` record with `kind=git%20busy holder=NAME` appears. The session that holds it can hand it over with the `release` command; `notice` kinds `git held`, `git free`, `git claim` and `git release` report the changes. Read-only git commands (`git log`, `git status`, `git diff`) always work on a guest.

## Build cache: proj run and proj env

With the cloud `cache` plan, build tools can share a remote cache. proj wires it in through environment variables only; nothing tracked is edited.

```sh
proj run cargo build --release    # run any command with the cache wired in
proj shell                        # a shell with the cache wired in
eval "$(proj env)"                # exports for bash or zsh; `proj env --shell fish | source`
```

Tools are detected from marker files in the current directory: Cargo.toml (sccache), CMake or Makefile C sources (sccache or ccache), go.mod (Go), Gradle, Maven, Bazel, turbo.json, nx.json. Without a plan, when signed out, or when a tool is not installed, the command runs plainly after one notice on stderr. An optional `.proj` TOML file in the project root overrides detection:

```toml
[cache]
enabled = true
tools = ["sccache", "go"]
namespace = "web"
ram = true
ram_max = "8G"
```

## Directory links

`proj cloud push`, `proj host --cloud` and `proj join --cloud` record, per machine, which cloud project a directory belongs to. `proj link PROJECT [PATH]` records one by hand, `proj unlink [PATH]` removes it, and `proj links` lists them (`--json` for scripts). A subdirectory belongs to its nearest linked ancestor.

## Config

The central config file is `~/.config/proj/config.toml` (`$XDG_CONFIG_HOME/proj/config.toml`; under `$PROJ_HOME/config/` when `PROJ_HOME` is set). Precedence: command-line flag, then the project's `.proj`, then this file, then the built-in default.

```sh
proj config path | list | get KEY | set KEY VALUE | unset KEY | edit
```

Keys: `server`, `cache.ram`, `cache.ram_max`, `cache.size`, `mount.macos_backend` (auto, native, fskit), `mount.allow_other`, `network.all_interfaces`, `ui.motion` (full, reduced, off), `ui.theme` (auto, dark, light), `updates.check`, `build_cache.enabled`, `build_cache.tools`. `proj config list` shows each effective value and whether it comes from env, `.proj`, config or the default. Invalid values exit with code 2 and name the file and the key; unknown keys only warn.

## Diagnosing problems

Run `proj doctor` (add `--mount PATH` for a mount point, `--json` for scripts). Each check is pass, info, warn or fail with a suggested fix; any fail exits 3. It also reports the config file and its parse errors, the cloud URL in effect, the macOS backend in effect and whether this skill is installed. Typical fixes: install `fuse3` on Linux, on macOS enable proj's own FSKit module (Proj.app, macOS 27 or later) or install macFUSE 5.5 or later, free disk space for the cache, correct clock skew.

`proj skills install` installs this skill for Claude Code (`~/.claude/skills/proj`) and Codex or other agents (`~/.agents/skills/proj`); `proj skills path` prints the locations.
