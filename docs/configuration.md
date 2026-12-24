# Configuration

Reference for settings, files, protocols and checks. Commands and their flags are in [commands](commands.md).

## Config file

`config.toml` holds optional per-machine defaults. Manage it with [`proj config`](commands.md#maintenance).

| Platform | Path |
|---|---|
| macOS, Linux | `$XDG_CONFIG_HOME/proj/config.toml`, default `~/.config/proj/config.toml` (not Application Support) |
| Windows | `%APPDATA%\proj\config.toml` |
| With `PROJ_HOME` | `$PROJ_HOME/config/config.toml` |

Precedence: command-line flag, then `.proj`, then this file, then the built-in default. For `mount.allow_other` and
`network.all_interfaces`, `true` cannot be turned off by a flag.

### Server and cache

| Key | Type | Default | Effect |
|---|---|---|---|
| `server` | http(s) URL | `https://proj.sh` | Server for `proj login`, below `--url` and `PROJ_CLOUD_URL` |
| `cache.ram` | bool | `false` | Keep a RAM read cache in front of the disk cache |
| `cache.ram_max` | size | a quarter of available memory | RAM cache size; `--ram=SIZE` overrides |
| `cache.size` | size | see [cache size](#cache-size) | Disk blob cache limit; `--cache-size` overrides |

### Mount and network

| Key | Type | Default | Effect |
|---|---|---|---|
| `mount.macos_backend` | `auto`, `native`, `fskit` | `auto` | macOS mount backend, see below |
| `mount.allow_other` | bool | `false` | Same as `join --allow-other` |
| `network.all_interfaces` | bool | `false` | Same as `--all-interfaces` on `host` and `join` |

`native` is proj's own FSKit module and `fskit` is macFUSE's FSKit backend. `auto` uses `native` when the module is
installed, else `fskit`; the other values try only that one. The old value `kext` is read as `auto` with a warning.

### Relay, interface and updates

| Key | Type | Default | Effect |
|---|---|---|---|
| `relay.vouch` | `ask`, `auto` | `ask` | Relay host: how a sandbox vouched for by an editor or owner guest is approved |
| `ui.motion` | `full`, `reduced`, `off` | `full` | Terminal animation |
| `ui.theme` | `auto`, `dark`, `light` | `auto` | Terminal colours |
| `updates.check` | bool | `true` | `host` and `join` hint at a newer release, checked at most daily; installs nothing |

With `relay.vouch = "ask"` the host is prompted, without a code; `auto` approves at once. A sandbox created by the
host machine itself never asks. A vouch never exceeds the voucher's own level or changes an existing approval.

A machine holds at most 256 approvals, 32 of them through one guest's vouches. A host takes at most 4 vouches a minute
from one guest. Revoking a guest revokes every machine approved through its vouches.

### Build cache and frust

| Key | Type | Default | Effect |
|---|---|---|---|
| `build_cache.enabled` | bool | `false` | Turn on the [build cache](commands.md#build-cache) |
| `build_cache.tools` | list | detected from the directory | `sccache`, `ccache`, `go`, `gradle`, `maven`, `bazel`, `turbo`, `nx` |
| `build.prefer_frust` | bool | `true` | Use frust instead of plain cargo when it is installed |

`proj config set build_cache.tools go,nx` sets a list. A `.proj` file overrides all three.

### Cache size

Each joined host has a disk blob cache, deleted when the session ends.

- Default: 20% of free space on the cache volume, at most 10 GiB, measured at `join`. Leftover cached blobs count as
  free.
- A size is a number with an optional `K`, `M`, `G` or `T` (also `KB`, `KiB` and so on). All are binary multiples,
  case-insensitive, and decimals are allowed. The minimum is 256 MiB, for `cache.ram_max` too.
- Over the limit, the least recently used blobs are removed down to 95%. Open files are never removed.
- Blobs opened in the last 15 minutes go only when nothing else is left. Background warming stops at 90%.
- Files being written are staged on the same volume. Without reflinks (Linux) or APFS clones they are full copies,
  which `proj doctor` reports.

### Invalid files

An unknown key warns once and is kept when proj rewrites the file. An invalid value or syntax error exits with code 2
and names the file and the key or line. The file may be at most 64 KiB.

proj writes it atomically, mode 0600 in a 0700 directory, and writes through a symlink. `config set` drops comments.

## The .proj file

A `.proj` TOML file overrides build cache, frust and RAM cache settings for one directory.

```toml
[cache]
enabled = true
tools = ["sccache", "go"]
namespace = "web"
trimpath = false
ram = true
ram_max = "8G"

[build]
prefer_frust = false
```

| Key | Type | Default | Effect |
|---|---|---|---|
| `cache.enabled` | bool | `build_cache.enabled` | Turns the build cache on or off here. Setting `tools` or `namespace` does not turn it on |
| `cache.tools` | list | `build_cache.tools` | `sccache`, `ccache`, `go`, `gradle`, `maven`, `bazel`, `turbo`, `nx` |
| `cache.namespace` | string | directory name | Cache keys live under `<tool>/<namespace>/`; 1 to 64 letters, digits, `.`, `_`, `-` |
| `cache.trimpath` | bool | `true` | Add `-trimpath` to Go builds; `false` to debug with delve |
| `cache.ram` | bool | `[cache] ram` | RAM read cache for `proj join` run here |
| `cache.ram_max` | size string | `[cache] ram_max` | Its size, at least 256 MiB |
| `build.prefer_frust` | bool | `build.prefer_frust` | `false` runs plain cargo |

- proj reads `.proj` from the current directory only, not from parent directories.
- If `ram` or `ram_max` is set here, both `[cache]` values of the config file are ignored. `--ram` overrides both.
- An unknown table or key, a bad value or a file over 64 KiB is an error. `proj join` warns and ignores the file.
- A `.proj` file or folder also marks a project root for the console opened by plain `proj`.

## Environment variables

### Settings

| Variable | Effect |
|---|---|
| `PROJ_HOME` | Absolute path holding `config/`, `state/` and `cache/`; use it to keep identities apart on one machine |
| `PROJ_CLOUD_URL` | Server for `proj login`, below `--url`, above `server` |
| `PROJ_ENROLL_TOKEN` | Single-use enrollment key for `proj login`, instead of `--enroll-stdin` |
| `INSTABOX_API_KEY` | instabox key for [sandboxes](commands.md#sandboxes); overrides the stored key |
| `INSTABOX_API_URL` | instabox API address; plain http only for loopback |
| `FRUST_BYPASS` | Anything but empty or `0` runs cargo and the Rust tools without frust |
| `PROJ_WRAP` | `0` makes [session shell](commands.md#build-cache) functions run the real tool |
| `VISUAL`, `EDITOR` | Editor for `config edit` (default `vi`, `notepad` on Windows) and for opening files from the console |

### Terminal

| Variable | Effect |
|---|---|
| `NO_COLOR` | Non-empty turns colour off |
| `TERM` | `dumb` selects the [line protocol](#line-protocol); also sets colour depth |
| `COLORTERM` | `truecolor` or `24bit` enables 24-bit colour |
| `COLORFGBG` | Picks light or dark when `ui.theme` is `auto` |
| `LC_ALL`, `LC_CTYPE`, `LANG` | A non-UTF-8 locale switches to ASCII marks |
| `COLUMNS` | Output width when the terminal size is unknown |

### Read from your environment

| Variable | Effect |
|---|---|
| `HOME` | Base of the default directories on macOS and Linux; must be absolute |
| `XDG_CONFIG_HOME`, `XDG_STATE_HOME`, `XDG_CACHE_HOME` | Move the directories on Linux; absolute paths only |
| `XDG_CONFIG_HOME` | Also locates `config.toml` on macOS and git's global excludes file |
| `XDG_DOWNLOAD_DIR` | Linux downloads folder for `shared get --downloads` |
| `XDG_RUNTIME_DIR`, `TMPDIR` | Where the per-project sccache socket goes |
| `PATH` | Finds build tools, frust and `fusermount3` |
| `SHELL`, `ComSpec`, `ZDOTDIR` | Which shell `shell`, `env` and remote `--shell` use, and your zsh files |
| `CARGO_HOME`, `SCCACHE_BASEDIRS` | Path prefixes kept out of sccache keys |
| `GOFLAGS` | proj appends `-trimpath` |
| `SCCACHE_DIR`, `SCCACHE_CACHE_SIZE` | If neither is set, proj limits the local sccache cache to 10G (without frust) |
| `GH_TOKEN`, `GITHUB_TOKEN` | GitHub features in the Git view |
| `GH_HOST`, `GH_ENTERPRISE_TOKEN`, `GITHUB_ENTERPRISE_TOKEN` | GitHub Enterprise in the Git view |
| `GIT_SSH_COMMAND` | If unset, along with `core.sshCommand`, the Git view runs ssh in batch mode |
| `GIT_CONFIG_NOSYSTEM`, `GIT_CONFIG_SYSTEM`, `GIT_CONFIG_GLOBAL` | Which git config proj reads for excludes when `git` cannot run |

When a host runs `git`, it removes `GIT_DIR`, `GIT_WORK_TREE`, `GIT_INDEX_FILE` and other repository-selecting
variables.

### Set by proj, or used at build and install time

| Variable | Meaning |
|---|---|
| `PROJ_SHELL`, `PROJ_ROOT` | Set in session shells: `1` and the project directory |
| `PROJ_EXEC_JOB`, `PROJ_EXEC_CALLER` | Set in every remote job |
| `PROJ_BUILD_HOME` | Build time: default `PROJ_HOME` baked into the binary (absolute or `~/`); `proj update` will not replace it |
| `PROJ_INSTALL_DIR` | Install scripts: target directory, default `~/.local/bin` |
| `PROJ_VERSION` | Install scripts: release tag to install, default `latest` |
| `PROJ_NO_APP` | `install.sh`: `1` installs only the binary on macOS 27 and later |

## Files and directories

proj keeps three directories. With `PROJ_HOME` set they are `$PROJ_HOME/config`, `state` and `cache`.

| | macOS | Linux | Windows |
|---|---|---|---|
| config | `~/Library/Application Support/proj` | `~/.config/proj` | `%APPDATA%\proj` |
| state | `~/Library/Application Support/proj/state` | `~/.local/state/proj` | `%LOCALAPPDATA%\proj\state` |
| cache | `~/Library/Caches/proj` | `~/.cache/proj` | `%LOCALAPPDATA%\proj\cache` |

Directories are mode 0700 and private files 0600. proj refuses a directory or trust file that belongs to another user
or is open to group or others. Stop all sessions before deleting anything.

### Config

| Path | Holds | Delete? |
|---|---|---|
| `config.toml` | [Config file](#config-file) (`~/.config/proj` on macOS) | Yes, defaults apply |
| `identity` | This machine's secret keys | No. You must log in and pair again |
| `peers` | Trusted LAN peers | Only to pair again |
| `approved` | Machines approved here | Only to approve them again |
| `denied` | Denied keys | No. Deleting lifts every deny |
| `approvals.lock` | Lock for the two files above | Leave it |
| `shared-epochs` | Newest shared-file key seen per cloud project | No. It protects against rollback |
| `exec-policy.toml` | [Exec policy](#exec-policy) | Yes, exec goes back to `off` |
| `cloud.json` | Sign-in and cache tokens | Use `proj logout` |
| `instabox.key` | instabox API key | Use `proj sandbox key rm` |
| `identity.v2`, `peers.v2` | Old files set aside by an upgrade, never read | Yes |

### State

| Path | Holds | Delete? |
|---|---|---|
| `projects/<id>/` | Host index of one root, and `host.log` of a detached host (about 4 MiB) | Yes, the tree is rescanned |
| `hosts/<fpr>[-N]/` | Guest session data, including ignored-path files (`overlay/`, `overlay.noindex/` on a macOS guest) | Wiped with the session |
| `shared/<project>/` | Files you share on a LAN or relay project | No. The shared files are lost |
| `shared-tmp/`, `shared-spool/` | Temporary pulls and pending encrypted uploads | Yes |
| `cloud-pins/v3/` | Pinned cloud server keys and relay host keys | Only to trust again, see [trust](commands.md#trust-and-keys) |
| `links.json` | Directory to cloud project links | Yes, link again |
| `audit/exec.jsonl`, `audit/shared.jsonl` | Audit logs | Yes, the history is lost |
| `audit/jobs/` | Records of running jobs, used to clean up after a crash | Leave it |
| `cache-tools/` | Go build cache (2 GiB cap) and generated build tool config | Yes |
| `shell/` | Hook files of session shells | Yes |
| `run/` | Control sockets, one per session | No |
| `consoles.json`, `update-check`, `skills-notice`, `retain-stamp` | Recent consoles and reminder timestamps | Yes |

If a socket path is too long for the OS, proj uses `proj-<uid>` under the temporary directory instead of `run/`.

### Cache and skill files

| Path | Holds | Delete? |
|---|---|---|
| `cache/<fpr>[-N]/` | A joined session's file contents, `tmp/` and `lru.bin` | Wiped with the session |
| `<skill dir>/.proj-install.json` | Hashes of installed skill files, in `~/.claude/skills/proj` or `~/.agents/skills/proj` | Use `proj skills uninstall` |

### What proj deletes on its own

- A guest's `hosts/<fpr>/` and `cache/<fpr>/` are deleted when its session ends, **including ignored-path files such
  as build outputs**. After a crash, the next `join` to that host deletes them first and refuses to start if it cannot.
- If the mount cannot be released, nothing is deleted. Identity and trust files are never part of this wipe.
- Once a day, proj removes guest data untouched for 14 days and host indexes untouched for 90 days. Links to missing
  directories are dropped after 30 days.
- A node that starts removes shared stores of relay projects idle for 2 days and LAN projects idle for 30 days.

## Trust files

Files in the config directory that decide which machines are trusted. Commands, including how to trust a key without
pairing: [trust and keys](commands.md#trust-and-keys).

| File | Line or content |
|---|---|
| `identity` | 104 bytes: magic `projid3\0`, X25519 secret key, ML-KEM-768 seed; created on first use |
| `peers` | `<host\|guest> <key id> <public keys> <name> <time added>` |
| `approved` | `v3 <key id> <viewer\|editor> <public keys> <name> <time> <via> [in:<scope>] [until:<time>]` |
| `denied` | `v3 <key id> <time> <name>` |
| `shared-epochs` | `v1 #<project digest> <epoch> <time>` |

- The key id is a BLAKE3 hash over both public keys. `proj key show` prints its first 8 bytes as the fingerprint.
- `peers` skips empty and `#` lines, but proj rewrites the whole file, so comments are lost. A malformed line or
  duplicate key is refused.
- `via` is `sas` (code compared), `local` (approved on this machine) or `vouch:<key id>`.
- `in:` limits an approval to one cloud or relay project. Without it the approval counts for LAN only.
- `until:` expires a sandbox's approval. A running host renews it while the box is attached.
- A deny holds everywhere and beats any approval. Only `proj trust allow` lifts it.

### Old identities

A 32-byte identity from protocol 2 is renamed to `identity.v2` (and `peers` to `peers.v2`) and a new one is created.
Run `proj login` again and pair LAN machines again. If a different `identity.v2` or `peers.v2` already exists, proj
stops and leaves the files in place.

### After a server restore

If the proj server is restored from a backup that lost key epochs, machines that saw newer epochs refuse to share or
rotate. See [`proj shared reset-epoch`](commands.md#shared-files).

## Exec policy

`config/exec-policy.toml` decides what other machines may run on this one. Edit it with
[`proj exec policy`](commands.md#remote-commands). Without the file, the mode is `off`.

The file is private (0600; refused if others can read it) and read for every request.

```toml
version = 1
mode = "off"                  # off, ask, allow-list or allow-all
prompt_timeout = "120s"       # at most 1d
allow_root = false            # true lets a node running as root accept requests
cwd_any = false               # true allows a working directory outside the project

[limits]
jobs = 4
jobs_per_caller = 2
spawns_per_min = 10
wall = "12h"                  # at most 30d
ring = "8M"                   # output kept per job, at most 64M
cpu = ""                      # empty: no limit
mem = ""

[env]
pass = ["PATH", "HOME", "USER", "LOGNAME", "SHELL", "LANG", "LC_*", "TZ", "TMPDIR", "TERM"]
caller = []                   # names a caller may set with --env

[[caller]]
key = "<base64 key id>"
name = "laptop"
mode = "allow-list"           # overrides the default mode
allow = ["cargo build **", "git status"]
deny = ["cargo ** --config *"]
shell = ["make clean && make"]
```

### How a request is decided

A request is refused at the first of these that applies:

1. The caller's key is denied, or not approved on this machine.
2. On a relay or cloud project, the caller is not on the roster.
3. The caller's role is below editor (the lower of roster role and local approval).
4. An ephemeral or scoped machine has no `[[caller]]` entry.
5. This node runs as root and `allow_root` is false.
6. The mode is `off`.
7. The working directory is outside the project and `cwd_any` is false.
8. The request exceeds the limits.
9. A deny rule matches.

Otherwise `allow-all` runs it, `ask` prompts, and `allow-list` runs listed commands and prompts for the rest.

- A prompt nobody can answer is a refusal.
- Answering `A` remembers the exact command and moves an `ask` caller to `allow-list`. It is off when the card does
  not show the whole command.
- An unanswered prompt holds the caller off for a minute. Three rejected or unanswered prompts in ten minutes hold it
  off for an hour.

### Patterns

Patterns are split with POSIX quoting and matched one token per argument. `*` and `?` glob within one argument; a
lone `**` matches any number of arguments.

| Program token | Matches |
|---|---|
| `git` | A program named without a directory and found through this machine's `PATH` |
| `/usr/bin/git` | That canonical path, outside the project only; `*` does not cross `/` |
| `./scripts/test` | A program inside the project; bare and absolute patterns never match those |

- Symlinks are resolved and the canonical file is what runs. A program path with `..`, or one that does not resolve
  to a runnable file, is refused.
- Shells, `env`, `sudo`, `nice`, `timeout`, `xargs`, `watch`, `awk`, interpreters given code and similar wrappers
  match only fully literal patterns. `--shell` strings match only an exact `shell` entry.
- Deny rules and the built-in deny list apply in every mode, also inside known wrappers and shell strings. In
  `allow-all`, variables, `eval`, aliases, scripts and unknown wrappers get past them.
- **Allowing `cargo`, `npm`, `pip`, `make`, `python`, `node`, or `git` in a project that carries git config, is
  `allow-all` for anyone who can edit the project, including the server on a cloud project.**

### Job environment

A job starts with only the `env.pass` variables (on Windows also `SystemRoot`, `PATHEXT`, `TEMP`, `TMP`,
`USERPROFILE`, `COMSPEC`, `ProgramData`, `APPDATA`, `LOCALAPPDATA`) plus the caller's permitted ones. Every job gets
`LESSSECURE=1`. Jobs that run git also get a hardened git config with hooks, fsmonitor and submodule recursion off.

A caller can never set these, whatever `env.caller` says (case is ignored):

| Group | Names |
|---|---|
| Prefixes | `PROJ_`, `GIT_`, `LD_`, `DYLD_`, `AWS_`, `GITHUB_`, `NPM_CONFIG_`, `BASH_FUNC_`, `CARGO_BUILD_` |
| Secret-like | Containing `TOKEN`, `SECRET` or `PASSWORD`, or ending in `_KEY`; `SSH_AUTH_SOCK` |
| Shell and editor | `PATH`, `HOME`, `ZDOTDIR`, `XDG_CONFIG_HOME`, `XDG_CONFIG_DIRS`, `ENV`, `BASH_ENV`, `PROMPT_COMMAND`, `PS4`, `SHELLOPTS`, `BASHOPTS`, `PAGER`, `EDITOR`, `VISUAL` |
| Make | `MAKEFLAGS`, `MFLAGS`, `GNUMAKEFLAGS`, `MAKEFILES` |
| Rust | `RUSTC`, `RUSTDOC`, `RUSTC_WRAPPER`, `RUSTC_WORKSPACE_WRAPPER`, `RUSTFLAGS`, `RUSTDOCFLAGS`, `CARGO_HOME`, `CARGO_ENCODED_RUSTFLAGS`, `CARGO_ENCODED_RUSTDOCFLAGS`, `CARGO_TARGET_*_{RUNNER,LINKER,RUSTFLAGS,RUSTDOCFLAGS}` |
| Languages | `NODE_OPTIONS`, `NODE_PATH`, `PYTHONSTARTUP`, `PYTHONPATH`, `PYTHONHOME`, `PERL5OPT`, `PERL5LIB`, `PERLLIB`, `RUBYOPT`, `RUBYLIB`, `JAVA_TOOL_OPTIONS`, `_JAVA_OPTIONS`, `JDK_JAVA_OPTIONS` |
| Go | `GOFLAGS`, `GOROOT`, `GOPATH`, `GOPROXY`, `GOENV`, `GOTOOLCHAIN` |
| TLS and proxy | `OPENSSL_CONF`, `SSL_CERT_FILE`, `SSL_CERT_DIR`, `HTTP_PROXY`, `HTTPS_PROXY`, `ALL_PROXY`, `NO_PROXY` |

An `env.caller` glob that could match a named variable or prefix, such as `*` or `H*`, makes the file invalid.

### Audit log

Every decision is appended to `state/audit/exec.jsonl`: time, kind, side, machine, command, decision and reason.
Environment values are never logged. The file rotates at 8 MiB and ten files are kept. Revoking or denying a key
refuses new requests and ends its running jobs.

## Exit codes

| Code | Meaning |
|---|---|
| 0 | Success |
| 1 | Any other failure, such as a port in use, or `sync` with edits still waiting or refused |
| 2 | Usage: bad arguments, invalid config or `.proj` value, or several trusted hosts without `--host` |
| 3 | Environment: FUSE, WinFsp or mount point problem, not signed in, server unreachable, failed `doctor` check |
| 4 | Refused: trust, pairing, permissions or a required plan |
| 5 | No running session or host, or the target machine is offline or waiting for approval |
| 6 | Nothing matched: request, project, machine, job, file or link |
| 10 | `update --check` found a newer release |
| 124 | `jobs wait --timeout` passed first |
| 130 | Interrupted, or a second signal before shutdown finished |
| 255 | `exec` or `jobs wait` failed in proj itself, or the job ended with no code and no signal |

`exec` and `jobs wait` otherwise exit with the remote command's code, 128 plus its signal, or 127 if it never
started.

## Line protocol

With `--no-tui`, `TERM=dumb`, or no terminal on stdin or stdout, `host` and `join` print one record per line and read
commands from stdin. Use it for scripts, agents and CI.

A record is `kind key=value ...`. Spaces, `%`, `=` and any byte that is not visible ASCII are percent-escaped, so a
record always splits on spaces.

### Records

| Kind | Fields |
|---|---|
| `session` | `role`, `pid`, `version`, `detached`, and where they apply `log`, `project`, `root`, `listen`, `host`, `online`, `mount`, `mounted`, `room`, `serves`, `backend`, `inval` |
| `lifetime` | `ends=command`, `text`; printed once by a session that ends with its command |
| `mounted`, `unmounted` | `path` |
| `peer` | `id`, `name`, `fpr`, `state`; `sas`, `done` and `total`, or `since_ms` and `reason` by state. `state=gone` when it leaves |
| `pairing` | `peer`, `name`, `sas`, `expires_ms`, `reply`; a relay host adds `fpr`, `ask`, `role` and `from` or `by`. `state=closed` ends it |
| `exec_request` | `id`, `caller`, `fpr`, `role`, `argv`, `shell`, `cwd`, `pty`, `stdin`, `env`, `truncated`, `limits`, `expires_ms`, `reply`. `state=closed` ends it |
| `remote` | `jobs`, `incoming`, `outgoing` |
| `found` | `index`, `label`, `addr`, `fpr`, `paired` |
| `gitclaim` | Guests only: `state` (`free`, `held`, `busy`, `off`), `holder` when busy |
| `notice` | `ts` (Unix ms), `kind`, `path` (`holder` for git claim notices) |
| `stats` | `files`, `cached_bytes`, `cache_cap`, `fetches`, `commits`, `merged`, `refused`, `tx`, `rx`, `inject_backlog`, `skew_ms` |
| `hint`, `help`, `error` | `text` |
| `signal` | `number`, `action` (`quit` or `exit`) |

- Peer `state` is `waiting`, `discovering`, `handshaking`, `pairing`, `syncing`, `live` or `disconnected`.
- `exec_request` `argv` is a JSON array, or the shell string when `shell=1`. `truncated=1` requests can be allowed
  but not remembered.
- A code compare with another machine of the project is a `pairing` record with `ask=peer`. Its `dir` is `in` or
  `out`.

### Commands

One command per line, at most 4,096 bytes.

| Command | Action |
|---|---|
| `accept [ID] [viewer\|editor]` | Host: accept a pairing; a role applies to relay and `ask=peer` approvals |
| `reject [ID]` | Host: reject. A relay host will not prompt again for 10 minutes, doubling; the third reject denies |
| `deny [ID]` | Relay host: deny until `proj trust allow` |
| `confirm yes\|no`, `yes`, `no` | Guest, or `ask=peer`: confirm or decline the code |
| `exec allow N [remember]` | Run the request; `remember` keeps that exact command |
| `exec deny N [forever]` | Refuse; `forever` denies the caller's key |
| `join N` | Guest: join `found index=N` |
| `revoke ID` | Host: revoke a guest by peer id |
| `release` | Guest: give up the git claim |
| `online`, `offline` | LAN host: add or remove the relay front; LAN guests stay connected |
| `status` | Print a full report |
| `help` | List commands |
| `quit`, `exit` | Shut down cleanly |

A session whose stdout is closed stops printing and keeps running.

### Status report

`status` prints `session`, then `peer` (with `rtt_us`, and `tx`, `rx`, `pending` where known), `pairing`, `host`
(as `found`), `stats`, `guest`, `gitclaim`, `exec_request`, `verify`, `remote`, the last 20 `notice` and every
`hint`, as each applies.

`guest` has `hits`, `misses`, `inflight`, `prefetch_done`, `prefetch_total`, `passthrough`, `ram_cap`, `ram_bytes`,
`ram_hits`, `ram_misses` and `ram_evictions`. `verify` is one open `ask=peer` prompt.

`proj status --json` gives the same records as one object per session, with arrays `peers`, `hosts`, `notices`,
`hints`, `exec_requests` and `verifys`. See [JSON output](commands.md#output-and-scripting).

## Terminal interface

`proj` on a terminal opens a full-screen console: the project you are in, else Home. `host` and `join` open it on
Sync, and `proj dash` on Home. Without a terminal, plain `proj` is a usage error.

The Help view (`8`) lists every key.

### Global keys

| Key | Action |
|---|---|
| `1` to `8` | Home or Overview, Sync, Git, Builds, Machines, Jobs, Account, Help |
| `[`, `]` | Previous or next view |
| `?` | Help for the current view |
| `r` | Refresh (some views give it another use) |
| `q`, `Ctrl-C` | Quit; press again to force while a session is stopping |
| `Ctrl-L` | Redraw |
| `Esc`, `Backspace` | Close or clear, then go back one level |

Pasted text and held keys never accept, reject, confirm, revoke or quit. Hold shift to select text where the mouse is
on.

### Home and Overview

| Key | Action |
|---|---|
| `Tab`, arrows | Move between sections |
| `Enter` | Open the selected item or accept the invite |
| `n`, `/`, `f` | Home: new project, filter, link this folder to a project |
| `a`, `l`, `w` | Home: accept invite, sign in, open the web dashboard |
| `c` / `M` | Home: host the selected relay project here, or mount it |
| `c` / `m` | Overview: host this folder on proj Cloud, or mount |
| `e` / `D` | Home: rename or revoke the machine whose card is open |

### Sync

| Key | Action |
|---|---|
| `h` / `j` | Nothing syncing: host this folder, or join a host |
| `c` / `m` | Host on proj Cloud, or mount from it |
| `a` / `v` / `r` / `d` | Host: accept, approve as viewer, reject, deny for good (relay) |
| `y` / `n` | Guest: codes match or differ |
| `x` | Host: revoke a guest |
| `o` | Host: relay front on or off; also opens a background session's project |
| `g` | Guest: release the git claim |
| `s` | Stop this console's session |
| `/`, `l`, `p`, `f` | Filter by text, level or peer; follow or pause |
| `j` `k`, `PgUp` `PgDn`, `Home` `End` | Move in the ledger |
| `Enter`, `i` | Open a diff, peer or host; session details |

### Git

| Key | Action |
|---|---|
| `S` `L` `B` `T` `#` | Status, log, branches, stash, pull requests |
| `I` `W` `E` `V` | Issues, workflow runs, releases, review threads |
| `<` `>`, `Tab`, `j` `k` `Enter` | Move between sub views and panes; open |
| `Space`, `a` `A` | Stage or unstage; stage all, unstage all |
| `n` `N`, `v` | Next or previous hunk; select lines |
| `d` | Discard file or hunk (asks first) |
| `c` `C`, `p` `P` `F`, `x` | Commit, amend; pull, push, fetch; cancel |
| `g` | Release the git claim |
| `n`, `D`, `m` `b`, `R` `u`, `/` | Branches: new, delete, merge, rebase, rename, upstream, filter |
| `n` `a` `o`, `D` | Stash: save, apply, pop, drop |
| `o` `m` `v` `O`, `f`, `i` `t` | Pull requests: checkout, merge, review, browser; filter; linked issues, threads |
| `n` `c` `X` `a` `l` `f` | Issues: new, comment, close or reopen, assign yourself, labels, filter |
| `w` `R` `e` `X` `l`, `/` `n` `N` | Runs: watch, re-run all or failed, cancel, failed log; search |
| `n` | Releases: create from HEAD |
| `c` `u` `a` `v` | Review: reply, resolve, apply suggestion, submit |
| `O` `y` | Open in browser, copy link |

### Builds

| Key | Action |
|---|---|
| `Enter`, `R` | Run the task, rerun it |
| `x` | Cancel: interrupt, then terminate, then kill |
| `l`, `f`, `e` | Widen the log, follow it, jump to the first error |
| `o` | Open the problem in an editor, or copy `file:line` |
| `/`, `n` `N` | Filter or search, next match |
| `Tab`, `C` | Tasks or problems; cache card |
| `D`, `r` | Discover Gradle and Bazel targets; detect again |

### Machines and Jobs

| Key | Action |
|---|---|
| Arrows, `Tab`, `Enter` | Choose and move; `Enter` opens Jobs from Machines |
| `m`, `n`, `S`, `x`, `r` | Machines: set mode, allow a pattern, allow a shell string, remove a rule, reload |
| `i`, `E` | Jobs: send input, close input |
| `s`, `x` | Jobs: send a signal, kill |
| `D`, `r` | Jobs: forget an ended job, reread output |

### Account

| Key | Action |
|---|---|
| Arrows, `Tab`, `Enter` | Choose a page; open a project or accept an invite |
| `s`, `c` / `m` | Share the project; host or mount it |
| `n` / `N` | New cloud or relay project |
| `e`, `D` | Rename a machine; revoke a machine, member or token |
| `p` / `P` | Purge one build cache namespace, or all |
| `O`, `L` | Pricing page, sign in |

## Doctor checks

`proj doctor` prints `pass`, `info`, `warn` or `fail` per check, with a fix. It exits with 3 if any check fails. Its
flags are in [maintenance](commands.md#maintenance).

### Mounting

| Check | Platform | What it means | Fix |
|---|---|---|---|
| `/dev/fuse` | Linux | Not readable and writable | `sudo modprobe fuse`, or enable FUSE for the VM or container |
| `fusermount3` | Linux | Missing or not setuid root | Install `fuse3` |
| `kernel` | Linux | Older than 5.15; 6.9 adds passthrough | Upgrade the kernel |
| `CAP_SYS_ADMIN` | Linux | Absent: no kernel passthrough | Run `join` as root, or keep build output outside the mount |
| `fuse.conf` | Linux | `--allow-other` needs `user_allow_other` | Add it to `/etc/fuse.conf` |
| `proj FSKit module` | macOS | `ProjFS` missing or not enabled | Enable "proj" under File System Extensions (below) |
| `macFUSE` | macOS | Missing or older than 5.5, when needed | Install from <https://macfuse.github.io> |
| `libfuse3` | macOS | macFUSE's library does not load | Follow the message |
| `FSKit module` | macOS | macFUSE's extension is off | Enable it under File System Extensions |
| `macOS` | macOS | Below 15.4, needed for macFUSE FSKit | Upgrade macOS |
| `mount point` | all | `--mount` path is not an empty directory you own, or is a stale mount | Choose another or unmount |
| `stale mounts` | Linux, macOS | A proj mount lost its process | Run the printed unmount command |
| `base mounts` | Windows | Lists running mount bases and their projects | None |
| `winfsp` | Windows | WinFsp does not load | `winget install WinFsp.WinFsp` |

File System Extensions is under System Settings > General > Login Items & Extensions. The macFUSE checks have not
been run against a real macFUSE install.

### Storage and host

| Check | Platform | What it means | Fix |
|---|---|---|---|
| `project volume` | macOS, Windows | Network volume, where changes are missed; or case-insensitive | Host from a local disk |
| `symlinks` | Windows | Guest symlinks are refused on this host | Turn on Developer Mode |
| `long paths` | Windows | Paths over 260 characters may fail | Set `LongPathsEnabled` |
| `cache space` | all | Under 2 GiB free; shows the default cache limit | Free space or pass `--cache-size` |
| `reflink`, `clonefile` | Linux, macOS | Whether staging files are copies | None |
| `max_user_watches` | Linux | Below 524,288, which a host may exhaust | Raise the sysctl |
| `clock skew` | all | Host and guest differ by 1 s or more | Enable NTP on both |

### Tools and proj

| Check | What it means | Fix |
|---|---|---|
| `git` | Without it, a host skips tracked files under ignored paths | Install git |
| `git remotes` | A remote URL holds a password or token | `git remote set-url`, use a credential helper |
| `github` | `gh` missing or signed out | `gh auth login`, or set `GH_TOKEN` |
| `build cache` | Off, or a detected tool is not installed | Install the tool or limit `tools` |
| `trust files` | Trust files are not private | Run the printed command |
| `account key` | Server holds an old key for this host | `proj login` |
| `config file` | Does not parse, or has unknown keys | `proj config edit` |
| `server` | Which server URL is used; fails if invalid | `proj config set server URL` |
| `macOS backend` | Which backend is allowed (macOS) | None |
| `agent skill` | Missing or outdated | `proj skills install` |
| `frust` | Whether frust is installed and preferred | None |

## Network

| Traffic | Protocol and port | Direction |
|---|---|---|
| LAN sync | TCP 47474 (`host --listen`) | Guest connects to host |
| Discovery | mDNS, `_proj._tcp.local.` (UDP 5353) | Multicast on the local network |
| Direct paths between machines | QUIC over UDP, random port | Both; optional, else traffic is forwarded |
| proj Cloud | The server URL (HTTPS by default) | Outbound |
| `proj update` | HTTPS to `github.com` | Outbound |

On a firewalled host, allow TCP 47474 in, and UDP 5353 for discovery. Without mDNS, use `host --no-mdns` and
`join --connect HOST:PORT`. Relay projects ask STUN servers, named by proj Cloud, for their public address.

### mDNS advertisement

The instance is `<project>-<first 8 fingerprint digits>` on `proj-<fingerprint>.local.`.

| TXT field | Value |
|---|---|
| `p` | Project name |
| `v` | Protocol version, currently 3 |
| `k` | Host fingerprint, 16 hex digits |
| `m` | Host machine name |

Guests ignore other protocol versions and use at most 8 addresses, IPv4 first. Link-local IPv6 is skipped.

By default proj skips point-to-point interfaces and names starting with `utun`, `tun`, `tap`, `wg`, `ppp`, `ipsec`,
`tailscale`, `zt`, `gif`, `stf`, `awdl` or `llw`. `--all-interfaces` includes them.

Remote commands between machines use peer protocol 2; both ends must match, so run `proj update` on both.
