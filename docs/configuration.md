# Configuration

Behaviour is set by command-line flags, an optional [central config file](#central-config-file), a project's `.proj` file, a few environment variables and the trust files. This page lists all of them. See [how it works](how-it-works.md) for the design behind them.

## Install

`install.sh` in the repository downloads the latest release for the current machine, checks it against its `.sha256` file and installs the `proj` binary.

On macOS 27 and later it installs the native app instead: it downloads `Proj-macos.zip`, checks its `.sha256`, requires a valid Developer ID signature from team `H2X57PJPJ6` and a bundled `Contents/Helpers/proj` of the same version, and replaces `~/Applications/Proj.app`. It registers the app and its File System Extension, and links `proj` in the install directory to the bundled binary. Enable "proj" under System Settings > General > Login Items & Extensions > File System Extensions once. `PROJ_NO_APP=1` installs the bare binary there instead.

| Platform | Release target |
|---|---|
| macOS, Apple silicon or Intel | `aarch64-apple-darwin`, `x86_64-apple-darwin` |
| Linux, arm64 or x86_64 | `aarch64-unknown-linux-musl`, `x86_64-unknown-linux-musl` (static) |

| Variable | Default | Meaning |
|---|---|---|
| `PROJ_INSTALL_DIR` | `~/.local/bin` | Where the binary goes |
| `PROJ_VERSION` | `latest` | A release tag to install instead, with or without the leading `v` |

On Linux the script also checks for `fusermount3` and prints the package to install. Building from source needs Rust 1.89 or later: `cargo install --path .` in a checkout.

A macOS guest (experimental) on macOS 27 or later mounts through proj's own FSKit module, `ProjFS`, which ships inside `Proj.app` (the install script installs the app in `~/Applications`); enable it once in System Settings > General > Login Items & Extensions > File System Extensions. It needs no macFUSE. Otherwise the guest needs macFUSE 5.5 or later from https://macfuse.github.io, which the install script does not install: enable its FSKit extension in the same pane (macOS 15.4 or later). proj mounts on macOS only through FSKit. A Mac that only runs `proj host` needs none of this.

Run `proj doctor` afterwards on each machine.

## Commands

```
proj [--no-tui] <command> [options]
```

`--no-tui` is accepted by every command. `--help` and `--version` work as usual.

### Output of one-shot commands

Commands that run and exit (`login`, `whoami`, `machines`, `projects`, `cloud`, `share`, `cache token`, `config`, `skills`, `link`, `links`, `doctor`, `trust`, `key`, `status`, `update`, and error messages) print in one of three forms.

- **Styled**, for a person: when stdout is a terminal and none of `--no-tui`, `--json`, a non-empty `NO_COLOR` or `TERM=dumb` applies. Results appear as framed cards, aligned tables, bars and a one-line status with a glyph (`✓` done, `▲` warning, `✗` failure, `●` note). The palette follows `ui.theme` (`auto` reads `COLORFGBG`) and the colour depth follows `COLORTERM` and `TERM`, as in the terminal interface. Columns are sized to their content and shortened with an ellipsis to the terminal width, dropping the least important columns on narrow terminals; text wraps between words only. A terminal whose locale (`LC_ALL`, `LC_CTYPE`, `LANG`) is not UTF-8 gets an ASCII set of the same marks.
- **Plain**, for scripts and pipes: exactly the lines described in this document, unchanged. Errors are `proj: MESSAGE` on stderr.
- **JSON**, with the global `--json` flag: the data and nothing else on stdout. Supported by `whoami`, `machines`, `projects`, `cache token` (the list), `config list`, `links`, `doctor`, `status`, `bench` and `update`; any other command exits with code 2. `whoami` prints an object (`name`, `email`, `server`, `plan`, `usage`); `machines`, `projects` and `cache token` print arrays of the objects the server returns, with `current` added for machines. `--json` may come before or after the command.

While a command waits (signing in, creating or deleting a project, scanning and uploading a tree, looking up a release, running the checks of `doctor`), a spinner or a progress bar redraws one line of stderr in place, and only when stderr is a terminal. `cloud push` shows a bar with entries, bytes, rate and time left. Ctrl-C wipes the line, restores the cursor and exits with the usual code (130 for SIGINT). `ui.motion = "reduced"` slows the spinner; `ui.motion = "off"` prints one static `working...` style line instead of animating.

`login` shows the device code in a card that keeps the URL and the code whole, and `cache token create` shows the token once in a highlighted box; neither is ever cut to fit the terminal. `update` without `--check` hands over to the installer, which prints its own progress lines.

### `proj host [PATH]`

Serves the project at `PATH` (default: the current directory) to guests. Runs on macOS or Linux.

| Flag | Default | Meaning |
|---|---|---|
| `--listen ADDR` | `0.0.0.0:47474` | TCP address to listen on. Port 0 picks a free port, which is then advertised over mDNS |
| `--no-pair` | off | Refuse new pairings; only guests already in the trust file can connect |
| `--no-mdns` | off | Do not advertise over mDNS; guests must use `join --connect` |
| `--all-interfaces` | off | Advertise on VPN and point-to-point interfaces too |
| `--cloud [NAME]` | off | Host as a proj Cloud relay project instead of on the LAN; see [cloud commands](#cloud-commands). Cannot be combined with the four flags above |

The host checks that the listen address is free before it scans the project. The project name shown to guests is the root directory's name.

### `proj join [MOUNTPOINT]`

Connects to a host and mounts its project with FUSE. Runs on Linux, and experimentally on macOS; on other systems it exits with code 3. On macOS, `join` mounts through proj's own FSKit module when `Proj.app` with the module is installed (macOS 27 or later), and through macFUSE's FSKit backend only when it is not, so macFUSE is never loaded while the module is installed (`mount.macos_backend` in the [config file](#central-config-file) can force one). With no module and no usable macFUSE `libfuse3`, it exits with code 3 and a message that says what to install. The native module has been verified on real mounts on macOS 27.2; the macFUSE paths have not been verified against a real mount. See [the macOS guest](how-it-works.md#the-macos-guest-experimental).

`MOUNTPOINT` must be an empty directory owned by you, or not exist yet (it is then created). On macOS a `.DS_Store` that is the only entry is removed first. Without `MOUNTPOINT`, proj mounts at `./<project>` in the current directory once a host is chosen. A stale proj mount left at that path is unmounted first.

| Flag | Default | Meaning |
|---|---|---|
| `--connect HOST:PORT` | discover over mDNS | Connect to this address. The port defaults to 47474; IPv6 addresses go in brackets; a host name resolves to its first IPv4 address when it has one. Requires `MOUNTPOINT` |
| `--host NAME` | none | Pick the host by name, project name or fingerprint prefix. With `--connect`, picks which trusted host key to expect |
| `--repair` | off | Pair again even if the host is trusted, after a host key change or a failed resume |
| `--allow-other` | off | Let other users access the mount; on Linux needs `user_allow_other` in `/etc/fuse.conf` unless run as root |
| `--cache-size SIZE` | smaller of 10 GiB and 20% of free space | Blob cache limit, for example `4G` or `512M`. See [cache size](#cache-size) |
| `--name NAME` | this machine's short hostname | Name shown to the host and stored in its trust file. At most 64 characters, no control characters or `/` |
| `--all-interfaces` | off | Discover hosts on VPN and point-to-point interfaces too |
| `--ram[=SIZE]` | off | Keep a RAM read cache in front of the disk blob cache. Without a size, a quarter of available memory; `--ram=4G` sets it. Overrides `.proj` and the config file |
| `--cloud PROJECT` | off | Join a proj Cloud project by id, name or `owner/name` instead of a LAN host; see [cloud commands](#cloud-commands). Cannot be combined with `--connect`, `--host`, `--repair` or `--all-interfaces` |

Which host is used:

- With `--connect` and no trusted host, proj pairs. With exactly one trusted host, it resumes with that key. With several, `--host` must say which.
- Without `--connect`, proj browses mDNS. It connects on its own when `--host` matches an advertised host, or when exactly one host is trusted and that host appears. Otherwise you choose from the list.

### `proj forget SELECTOR`

Removes a paired peer from the trust file. `SELECTOR` is a peer name, a fingerprint prefix of at least 4 hex digits, or the full key. Every matching entry is removed.

A running `proj host` on this machine closes the live session of each forgotten guest at once. On a guest, forgetting the host of a running `proj join` closes that session at once: it unmounts and exits with code 4.

Prints `forgot <role> <name> <fingerprint>` per entry. Exits with 6 when nothing matched.

### `proj trust add KEY --role ROLE`

Trusts a key copied from `proj key show` on the other machine, without the interactive pairing code.

| Argument | Meaning |
|---|---|
| `KEY` | The 44-character public key |
| `--role host\|guest` | Required. What the other machine is: `host` when run on a guest, `guest` when run on a host |
| `--name NAME` | Name to remember the peer by. Default: `<role>-<first 8 hex digits of its fingerprint>` |

Adding a key that is already trusted replaces its entry. proj refuses this machine's own key.

### `proj trust list`

Prints one line per trusted peer: role, fingerprint, name. Exits with 6 when there are none.

### `proj key show [--fingerprint]`

Prints this machine's public key (44 characters of base64), creating the identity if it does not exist yet. `--fingerprint` prints the 16-hex-digit fingerprint instead: the first 8 bytes of the key's BLAKE3 hash.

### `proj doctor`

Checks the environment and prints a fix for each problem. See [doctor checks](#doctor-checks).

| Flag | Meaning |
|---|---|
| `--mount PATH` | Also check this mount point |
| `--allow-other` | Check the requirements of `join --allow-other` |
| `--json` | Print an array of `{"check", "level", "detail", "fix"}` objects |

Exits with 3 if any check fails.

### `proj status [--json]`

Shows every proj session running on this machine under the same user and `PROJ_HOME`, by asking each one over its control socket. `--json` prints an array with one object per session. Exits with 5 when no session is running.

### `proj update [--check] [--version VERSION] [--json]`

When the running binary resolves (through symlinks) to `<name>.app/Contents/Helpers/proj`, `update` replaces the whole app from `Proj-macos.zip` with the same checks as `install.sh` (checksum, `codesign --verify --deep --strict`, team `H2X57PJPJ6`, helper version), swaps the `.app` directory in place and registers it again. A bare binary on macOS 27 or later keeps updating the bare binary, and `--check` mentions the app. The rest of this section describes the bare binary.

`--json` prints one object on stdout. With `--check`: `{"current", "latest", "available", "target", "path"}`, still exiting with 10 when an update is available. Without it, the result: `{"updated", "from", "to", "target", "path"}`. `target` is `app` or `cli` and `path` is the `.app` directory or the binary. Progress lines go to stderr.

Installs the latest release over the running binary, with the trust model of `install.sh`: HTTPS from `github.com/CoreTools-Org/proj` releases only, the archive checked against its published `.sha256` file before anything is unpacked, and exactly `LICENSE`, `README.md` and `proj` in the archive. It uses the system `curl` and `tar`, picks the same release target as the install script, and refuses to run when neither is on `PATH`.

The latest release is the tag that `https://github.com/CoreTools-Org/proj/releases/latest` redirects to, and the archive is then fetched from that tag. The new binary is written beside the running one, run once with `--version` to confirm it reports the expected version, and renamed into place, so a failed update never leaves a partial binary. Running `host` and `join` sessions are not touched; restart them to use the new version.

| Flag | Meaning |
|---|---|
| `--check` | Print the current and latest versions and install nothing. Exits with 10 when an update is available, 0 when up to date |
| `--version VERSION` | Install this release instead of the latest, with or without the leading `v`; only letters, digits, `.`, `+` and `-` are accepted. An older version is installed as a deliberate downgrade |

Without `--version`, `update` does nothing when the running version is already the latest or newer. It leaves a binary in a directory you cannot write, or one that a package manager owns (Homebrew, Nix, `/usr/bin`), alone and exits with 3, naming the install script or the package manager to use. It never runs `sudo`.

### `proj config`

Reads and changes the [central config file](#central-config-file).

| Command | What it does |
|---|---|
| `proj config path` | Prints the file's path |
| `proj config get KEY` | Prints the value in the file, or the built-in default when the key is unset |
| `proj config set KEY VALUE` | Validates the value and stores it. Unknown keys and invalid values are errors and change nothing. A rewrite drops comments |
| `proj config unset KEY` | Removes the key |
| `proj config list [--json]` | Every key with its effective value and the layer it comes from: `env`, `.proj` (read from the current directory), `config` or `default`. Command-line flags are not visible here, they override all of these |
| `proj config edit` | Opens the file in `$VISUAL` or `$EDITOR` (default `vi`), creating a commented template first, then validates it. An invalid file exits with 2 and is left as saved |

### `proj skills`

Installs the proj skill, a short guide that teaches AI coding agents what proj is and how to drive it (host and join, cloud, `proj run`, the `--no-tui` line protocol, exit codes, doctor, config, safety notes). The text is part of the binary.

| Command | What it does |
|---|---|
| `proj skills install [--claude] [--codex] [--all] [--force]` | Writes `SKILL.md` and `references/line-protocol.md`. `--claude` targets `~/.claude/skills/proj`, `--codex` targets `~/.agents/skills/proj` (also read by Codex and other agents), `--all` both. With no flag, each agent whose directory (`~/.claude`, `~/.agents` or `~/.codex`) exists |
| `proj skills uninstall [--claude] [--codex] [--all] [--force]` | Removes the installed files (both locations by default) |
| `proj skills path` | Prints each location, where a link points, and whether the skill is installed, outdated or modified |

If `~/.claude/skills/proj` is a symlink into `~/.agents/skills`, the skill is installed once into `~/.agents/skills/proj` and the link is kept. proj records the hash of what it installed in `.proj-install.json` beside the files. A file you edited is never overwritten (or removed) without `--force`; proj then lists it, and exits with 1. A file proj installed earlier, from an older release, is upgraded in place. `proj doctor` shows the status.

### `proj link`, `proj unlink`, `proj links`

proj records on this machine which cloud project a directory belongs to, in `state/links.json`. `proj cloud push`, `proj host --cloud` and `proj join --cloud` record the link themselves.

| Command | What it does |
|---|---|
| `proj link PROJECT [PATH]` | Links `PATH` (default: current directory) to a project by id, name or `owner/name`. Needs `proj login` |
| `proj unlink [PATH]` | Removes the link on exactly `PATH`. Exits with 6 when it has none, naming the ancestor link it inherits if any |
| `proj links [--json]` | Lists every link, marking directories that no longer exist. Exits with 6 when there are none (text output only) |

A directory belongs to the link on its nearest ancestor. The terminal interface reads this through `proj::links::linked_project(path)`.

### `proj bench`

Hidden from `--help`. Runs local micro-benchmarks. Flags: `--path PATH` (tree to scan, default the current directory), `--quick`, `--json`.

## Cloud commands

These talk to proj cloud and need `proj login`. `proj login` picks the server from `--url`, then `PROJ_CLOUD_URL`, then the `server` key of the config file, then `https://proj.sh`; every later command uses the URL stored at login. A server that answers 404 on the sign-in route, or cannot be reached, is reported with the URL and which of those four it came from, for example `proj config set server http://localhost:3000` for local development. Every cloud feature needs an active paid plan; without one, sign-in, `whoami` and machine management work and everything else prints a subscribe message and exits with 4. Not signed in exits with 3 and says `run proj login`. Free LAN `proj host` and `proj join` are unchanged and never touch the cloud.

| Command | What it does |
|---|---|
| `proj login [--url URL]` | Device sign-in: prints a code and a link (and opens it when it can), then registers this machine's key. Stores `cloud.json` (0600) in the config directory |
| `proj login --enroll-stdin [--name NAME]` | Signs in with a single-use enrollment key read from stdin (or `PROJ_ENROLL_TOKEN`) instead of the device flow; `proj sandbox up` uses it inside a sandbox. The machine is ephemeral: the server deletes it two minutes after its last connection ends |
| `proj logout` | Revokes this machine on the server and removes `cloud.json` |
| `proj whoami` | Account, plan and usage |
| `proj machines [revoke ID]` | Lists machines (current one starred) or revokes one by id, id prefix or name |
| `proj projects` | Lists owned and shared projects |
| `proj cloud create NAME [--relay]` | Creates a cloud project, or a relay project hosted from one of your machines. A relay project is a session: the server deletes it two minutes after its host disconnects, or when it was never hosted |
| `proj cloud delete NAME [-y]` | Deletes a project after you type its name |
| `proj cloud push NAME [PATH]` | Creates (or reuses) a cloud project and uploads a tree, honouring `.gitignore` exactly like a host. It is an ordinary guest session over the cloud transport, so the server's compare-and-set, ignore and git rules apply, it needs no mount and no FUSE, and existing files with other content are reported, never overwritten. `.git` is attempted; if the project refuses it the rest is skipped and counted |
| `proj host --cloud [NAME] [PATH]` | Hosts PATH (default `.`) as the relay project NAME (default: the directory name), creating it if missing. Put PATH after NAME, or before `--cloud`. Guests are the members the server lists; viewers are read-only; a plan going read-only re-attaches guests read-only. Pairing, mDNS and `--listen` do not apply. When the session ends the relay project is deleted, with its members and invites, and its directory link is removed; on a terminal, proj then asks what to do with the sandboxes joined to it |
| `proj join --cloud PROJECT [MOUNTPOINT]` | Mounts a cloud or relay project by id, name or `owner/name`. Viewers get a read-only mount. Relay projects upgrade to a direct peer-to-peer path when the network allows and fall back to the relay without dropping the session |
| `proj sandbox key set\|rm\|status` | Stores the instabox API key in a private `instabox.key` in the config directory (read from a hidden prompt or stdin), removes it, or validates it and shows the account and sizes. `INSTABOX_API_KEY` overrides the file; the key never goes to proj Cloud |
| `proj sandbox up [PROJECT] [--name N] [--mount PATH] [--cd] [--vcpus N --mem-mib M] [--auto-suspend S] [--max-run M]` | Creates an instabox box (or re-enrolls a box proj made, with `--name`), installs proj at this version, signs it in with a single-use enrollment key and runs `proj join --cloud PROJECT` as the `proj-join` systemd service with the mount at `~/<project>` by default. PROJECT defaults to the project linked to the current directory |
| `proj sandbox ls [--json]` | Lists the boxes proj made, with state and project; exits 6 when there are none |
| `proj sandbox down NAME [--delete\|--pause\|--keep] [-y]` | Stops `proj-join` in the box, so its ephemeral machine disconnects, then deletes, pauses or keeps the box; asks on a terminal, keeps it otherwise |
| `proj sandbox rm NAME [-y]` | Deletes a box after confirmation |
| `proj share PROJECT [EMAIL] [--role viewer\|editor]` | Lists members, or shares (default viewer). An address without an account gets an invitation valid for 7 days |
| `proj unshare PROJECT EMAIL` | Removes access |
| `proj cache token [create NAME \| revoke ID]` | Lists, creates (shown once) or revokes build cache tokens |
| `proj dash` | Opens the [console](#terminal-interface) on the dashboard (Home), which lists projects, machines, invites and live sessions (carrier, round trip, git claim holder). With `--no-tui` (or without a terminal) it prints one JSON document |

### Build cache

`proj run CMD...`, `proj shell` and `proj env [--shell bash|zsh|fish]` wire the cache of plan `cache` into build tools through environment variables only; nothing tracked is edited. Only tools whose markers exist in the current directory are enabled:

| Marker | Tool | Variables |
|---|---|---|
| `Cargo.toml` | sccache | `RUSTC_WRAPPER`, `SCCACHE_WEBDAV_ENDPOINT`, `SCCACHE_WEBDAV_TOKEN`, `SCCACHE_BASEDIRS`, `SCCACHE_SERVER_UDS` (see below) |
| `CMakeLists.txt`, `meson.build`, `configure.ac`, or a `Makefile` with C-family sources | sccache if installed, else ccache | `CMAKE_*_COMPILER_LAUNCHER`, `CCACHE_REMOTE_STORAGE`, `CCACHE_MAXSIZE`, `CCACHE_BASEDIR`, `CCACHE_NOHASHDIR`; for plain make and autotools projects also `CC` and `CXX` with the launcher in front |
| `go.mod` | `proj gocache` (GOCACHEPROG) | `GOCACHEPROG`: local dir in the state directory, pruned to 2 GiB, remote under `go/<namespace>/`; `GOFLAGS` gains `-trimpath` |
| `build.gradle(.kts)`, `settings.gradle(.kts)` | Gradle HTTP build cache | init script in the state directory, passed as `-I` by `proj run gradle ...` (and aliased by `proj env`); uploads use `Expect: 100-continue` |
| `pom.xml` | Maven build cache | `MAVEN_ARGS` pointing at a generated config; needs the Maven build-cache extension installed |
| `WORKSPACE`, `WORKSPACE.bazel`, `MODULE.bazel`, `.bazelversion` | Bazel remote cache | generated bazelrc in the state directory, passed as `--bazelrc` by `proj run bazel ...`; it sets `--incompatible_strict_action_env` (pass `--noincompatible_strict_action_env` to undo) |
| `turbo.json` | Turborepo | `TURBO_API`, `TURBO_TOKEN`, `TURBO_TEAM` |
| `nx.json` | Nx | `NX_SELF_HOSTED_REMOTE_CACHE_SERVER`, `NX_SELF_HOSTED_REMOTE_CACHE_ACCESS_TOKEN` |

A per-machine cache token is created on first use and stored in `cloud.json`. Without the `cache` plan, or when signed out, the command runs plainly after one notice line. Tools that are not installed are reported once and skipped; `proj doctor` has a `build cache` check. An optional `.proj` TOML file in the project root overrides detection:

```toml
[cache]
enabled = true                      # false turns it off here
tools = ["sccache", "go"]           # sccache, ccache, go, gradle, maven, bazel, turbo, nx
namespace = "web"                   # keys live under <tool>/<namespace>/; default: directory name
trimpath = false                    # go builds without -trimpath here, for example to debug with delve
ram = true                          # guest RAM read cache for `proj join` run in this directory
ram_max = "8G"                      # its size; `proj join --ram[=SIZE]` overrides both

[build]
prefer_frust = false                # do not use frust in this project
```

Cache keys are kept free of machine paths, so a second checkout or machine hits what the first one built:

- sccache strips the project root and the cargo home (`CARGO_HOME`, else `~/.cargo`) from its keys through `SCCACHE_BASEDIRS`, added to any you set. Crates that read `CARGO_MANIFEST_DIR` or `CARGO_MANIFEST_PATH` with `env!` stay cached per checkout (`SCCACHE_BASEDIRS_VERBATIM_ENV_DEPS`), so no binary carries another checkout's path. Each project gets its own sccache server on a socket in `XDG_RUNTIME_DIR`, `TMPDIR` or the state directory (only one private to you), since a server keeps the endpoint and base dirs it started with. Without frust, `SCCACHE_MULTILEVEL_CHAIN=disk,webdav` adds sccache's local disk cache in front of the remote (`SCCACHE_CACHE_SIZE=10G` unless `SCCACHE_DIR` or `SCCACHE_CACHE_SIZE` is set); with frust, its cache is the local tier. Uploads skip the directory checks (`SCCACHE_WEBDAV_DISABLE_CREATE_DIR`). sccache versions that predate these settings ignore them.
- ccache rewrites paths under the project root and leaves the working directory out of its hash. Debug info keeps the directory of the build that filled the entry.
- Go builds with `-trimpath`, appended to your `GOFLAGS` unless it is already there; `trimpath = false` in `.proj` turns that off.

`proj gocache` answers lookups from its local dir at once and sends remote lookups and uploads through parallel workers over kept-alive connections, so a slow remote does not hold up the build. Each action is one remote object holding the output id and the LZ4-compressed output (stored raw when compression saves less than an eighth); entries written by older versions are still read. A remote output is checked against its sha256 output id before use. An output is uploaded only when building it took longer than downloading it would (about 25 MiB/s plus 5 ms), and the reply to `close` waits for the queued uploads.

The server keeps each distinct body once per account, whatever the keys and namespaces that point at it; accounts never share content. Entries never downloaded within 7 days of being written, and entries not read for 14 days, are removed nightly. Over the plan quota, the least useful entries go first: an entry scores higher the more downloads it served, the more recently it was read and the longer the build it replaces (Turborepo reports this; it is returned as `x-artifact-duration` and `taskDurationMs`), and lower the more bytes it takes.

`enabled` and `tools` fall back to `[build_cache]` in the central config, and `ram` and `ram_max` (together) to `[cache]` there. An invalid `.proj` is an error that names the file and the problem. For direnv: `eval "$(proj env)"` (bash, zsh) or `proj env --shell fish | source`.

### frust

When frust is installed (`fcargo` and `fclippy` on `PATH`, looked up once per process), rust commands go through it: `cargo build` becomes `fcargo build`, `cargo clippy -- -D warnings` becomes `fclippy -- -D warnings`, and `rustc`, `rustfmt`, `rustdoc` and `rustup` become `frustc`, `frustfmt`, `frustdoc` and `frustup`. Arguments and exit codes are unchanged. `cargo +toolchain clippy` becomes `fcargo +toolchain clippy`. A program given by path (`/usr/bin/cargo`) is never swapped.

- `proj run` rewrites the command and, in the styled view only, prints one dim line `using frust`. With `--plain`, a pipe or a redirect the output is the tool's own, byte for byte.
- The Builds view lists rust tasks under the group `frust` instead of `cargo`; their history keys stay the cargo ones, so history carries over when the preference changes.
- `FRUST_BYPASS` set in the environment (to anything but empty or `0`) runs cargo as asked. `build.prefer_frust = false` in the central config, or `[build] prefer_frust = false` in `.proj`, turns it off for a machine or a project.
- frust keeps its build output in a central directory, so the project has no `target/`; `frust where` prints it.
- The cache layers stack: frust's local compile cache sits in front, and `RUSTC_WRAPPER=sccache` from the build cache setup still reaches cargo unchanged, so sccache remains the remote tier. The `sccache` hit counts on the summary card are unchanged; `frust stats` is not read.

### Session shells

`proj shell` and `proj run -- zsh` (also `bash` and `fish`) start an interactive shell with the build cache environment set for the whole session and with session-only hooks. Nothing is written to your rc files: zsh starts with a temporary `ZDOTDIR` whose files source your own `.zshenv`, `.zprofile` and `.zshrc` first (honouring your `ZDOTDIR`, else `HOME`); bash starts with `--rcfile` pointing at a generated file that sources `/etc/bash.bashrc` and `~/.bashrc` first; fish starts with `-C 'source <hooks>'`. The generated files live in `<state>/shell/<pid>-<n>/` and are removed when the shell exits. `sh` and `dash`, and any shell given `-c`, a script or other flags, get the environment only.

Installed build tools (cargo, rustc, rustfmt, rustdoc, npm, pnpm, yarn, bun, go, make, gmake, gradle, gradlew, mvn, bazel, bazelisk, tsc, jest, vitest, pytest, ninja, and cmake with `--build`) become shell functions that call `proj run -- TOOL ...`, so `type cargo` shows the override. The function runs the real tool untouched when the shell is not interactive, stdin, stdout or stderr is not a terminal, `PROJ_WRAP=0` is set, or the subcommand is one that runs your own program or prompts (`cargo run`, `cargo publish`, `go run`, `bazel run`, `npm run dev`, `vitest` without `run`, ...). `command cargo` always runs the real tool; a leading backslash does not bypass a function in bash or zsh. Editors, REPLs and other interactive tools are never wrapped. The marker variables `PROJ_SHELL=1` and `PROJ_ROOT` are set, and `proj run` sets `PROJ_WRAP=0` for the command it starts, so a wrapped build never re-enters the functions. A `proj run -- zsh` inside a session starts a plain nested shell with its own copy of the hooks.

## Central config file

An optional TOML file of per-machine defaults. Location, on macOS and Linux: `$XDG_CONFIG_HOME/proj/config.toml`, default `~/.config/proj/config.toml` (this is not the macOS Application Support directory); on Windows `%APPDATA%\proj\config.toml`. When `PROJ_HOME` is set it is `$PROJ_HOME/config/config.toml`. `proj config path` prints it.

Precedence everywhere: command-line flag, then the project's `.proj`, then this file, then the built-in default. For a boolean flag such as `--allow-other` the file can only turn the behaviour on; the flag cannot turn it off.

```toml
server = "http://localhost:3000"

[cache]
ram = true
ram_max = "4G"
size = "8G"

[mount]
macos_backend = "auto"
allow_other = false

[network]
all_interfaces = false

[ui]
motion = "full"
theme = "auto"

[updates]
check = true

[build_cache]
enabled = true
tools = ["sccache", "go"]

[build]
prefer_frust = true
```

| Key | Values | Default | Used by |
|---|---|---|---|
| `server` | http(s) url | `https://proj.sh` | `proj login` (below `--url` and `PROJ_CLOUD_URL`) |
| `cache.ram` | `true`, `false` | `false` | `join`: RAM read cache; `.proj` `[cache] ram` and `--ram` override |
| `cache.ram_max` | size such as `4G` | a quarter of available memory | `join`: its size; `.proj` `ram_max` and `--ram=SIZE` override |
| `cache.size` | size, at least 256 MiB | smaller of 10 GiB and 20% of free space | `join`: blob cache limit; `--cache-size` overrides |
| `mount.macos_backend` | `auto`, `native`, `fskit` | `auto` | macOS `join`: `native` is proj's own FSKit module, `fskit` is macFUSE's FSKit backend. `auto` uses native when the module is installed and `fskit` only when it is not; the others try only that backend. A config file that still says `kext` is read as `auto` with a one-time warning |
| `mount.allow_other` | `true`, `false` | `false` | `join`: same as `--allow-other` |
| `network.all_interfaces` | `true`, `false` | `false` | `host` and `join`: same as `--all-interfaces` |
| `ui.motion` | `full`, `reduced`, `off` | `full` | terminal interface animation |
| `ui.theme` | `auto`, `dark`, `light` | `auto` | terminal interface colours |
| `updates.check` | `true`, `false` | `true` | `host` and `join` print a one-line hint when a newer release exists. The lookup runs in the background at most once a day, with the same GitHub source as `proj update --check`, and nothing is ever installed |
| `build_cache.enabled` | `true`, `false` | `true` | `proj run`, `shell`, `env`; `.proj` `enabled` overrides |
| `build_cache.tools` | list of `sccache`, `ccache`, `go`, `gradle`, `maven`, `bazel`, `turbo`, `nx` | detected from the project | same; `.proj` `tools` overrides. On the command line: `proj config set build_cache.tools go,nx` |
| `build.prefer_frust` | `true`, `false` | `true` | `run` and the Builds view use frust instead of plain cargo when it is installed; `.proj` `[build] prefer_frust` overrides |

An unknown key prints a warning once per run and is kept when proj rewrites the file. An invalid value stops the command with exit code 2 and a message naming the file and the key, for example `config.toml: key 'cache.ram_max': cache size must be at least 256 MiB`. A syntax error names the file and line. The file is written atomically with mode 0600 in a 0700 directory, and a symlinked file is written through, so dotfile managers keep working. Reading does not require any particular mode.

## Exit codes

| Code | Meaning |
|---|---|
| 0 | Success |
| 1 | Failure not covered below (for example the listen port is in use) |
| 2 | Usage: bad arguments, project root not a directory, `--connect` without `MOUNTPOINT`, several trusted hosts without `--host`, an invalid config file or value |
| 3 | Environment: FUSE or mount point problems (on macOS, no usable file system module: neither proj's own nor a working macFUSE), `join` on a system other than Linux or macOS, an unreadable or insecure identity or trust file, a failed `doctor` check |
| 4 | Trust or pairing refused (host key mismatch, pairing declined or timed out, guest revoked), or another permission error |
| 5 | `status` found no running session |
| 6 | `forget`, `trust list`, `unlink` or `links` matched nothing |
| 10 | `update --check` found a newer release |
| 130 | Interrupted by SIGINT, or stopped by a second signal before a clean shutdown finished |

## Terminal interface

`proj` on a terminal opens a full-screen console: in a project directory it opens that project, anywhere else it opens Home. `proj host` and `proj join` open the console on the Sync view with that session running, and `proj dash` opens it on Home. Without a terminal, with `--no-tui` or with `TERM=dumb`, proj uses the [line protocol](#line-protocol) instead, and plain `proj` with no terminal is a usage error.

| Key | View | What it shows |
|---|---|---|
| `1` | Home, or Overview inside a project | Home: sign-in, a new local project, recent projects, activity, machines and invites. Overview: the sync, git, builds and cloud state of the project, plus the network and event cards |
| `2` | Sync | The session state, counters for files, bytes, fetches, commits, merges and refusals, each peer with its path (`lan`, relay or direct) and round trip, and a ledger of every change and notice. Pairing, picking a host and diffs take over the body. A session run by another proj process on this machine shows as attached, read only |
| `3` | Git | A workbench over the project's repository: status with hunk and line staging, log, branches, stash, commit, pull, push, fetch, and GitHub pull requests, issues, workflow runs, releases and review threads through a token (`GH_TOKEN` or `GITHUB_TOKEN`) or the `gh` CLI. Git itself runs as your own `git` |
| `4` | Builds | The tasks found in the project (Cargo, package.json scripts, make targets, Gradle, Go, Bazel), run through the [build cache](#build-cache) with history, a live log, jump to the first error, and the cache card |
| `5` | Account | Projects, machines, invites, build cache tokens and the plan of the signed-in account, with share, host, mount, revoke and purge |
| `6` | Help | A keyboard sheet per view, drawn as keycaps from the code that handles the keys, and the settings of the [config file](#central-config-file) |

Global keys:

| Key | Action |
|---|---|
| `1` to `6`, `[` and `]` | Switch view, or step to the previous or next one |
| `?` | Help, opened on the current view's keys |
| `r` | Refresh the current view |
| `q`, `Ctrl-C` | Quit cleanly; pressed again while a session is stopping, exit at once |
| `Ctrl-L` | Redraw the screen |
| `Esc`, `Backspace` | Close a card or clear a selection, then go back one level: view, project, Home |

The Sync view adds these keys; the sheet in Help lists every key of every view.

| Key | Action |
|---|---|
| `h`, `j` | With nothing syncing: host this folder on the network, or join a host on it. `c` hosts on proj Cloud and `m` mounts from proj Cloud |
| `a` / `r` | Host: accept or reject the pending pairing request |
| `x` | Host: revoke the guest of the selected event or peer filter (asks first) |
| `y` / `n` | Guest: the pairing codes match or differ |
| `Enter` | Open the diff of the selected change, filter to the selected peer, or join the selected host |
| `/`, `l`, `p`, `f` | Filter the ledger by text, level or peer; follow the newest event or pause |
| `j`, `k`, `PgUp`, `PgDn`, `Home`, `End` | Move in the ledger |
| `i` | Session details: addresses, claim, queues and caches |
| `g` | Guest: release the git claim |
| `s` | Stop the session this console started and stay in the console |

The mouse selects, focuses and scrolls where the view says so: a click focuses a pane or selects an item, a double click opens it, the wheel scrolls the pane under the pointer, and the breadcrumb climbs. The terminal is asked for button presses and the wheel only, never motion, and only on views that use it; the pairing and host-pick screens leave it off so their text stays selectable. Hold shift while dragging to select text where the mouse is on. How the ledger is built and what a diff compares is in [how it works](how-it-works.md#activity-feed-and-diffs).

Pasted text and held-down key repeats never accept, reject, confirm, revoke or quit: only a fresh press of the key does. A pane that is not focused still redraws when something changes, at most once a second, and rings the terminal bell when a pairing request arrives. With the terminal unfocused no animation or timer runs, so an idle console costs nothing. `ui.motion` and `ui.theme` in the config file change the animation and the colours.

SIGINT, SIGTERM and SIGHUP ask for a clean shutdown; a second signal exits at once.

Colours follow the terminal: a non-empty `NO_COLOR` turns them off, `COLORTERM=truecolor` or `24bit` enables 24-bit colour, and a `TERM` containing `256`, `direct`, `kitty`, `alacritty`, `foot`, `wezterm` or `ghostty` enables 256 colours. Any other terminal gets the 16 ANSI colours, with fixed roles for the accents and reverse video for the selected row.

## Line protocol

Without a terminal on stdin or stdout, or with `--no-tui`, `host` and `join` print one record per line and read commands from stdin. This is meant for scripts, agents and CI.

### Records

Each record is `kind key=value ...`. Values are percent-escaped: any byte that is not printable ASCII, and `%` and `=`, become `%XX`, so a record always splits on spaces.

Records printed as the state changes:

| Kind | Fields |
|---|---|
| `session` | `role`, `pid`, `project`; on a host `root` and `listen`; on a guest `host` (address), `mount` and `mounted` |
| `mounted`, `unmounted` | `path` |
| `peer` | `id`, `name`, `fpr`, `state`, and per state: `sas` (pairing), `done` and `total` (syncing), `since_ms` (disconnected). `peer id=N state=gone` when a peer leaves |
| `pairing` | `peer`, `name`, `sas`, `expires_ms`, `reply` (`accept\|reject` on a host, `confirm yes\|no` on a guest). `pairing state=closed` when the request ends |
| `found` | A host seen during discovery: `index`, `label`, `addr`, `fpr`, `paired` |
| `notice` | `ts` (Unix ms), `kind`, `path` (`holder` for a git claim notice) |
| `stats` | `files`, `cached_bytes`, `cache_cap`, `fetches`, `commits`, `merged`, `refused`, `tx`, `rx`, `inject_backlog`, `skew_ms` |
| `hint` | `text` |
| `signal` | `number`, `action` (`quit` or `exit`) |
| `error` | `text`, for a command that could not be parsed or delivered |
| `help` | `text` |

`state` is one of `waiting`, `discovering`, `handshaking`, `pairing`, `syncing`, `live`, `disconnected`. Notice kinds are `refused`, `merged`, `promoted`, `discarded`, `resynced` and `rules`.

### Commands

One command per line, at most 4,096 bytes.

| Command | Action |
|---|---|
| `accept [ID]` | Host: accept the pending pairing (or the one from peer `ID`) |
| `reject [ID]` | Host: reject it |
| `confirm yes\|no` (or `yes`, `no`) | Guest: confirm or decline the pairing code |
| `join N` | Guest: join the host listed in `found index=N` |
| `revoke ID` | Host: revoke the guest with peer id `ID` |
| `status` | Print a full report (below) |
| `help` | Print the command list |
| `quit` (or `exit`) | Shut down cleanly |

### Status report

The `status` command and `proj status` print a full report: `session`, then one `peer` per peer (with `rtt_us`, and `tx`, `rx` and `pending` where known), `pairing`, one `host` per discovered host (same fields as `found`), `stats`, a `guest` record on guests (`hits`, `misses`, `inflight`, `prefetch_done`, `prefetch_total`, `passthrough`), the last 20 `notice` records and every `hint`.

`proj status --json` turns each report into one object: `session`, `stats`, `guest` and `pairing` become objects, and the repeated kinds become arrays named `peers`, `hosts`, `notices` and `hints`. Counters and `true`/`false` fields are JSON numbers and booleans.

## Directories and files

| | macOS | Linux and others | Windows |
|---|---|---|---|
| config | `~/Library/Application Support/proj` | `$XDG_CONFIG_HOME/proj` (default `~/.config/proj`) | `%APPDATA%\proj` |
| state | `~/Library/Application Support/proj/state` | `$XDG_STATE_HOME/proj` (default `~/.local/state/proj`) | `%LOCALAPPDATA%\proj\state` |
| cache | `~/Library/Caches/proj` | `$XDG_CACHE_HOME/proj` (default `~/.cache/proj`) | `%LOCALAPPDATA%\proj\cache` |

When `PROJ_HOME` is set to an absolute path, the three are `$PROJ_HOME/config`, `$PROJ_HOME/state` and `$PROJ_HOME/cache` instead. This keeps separate identities apart on one machine, for example a host and a guest under test. `XDG_*` variables are used only when they hold absolute paths, and `HOME` must be absolute. On Windows the folders come from the shell's known folders (Roaming and Local AppData, and the user profile for `~`), so PowerShell, cmd and Git Bash agree whatever `HOME` holds, and the `XDG_*` variables are not read.

Every directory proj creates has mode 0700, and private files have mode 0600. proj refuses to use any of these directories, or a trust file, that is owned by another user or accessible to group or others.

| Path | Side | Contents |
|---|---|---|
| `config/identity` | both | The 32-byte X25519 secret key |
| `config/peers` | both | The trust file, see [trust files](#trust-files) |
| `state/projects/<id>/index.rkyv` | host | Saved index for one project root and, on macOS, the FSEvents resume token. `<id>` is 12 hex digits derived from the canonical root path. Files whose hash the host has not computed yet are saved as pending and stay so until the hasher reaches them |
| `state/projects/<id>/index.rkyv.clean` | host | Written after a clean shutdown and consumed on the next start |
| `state/hosts/<fpr>/session.live` | guest | Marker written when a session starts and removed only by the wipe at its end. Finding it at the next start means the earlier session did not end cleanly |
| `state/hosts/<fpr>/overlay/` | guest | Guest-only files for paths the host ignores, for the length of one session |
| `cache/<fpr>/blobs/<xx>/<hash>` | guest | Cached file contents, named by BLAKE3 hash, sharded by its first byte; for one session |
| `cache/<fpr>/tmp/` | guest | Blobs being filled |
| `cache/<fpr>/lru.bin` | guest | Cache recency, used to pick eviction order inside the session |
| `~/.config/proj/config.toml` | both | The [central config file](#central-config-file), see there for the location rules |
| `state/links.json` | both | Directory to cloud project links, see `proj link` |
| `state/update-check` | both | Time and tag of the last `updates.check` lookup |
| `<skill dir>/.proj-install.json` | both | Hashes of the skill files proj installed, in `~/.claude/skills/proj` or `~/.agents/skills/proj` |
| `state/run/host-<id>.sock`, `state/run/guest-<id>.sock` | both | Control sockets used by `status` and `forget`, mode 0600, one per running session. `<id>` derives from the project root or mount point |

If the control socket path would exceed the Unix socket path limit, proj uses `proj-<uid>` under the system temporary directory instead of `state/run`.

Everything a guest keeps for a host (`state/hosts/<fpr>/` and `cache/<fpr>/`, the overlay and the blob cache included) is temporary. When a guest session ends, after the unmount, proj deletes both directories; if it was killed or crashed, the next `proj join` to that host deletes them before anything is loaded, and refuses to start if it cannot. Nothing in them is ever restored on a later join, so a file the host deleted cannot come back. The wipe stays inside those two directories: `config/identity`, `config/peers` and the host key are never touched, so a join after a wipe does not pair again. If the mount cannot be released, nothing is deleted and the status line says so. A `tree.rkyv` or other file left by an older proj in `state/hosts/<fpr>/` is deleted the same way.

`proj doctor` briefly creates and removes `.doctor-<pid>-a` and `-b` files in the cache directory to test reflink support on Linux. On macOS it only creates the cache directory if it is missing and reads the filesystem type of its volume.

On a macOS guest the overlay for ignored paths is `state/hosts/<fpr>/overlay.noindex/` instead of `state/hosts/<fpr>/overlay/`, so that Spotlight does not index it. Time Machine is not told to skip it, but it is wiped when the session ends, like the rest.

## Environment variables

| Variable | Read by | Meaning |
|---|---|---|
| `PROJ_HOME` | all commands | Root for the config, state and cache directories; also moves the central config file to `$PROJ_HOME/config/config.toml` |
| `PROJ_BUILD_HOME` | build time | Bakes a default `PROJ_HOME` into the binary (an absolute path or one starting with `~/`), so a development build keeps its own identity and config; a runtime `PROJ_HOME` still wins, and `proj update` refuses to replace such a build |
| `PROJ_CLOUD_URL` | `login` | Cloud url, below `--url` and above the config file's `server` |
| `VISUAL`, `EDITOR` | `config edit` | The editor |
| `HOME` | all commands, not Windows | Base for the default directories; must be absolute. On Windows only git's global excludes lookup reads it, as git does, falling back to the user profile |
| `XDG_CONFIG_HOME`, `XDG_STATE_HOME`, `XDG_CACHE_HOME` | all commands, not macOS or Windows | Override the default directory locations |
| `XDG_CONFIG_HOME` | host | Also locates git's default global excludes file, `$XDG_CONFIG_HOME/git/ignore` |
| `GIT_CONFIG_NOSYSTEM`, `GIT_CONFIG_SYSTEM`, `GIT_CONFIG_GLOBAL` | host | Which git config files proj reads for `core.excludesFile` when the `git` command cannot be run |
| `NO_COLOR`, `COLORTERM`, `TERM` | `host`, `join` | Colour depth of the terminal interface; `TERM=dumb` selects the line protocol |
| `PATH` | `doctor` | Where to look for `fusermount3` on Linux (also `/usr/bin`, `/bin`, `/usr/local/bin`) |
| `PATH` | `run`, `shell` | Where to look for `fcargo` and `fclippy` (frust), and which build tools get shell functions |
| `FRUST_BYPASS` | `run`, Builds view | Any value other than empty or `0` keeps cargo and the other rust tools untouched |
| `PROJ_WRAP` | session shells | `0` makes the build tool functions run the real tool; set inside the shell or per command |
| `PROJ_SHELL`, `PROJ_ROOT` | set by `run` and `shell` | `1` and the project directory, in every session shell |

When proj runs `git` on the host, it removes `GIT_DIR`, `GIT_WORK_TREE`, `GIT_INDEX_FILE` and the other repository-selecting variables from its environment and sets `GIT_OPTIONAL_LOCKS=0`, `GIT_TERMINAL_PROMPT=0` and `LC_ALL=C`.

## Cache size

The guest's blob cache for each host has a size cap. The cache is deleted when the session ends, so the cap bounds the disk one session can use and nothing carries over to the next join:

- Default: 20% of the free space on the filesystem holding the cache directory, at most 10 GiB, measured when `proj join` starts.
- `--cache-size SIZE` sets it directly. `SIZE` is a number with an optional unit `K`, `M`, `G` or `T` (also `KB`/`KiB` and so on; all binary multiples, case-insensitive). Decimals are allowed, for example `1.5G`. The minimum is 256 MiB.

When the cache passes its cap, the least recently used blobs are removed until it is at 95% of the cap. Blobs of open files are never removed, and blobs opened in the last 15 minutes go only when nothing else is left. Background warming stops once the cache reaches 90% of the cap.

Staging copies of files being written are anonymous temporary files on the cache filesystem. On a filesystem that supports reflinks (`FICLONE` on Linux, `clonefile` on APFS) they share blocks with the cached version; otherwise they are full copies. `proj doctor` reports which applies.

## Trust files

`config/identity` holds the 32-byte secret key. It is created on first use, and the public key derived from it is what `proj key show` prints.

`config/peers` has one line per trusted peer:

```
<role> <base64 public key> <name> <unix time added>
```

`role` is `host` or `guest`. Names may contain spaces but no control characters. Empty lines and lines starting with `#` are skipped when loading, but proj rewrites the whole file whenever it changes it, so comments do not survive. The file is replaced atomically, and a file larger than 1 MiB or with a malformed line or duplicate key is refused.

To set up trust without pairing (for CI), run `proj key show` on each machine, then `proj trust add <host key> --role host` on the guest and `proj trust add <guest key> --role guest` on the host.

## Doctor checks

Checks run in this order. Linux-only checks are skipped on macOS and macOS-only checks on Linux. The macFUSE checks have not been run against a real macFUSE install.

| Check | Platform | Passes when |
|---|---|---|
| `/dev/fuse` | Linux | It can be opened for reading and writing |
| `fusermount3` | Linux | Found on `PATH` and setuid root, or proj runs as root |
| `kernel` | Linux | 5.15 or later; reports whether FUSE passthrough (6.9 or later) is available |
| `CAP_SYS_ADMIN` | Linux | Present (warning when absent: file data is served by proj instead of kernel passthrough) |
| `fuse.conf` | Linux | `user_allow_other` is set in `/etc/fuse.conf`, or running as root; checked only with `--allow-other` |
| `proj FSKit module` | macOS | The `ProjFS` extension in `Proj.app` is installed and enabled. Installed but not enabled is a warning (proj cannot mount until it is enabled, and does not fall back to macFUSE); enable it in System Settings > General > Login Items & Extensions > File System Extensions. Not installed is information when macFUSE works or without `--mount`, and a failure with `--mount` when macFUSE is not usable |
| `macFUSE` | macOS | `/Library/Filesystems/macfuse.fs` exists and its version, read from `Contents/Info.plist`, is 5.5 or later (warning below 5.5). A missing install is information only unless `--mount` is given, when it fails, because only `join` needs it. A warning or failure becomes information (marked optional) when the proj module is enabled |
| `libfuse3` | macOS | `/usr/local/lib/libfuse3.4.dylib` loads and provides what proj needs; on failure the message says what to install. Skipped when macFUSE is not installed |
| `FSKit module` | macOS | `pluginkit -m -i io.macfuse.app.fsmodule.macfuse` lists the extension as enabled (warning otherwise: proj cannot mount through macFUSE without its FSKit module). Enable it in System Settings > General > Login Items & Extensions > File System Extensions. Skipped when macFUSE is not installed |
| `macOS` | macOS | Darwin 24.4 (macOS 15.4) or later, which macFUSE's FSKit backend needs (warning below) |
| `mount point` | Linux, macOS | The `--mount` path is missing, or an empty directory you own, and not a stale mount. On macOS a lone `.DS_Store` is accepted and removed by `join` |
| `stale mounts` | Linux, macOS | No proj mount on this machine is dead: `ENOTCONN` on Linux, `ENOTCONN` or `ENXIO` on macOS, where mounts are found from the output of `mount` |
| `cache space` | all | At least 2 GiB free under the cache directory; also prints the default cache cap |
| `reflink` | Linux | The cache filesystem supports reflinks (information only) |
| `clonefile` | macOS | The cache volume is APFS, so staging copies are clones (information only) |
| `max_user_watches` | Linux | `fs.inotify.max_user_watches` is at least 524,288, which matters for a Linux host |
| `clock skew` | all | A running session measured less than 1 s between host and guest |
| `git` | all | `git --version` runs; without git on a host, tracked files under ignored paths are not synced |
| `trust files` | all | The config directory and trust files are private to you |
| `config file` | all | The central config file parses (fail when it does not, warning for unknown keys, information when it does not exist) |
| `server` | all | Information: the cloud url in effect and whether it comes from env, config or the default (fail when the url is invalid) |
| `macOS backend` | macOS | Information: `auto`, or the one backend (`native` or `fskit`) `mount.macos_backend` forces |
| `agent skill` | all | Information: whether the proj skill is installed for Claude Code and Codex (warning when outdated, with the fix `proj skills install`) |

Each result is `pass`, `info`, `warn` or `fail`, followed by a suggested fix where there is one.

## Network

| What | Where |
|---|---|
| Sync traffic | TCP, host port 47474 by default (`--listen`), guest connects out |
| Discovery | mDNS service `_proj._tcp.local.` |

The host registers the instance `<project>-<first 8 hex digits of its fingerprint>` (project name cut to 40 bytes) on the host name `proj-<fingerprint>.local.`, with these TXT fields:

| Field | Value |
|---|---|
| `p` | Project name, cut to 200 bytes |
| `v` | Protocol version (currently 2) |
| `k` | The host key's 16-hex-digit fingerprint |

Guests ignore advertisements with a different protocol version, without a port or without a usable address, and use at most 8 addresses per host, IPv4 first. Link-local IPv6 addresses are skipped.

By default both advertising and discovery skip point-to-point interfaces and interfaces whose names start with `utun`, `tun`, `tap`, `wg`, `ppp`, `ipsec`, `tailscale`, `zt`, `gif`, `stf`, `awdl` or `llw`. `--all-interfaces` includes them. If mDNS is unavailable on your network, start the host with `--no-mdns` and join with `--connect`.
