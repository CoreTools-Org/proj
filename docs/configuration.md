# Configuration

Behaviour is set by command-line flags, an optional [central config file](#central-config-file), a project's `.proj` file, a few environment variables and the trust files. This page lists all of them. See [how it works](how-it-works.md) for the design behind them.

## Install

`install.sh` in the repository downloads the latest release for the current machine, checks it against its `.sha256` file and installs the `proj` binary. `install.ps1` does the same on Windows 10 and 11: it installs `proj.exe`, adds the install directory to your user `PATH` and says so when WinFsp is missing.

The install scripts check only the `.sha256` file that sits beside the archive in the release. They cannot verify the ML-DSA-65 half of the release signature, so that check shows the download is intact, not who published it. `proj update` verifies the signed release manifest instead, see [`proj update`](#proj-update---check---version-version---json) and [SECURITY.md](../SECURITY.md).

On macOS 27 and later `install.sh` installs the native app instead: it downloads `Proj-macos.zip`, checks its `.sha256`, requires a valid Developer ID signature from team `H2X57PJPJ6` and a bundled `Contents/Helpers/proj` of the same version, and replaces `~/Applications/Proj.app`. It registers the app and its File System Extension, and links `proj` in the install directory to the bundled binary. Enable "proj" under System Settings > General > Login Items & Extensions > File System Extensions once. `PROJ_NO_APP=1` installs the bare binary there instead.

| Platform | Release target |
|---|---|
| macOS, Apple silicon or Intel | `aarch64-apple-darwin`, `x86_64-apple-darwin` (`.tar.gz`); on macOS 27 and later the universal `Proj-macos.zip` |
| Linux, arm64 or x86_64 | `aarch64-unknown-linux-musl`, `x86_64-unknown-linux-musl` (static, `.tar.gz`) |
| Windows 10 and 11, arm64 or x86_64 | `aarch64-pc-windows-msvc`, `x86_64-pc-windows-msvc` (`.zip`) |

| Variable | Default | Meaning |
|---|---|---|
| `PROJ_INSTALL_DIR` | `~/.local/bin` | Where the binary goes (`install.sh` and `install.ps1`) |
| `PROJ_VERSION` | `latest` | A release tag to install instead, with or without the leading `v` |
| `PROJ_NO_APP` | unset | `1` installs only the bare binary on macOS 27 and later (`install.sh`) |

On Linux the script also checks for `fusermount3` and prints the package to install. Building from source needs Rust 1.89 or later: `cargo install --path .` in a checkout.

A macOS guest (experimental) on macOS 27 or later mounts through proj's own FSKit module, `ProjFS`, which ships inside `Proj.app` (the install script installs the app in `~/Applications`); enable it once in System Settings > General > Login Items & Extensions > File System Extensions. It needs no macFUSE. Otherwise the guest needs macFUSE 5.5 or later from https://macfuse.github.io, which the install script does not install: enable its FSKit extension in the same pane (macOS 15.4 or later). proj mounts on macOS only through FSKit. A Mac that only runs `proj host` needs none of this.

Run `proj doctor` afterwards on each machine.

## Commands

```
proj [--no-tui] <command> [options]
```

`--no-tui` is accepted by every command. `--help` and `--version` work as usual.

### Output of one-shot commands

Commands that run and exit (`login`, `whoami`, `machines`, `projects`, `cloud`, `share`, `cache token`, `config`, `skills`, `link`, `links`, `doctor`, `trust`, `key`, `status`, `update`, `exec`, `jobs`, `shared`, and error messages) print in one of three forms.

- **Styled**, for a person: when stdout is a terminal and none of `--no-tui`, `--json`, a non-empty `NO_COLOR` or `TERM=dumb` applies. Results appear as framed cards, aligned tables, bars and a one-line status with a glyph (`✓` done, `▲` warning, `✗` failure, `●` note). The palette follows `ui.theme` (`auto` reads `COLORFGBG`) and the colour depth follows `COLORTERM` and `TERM`, as in the terminal interface. Columns are sized to their content and shortened with an ellipsis to the terminal width, dropping the least important columns on narrow terminals; text wraps between words only. A terminal whose locale (`LC_ALL`, `LC_CTYPE`, `LANG`) is not UTF-8 gets an ASCII set of the same marks.
- **Plain**, for scripts and pipes: exactly the lines described in this document, unchanged. Errors are `proj: MESSAGE` on stderr.
- **JSON**, with the global `--json` flag: the data and nothing else on stdout. Supported by `whoami`, `machines` (also `machines live` and `machines show`), `projects`, `cache token` (the list), `config list`, `links`, `sandbox ls`, `sandbox options`, `sandbox up`, `down`, `rm`, `key set` and `key rm`, `share`, `cloud push`, `login`, `sync`, `host --detach`, `pending`, `accept` and `reject` (`{"id","project","answer"}`, with `role`, `remember` or `forever` when given), `stop` (`{"project","root","pid","kept","stopped"}`; `kept` is true when a relay project was kept, `stopped` false while the host is still shutting down), `doctor`, `status`, `bench`, `update`, `exec` (also `exec policy`), `jobs` and `shared`; any other command exits with code 2. A command that fails prints one object, `{"error":{"code","message","retryable"}}`, on stdout and keeps its exit code; this includes a command line that is refused. `code` is the server's error code when the server gave one, else `usage`, `environment`, `refused`, `no_session`, `not_found`, `not_signed_in`, `plan_required`, `conflict`, `network`, `timeout`, `protocol`, `interrupted` or `failed`; `retryable` is true for network failures, timeouts, 429 and 5xx. `exec` and the streams of `jobs` and `shared` report their own failures as `{"t":"error"}` lines. With `--json` nothing is asked: a command that would prompt behaves as without a terminal. `login --json` prints two lines, `{"url","code","expires_in"}` as soon as the code exists and then the result or the error object, and opens no browser. `whoami` prints an object (`name`, `email`, `server`, `plan`, `usage`); `machines`, `projects` and `cache token` print arrays of the objects the server returns, with `current` added for machines. `exec` and the streaming forms of `jobs` print one JSON object per line instead of one document, see [remote machines](#remote-machines-jobs-and-shared-files). `--json` may come before or after the command.

While a command waits (signing in, creating or deleting a project, scanning and uploading a tree, looking up a release, running the checks of `doctor`), a spinner or a progress bar redraws one line of stderr in place, and only when stderr is a terminal. `cloud push` shows a bar with entries, bytes, rate and time left. Ctrl-C wipes the line, restores the cursor and exits with the usual code (130 for SIGINT). `ui.motion = "reduced"` slows the spinner; `ui.motion = "off"` prints one static `working...` style line instead of animating.

`login` shows the device code in a card that keeps the URL and the code whole, and `cache token create` shows the token once in a highlighted box; neither is ever cut to fit the terminal. `update` without `--check` prints a `proj: downloading ...` line on stderr and, when it is done, `proj updated: FROM -> TO` on stdout (on stderr with `--json`).

### `proj host [PATH]`

Serves the project at `PATH` (default: the current directory) to guests. Runs on macOS, Linux or Windows.

| Flag | Default | Meaning |
|---|---|---|
| `--listen ADDR` | `0.0.0.0:47474` | TCP address to listen on. Port 0 picks a free port, which is then advertised over mDNS |
| `--no-pair` | off | Refuse new pairings; only guests already in the trust file can connect |
| `--no-mdns` | off | Do not advertise over mDNS; guests must use `join --connect` |
| `--all-interfaces` | off | Advertise on VPN and point-to-point interfaces too |
| `--cloud [NAME]` | off | Host as a proj Cloud relay project instead of on the LAN; see [cloud commands](#cloud-commands). Cannot be combined with the four flags above |
| `--upgrade [NAME]`, `--offline [NAME]` | off | Act on a LAN host that is already running instead of starting one: take it online as a relay project, or take only that front down again. Cannot be combined with each other or with the flags above; see [cloud commands](#cloud-commands) |
| `--detach` | off | Return once the host is up and leave it running on its own; see below. Works with and without `--cloud`, not with `--upgrade` or `--offline` |

The host checks that the listen address is free before it scans the project. The project name shown to guests is the root directory's name. A directory has one host at a time: a second `proj host` of it is refused before anything is bound or registered.

`proj host --detach` checks the flags, the sign-in and whether the directory is hosted already in the calling process, then starts the same host in a session and process group of its own (on Windows with a console that has no window, and outside the caller's job where the job allows it), with stdin closed and output in `host.log` in the project's state directory (mode 0600, kept to about 4 MiB). It returns when the host is up, printing the `session` record with `detached=true`, `pid` and `log` (`--json` for an object), or with the host's error and exit code when it could not start. If the directory is hosted already it waits for that host to be up, prints its session and exits 0, saying so when that host is one that ends with its own command; it fails if that host ends before it is up. A detached host that gets a signal releases its relay project instead of deleting it; `proj stop` deletes it unless `--keep` is given.

### `proj stop [PROJECT] [--keep]`, `proj logs [PROJECT] [-f]`

`PROJECT` is a project name or root directory; without it the host for the current directory is meant, else the only one running. `stop` quits a running host, detached or not, exactly as quitting it does, which deletes a relay project and its shares. `--keep` releases the project instead, and hosting it again within 24 hours takes back the same id and shares. A relay project that was taken back this way is released again, not deleted, when that hosting fails. A host that cannot reach the server deletes nothing, and the server removes the project 24 hours after it disconnected. `logs` prints a detached host's log, also after it ended (name it by project or directory), and `-f` follows it until the host ends.

### `proj pending [--json]`, `proj accept ID [viewer|editor]`, `proj reject ID`

`pending` lists the open pairing, code compare and exec requests of every host running on this machine, each with an `id`. `accept` and `reject` answer one; `accept ID --remember` also lets an exec caller run the same command again, and `reject ID --forever` denies a relay guest or an exec caller from now on. An `id` belongs to one request: once it is gone, using it exits 6. With no host running, `pending` exits 5, and with `--json` prints the error object.

### `proj join [MOUNTPOINT | --into DIR]`

Connects to a host and mounts its project with FUSE, or on Windows with WinFsp. Runs on Linux and Windows, and experimentally on macOS; on other systems it exits with code 3. On macOS, `join` mounts through proj's own FSKit module when `Proj.app` with the module is installed (macOS 27 or later), and through macFUSE's FSKit backend only when it is not, so macFUSE is never loaded while the module is installed (`mount.macos_backend` in the [config file](#central-config-file) can force one). With no module and no usable macFUSE `libfuse3`, it exits with code 3 and a message that says what to install. The native module has been verified on real mounts on macOS 27.2; the macFUSE paths have not been verified against a real mount. See [the macOS guest](how-it-works.md#the-macos-guest-experimental).

`MOUNTPOINT` must be an empty directory owned by you, or not exist yet (it is then created). On macOS a `.DS_Store` that is the only entry is removed first. Without `MOUNTPOINT`, proj mounts at `./<project>` in the current directory once a host is chosen. A stale proj mount left at that path is unmounted first.

On Windows a plain `proj join` does not make the project the mount point, because tools such as Claude refuse to run when their working directory is a mount point. It mounts a base volume at `./<project>` (the default location above) and shows the project as the folder `./<project>/<project>` inside it, so the working directory is an ordinary folder. `--into DIR` picks the base yourself: the base is mounted at `DIR` (a directory that does not exist yet or is empty, or a drive such as `X:`) and the project is `DIR\<project>`. A `MOUNTPOINT` argument keeps its old meaning on Windows (the project is the mount point), unless you give `--into` instead. `--into` is refused on other systems.

The first `proj join` into a base owns it. Another `proj join` whose base is already mounted (the same `--into DIR`, or a plain join that resolves to a mounted base) does not fail: it hands its project to the owner, which attaches it as one more folder of the base, and the second terminal shows that project in the same full console as the first (the owner runs the session and mirrors its screen; answers typed in the second terminal go to it). Quitting the second terminal detaches only its project. Quitting the owner unmounts the base and ends every project in it; the other terminals then exit with a message that says so (exit code 5), also when the owner is killed. Terminals attached this way cannot open diffs (the owner holds the files); the owner's terminal can. All terminals of a base must run the same proj version; a mismatch is refused with both versions named. A base or drive left over from a crashed proj is cleared like a stale mount point; `proj doctor` shows the bases that are running and the projects attached to each.

| Flag | Default | Meaning |
|---|---|---|
| `--into DIR` | none | Windows only: mount a base at `DIR` (or a drive such as `X:`) and show the project as the folder `DIR\<project>`; joins into a base that is already mounted attach to its owner. Cannot be combined with `MOUNTPOINT` |
| `--connect HOST:PORT` | discover over mDNS | Connect to this address. The port defaults to 47474; IPv6 addresses go in brackets; a host name resolves to its first IPv4 address when it has one. Requires `MOUNTPOINT` (or `--into` on Windows) |
| `--host NAME` | none | Pick the host by name, project name or fingerprint prefix. With `--connect`, picks which trusted host key to expect |
| `--repair` | off | Pair again even if the host is trusted, after a host key change or a failed resume |
| `--allow-other` | off | Let other users access the mount; on Linux needs `user_allow_other` in `/etc/fuse.conf` unless run as root |
| `--cache-size SIZE` | smaller of 10 GiB and 20% of free space, counting what the cache already holds as free | Blob cache limit, for example `4G` or `512M`. See [cache size](#cache-size) |
| `--name NAME` | this machine's short hostname | Name shown to the host and stored in its trust file. At most 64 characters, no control characters or `/` |
| `--all-interfaces` | off | Discover hosts on VPN and point-to-point interfaces too |
| `--ram[=SIZE]` | off | Keep a RAM read cache in front of the disk blob cache. Without a size, a quarter of available memory; `--ram=4G` sets it. Overrides `.proj` and the config file |
| `--cloud PROJECT` | off | Join a proj Cloud project by id, name or `owner/name` instead of a LAN host; see [cloud commands](#cloud-commands). Cannot be combined with `--connect`, `--host`, `--repair` or `--all-interfaces` |

Which host is used:

- With `--connect` and no trusted host, proj pairs. With exactly one trusted host, it resumes with that key. With several, `--host` must say which.
- Without `--connect`, proj browses mDNS. It connects on its own when `--host` matches an advertised host, or when exactly one host is trusted and that host appears. Otherwise you choose from the list.

### `proj forget SELECTOR`

Removes a paired peer from the trust file. `SELECTOR` is a peer name, a fingerprint prefix of at least 4 hex digits, or the peer's key id (44 characters of base64, as stored in the trust file). Every matching entry is removed.

A running `proj host` on this machine closes the live session of each forgotten guest at once. On a guest, forgetting the host of a running `proj join` closes that session at once: it unmounts and exits with code 4.

For a relay host, forgetting a guest denies it: the approval is removed, the key goes into `config/denied` and its sessions are closed, so the server listing it again does not let it back in. Every machine approved through that guest's vouches, directly or through another vouched machine, is denied with it. A machine the host never approved is denied too: by fingerprint when it is on the roster or was just prompted for on a running host, or by its full key id. A running `proj host --cloud` does this through its control socket; otherwise the files are changed directly and the host reads them on its next connection. `proj trust allow` lifts one deny; the machine then needs a fresh approval.

Prints `forgot <role> <name> <fingerprint>` per peer entry, `denied relay guest <name> <fingerprint>` per relay approval and `denied vouched by it <name> <fingerprint>` per machine denied with it. Exits with 6 when nothing matched.

### `proj trust add KEY --role ROLE`

Trusts a key copied from `proj key show --export` on the other machine, without the interactive pairing code.

| Argument | Meaning |
|---|---|
| `KEY` | The `proj-pub3:` line printed by `proj key show --export` on the other machine. A bare 32-byte key from an older proj is refused with a usage error (exit 2) |
| `--role host\|guest` | Required. What the other machine is: `host` when run on a guest, `guest` when run on a host |
| `--name NAME` | Name to remember the peer by. Default: `<role>-<first 8 hex digits of its fingerprint>` |

Adding a key that is already trusted replaces its entry. proj refuses this machine's own key.

### `proj trust list`

Prints one line per trusted peer: role, fingerprint, name. Then one line per approval and per denied machine: its ceiling (`viewer` or `editor`) or `denied`, fingerprint, name, and how it was approved (`sas`, `local`, or `vouch:<fingerprint of the guest that vouched>`), where it holds (`project #<digest>` of the project's scope, or `lan`) and, for a sandbox, `until <time>`. A machine approved in two projects has two lines. Exits with 6 when there are none.

### `proj trust allow SELECTOR`

Lifts the deny on relay guests that were revoked or forgotten. `SELECTOR` is a name, a fingerprint prefix of at least 4 hex digits or a key id. The machine is not approved again: the next time it connects, the host shows its code and must approve it like a new machine. Prints `allowed relay guest <name> <fingerprint>` per entry; exits with 6 when nothing matched.

### `proj trust pin-host ACCOUNT MACHINE KEY`

Pins the key of a relay host machine for an account on this machine, so `proj join --cloud` of any project that machine hosts needs no code to compare. `ACCOUNT` is the user id of the proj account, `MACHINE` the host's machine id and `KEY` its `proj-pub3:` line; the pin goes under the server this machine is configured for. `proj sandbox up` runs it in a box before the box signs in. A pin that already holds another key is kept and the command exits with 4.

### `proj trust reset-cloud PROJECT`

Forgets what this machine pinned for a cloud or relay project, so the next `proj join --cloud` pins the key the server reports. For a cloud project that is the project's server key; for a relay project it is the key pinned for its host machine, which holds for every project that machine hosts, and the record of which host machine the project was verified with, which the guest otherwise checks on every connect. A relay guest then compares the code with the host again. `PROJECT` is an id, a name or `owner/name`; an id this machine has pinned is taken as given, anything else is looked up through the account. Run it only when the host was set up again on purpose. Exits with 6 when nothing was pinned.

### `proj key show [--export]`

Prints this machine's 16-hex-digit fingerprint, creating the identity if it does not exist yet. The fingerprint is the first 8 bytes of the key id, a BLAKE3 hash over both public keys (X25519 and ML-KEM-768).

`--export` prints the `proj-pub3:` line instead: the base64 of both public keys (1216 bytes), which is what `proj trust add` takes. `--fingerprint` is still accepted and changes nothing, since the fingerprint is the default; it cannot be combined with `--export`.

### `proj doctor`

Checks the environment and prints a fix for each problem. See [doctor checks](#doctor-checks).

| Flag | Meaning |
|---|---|
| `--mount PATH` | Also check this mount point; a path that is a running base is reported with its attached projects |
| `--allow-other` | Check the requirements of `join --allow-other` |
| `--json` | Print an array of `{"check", "level", "detail", "fix", "run"}` objects; `run` is the fix as an argv array when it is one exact command, else `null` |

Exits with 3 if any check fails.

### `proj status [--json]`

Shows every proj session running on this machine under the same user and `PROJ_HOME`, by asking each one over its control socket. `--json` prints an array with one object per session. Each session shows its version, whether it is detached and, if so, its log. A session older than the installed proj, or one too old to say its version, is named with the advice to restart it (`outdated` and `installed` in JSON). Exits with 5 when no session is running.

### `proj sync [PROJECT] [--timeout SECONDS] [--json]`

Returns once every edit made on this machine before the call has reached the host of a joined project (LAN or cloud): writes, deletes and renames, files still open included. `--timeout` is 60 by default and 0 checks once. Exits 0 when delivered, 1 when edits still wait at the timeout (the message counts them; a disconnected session with queued edits is never settled) or the host refused some, 5 when no session runs. A session that runs an older proj must be restarted first. Not covered: files kept only on this machine (`target/`, `node_modules/` and the like), and what the host passes on to other guests. A hosting session's files are the project itself, so it has nothing to deliver. Writes still in the kernel are flushed first: completely on Linux and macOS, and on Windows a file's writes count once it is closed or flushed.

With several joined sessions of the name PROJECT, `proj sync` waits for all of them and the counts in its message are their sum; a mount path means that one session. A name never means a host while the project is also joined here. JSON has the number of sessions waited for as `sessions`.

### `proj completions SHELL`

Prints a completion script for `bash`, `zsh`, `fish`, `powershell` or `elvish`; `proj completions --help` shows where each shell expects it.

### Several sessions on one device

A project can be joined more than once on a device, and on the device that hosts it. Each session has a mount, a control socket, an overlay for ignored paths and a cache folder of its own.

- **Cache.** The sessions with one host share the `--cache-size` limit in equal parts. A file that another of them holds is taken from its folder (as a link or a clone where the file system can, a copy otherwise) and checked against its hash like a download.
- **Limits.** A device can have 16 sessions with one host key. proj Cloud admits 4 sessions of one machine per cloud project; one more ends with `too_many_sessions`.
- **Your own project.** When the host proves the same keys as this machine, neither side asks for a code and nothing is written to `peers`, `approved` or the cloud pins. Through the relay this holds only while a host session of that very project runs on this device. A first join waits up to 5 seconds for one that is just starting, then the code is compared as with any other host; a session that was already joined keeps retrying until its host is back. The mount has editor rights, or viewer rights where the relay's roster, a `read-only` plan or an earlier approval of this machine as viewer (`accept viewer`) says so. A host that still runs v0.4.4 asks for the code as before. `proj trust add` refuses this machine's own key, because none is needed.
- **Loops.** `proj join` refuses a mount point that is the folder this device hosts the project from, lies in it or contains it, and `proj host` refuses a folder in a mount of the same project (exit code 2). Links are resolved first.
- **Peer node.** One session of a project runs the node that answers other machines, and the others pass their commands on to it. Jobs run in the folder of the session that runs the node, and requests for approval show there. While the project's host runs on this device, that is always the host. Without it a mount runs the node, and when that one ends, its jobs end and another takes over within a second or two. A host that starts again takes the node back from the mount: jobs that run in the mount are ended with the reason `node-quit`, and the mount prints an alert that names them, so start them again. A LAN host of v0.4.4 listens to one session of a machine only; the session that runs the node then reconnects after another one joined. The `room` field of `proj status` is the same for the sessions that share a node.
- **Commands for hosts.** `stop`, `logs`, `pending`, `accept` and `reject` look at hosts only.

### Quitting a joined session

The files kept only on this machine are deleted when the session ends. When they are over 50 MB or 1,000 files, the console asks before quitting and says how much there is; the line protocol prints a `notice` with `kind=local_outputs` and quits.

### `proj update [--check] [--version VERSION] [--json]`

When the running binary resolves (through symlinks) to `<name>.app/Contents/Helpers/proj`, `update` replaces the whole app from `Proj-macos.zip`: the same signed-manifest check as below, then `codesign --verify --deep --strict` against team `H2X57PJPJ6`, the bundle identifier and the helper's version. It swaps the `.app` directory in place and registers it again. A bare binary on macOS 27 or later keeps updating the bare binary, and `--check` mentions the app. The rest of this section describes the bare binary.

`--json` prints one object on stdout. With `--check`: `{"current", "latest", "available", "target", "path"}`, still exiting with 10 when an update is available. Without it, the result: `{"updated", "from", "to", "target", "path"}`. `target` is `app` or `cli` and `path` is the `.app` directory or the binary. Progress lines go to stderr.

Installs the latest release over the running binary. It fetches over HTTPS from `github.com/CoreTools-Org/proj` releases only, using the system `curl` and `tar`, and picks the same release target as the install script. It refuses to run when `curl` or `tar` is missing.

The archive is checked against the signed release manifest, not against the `.sha256` file that `install.sh` reads. `update` downloads the archive, `SHA256SUMS` and `SHA256SUMS.sig` of the release tag, and requires that the Ed25519 signature and the ML-DSA-65 signature in `SHA256SUMS.sig` both verify, for that tag, against a key in `release-keys.txt`, which is compiled into the running binary (one signer per line, newest first; any listed signer is accepted). The manifest must list the archive exactly once and its SHA-256 must match. Only then is the archive unpacked, and it must hold exactly `LICENSE`, `README.md` and `proj` (`proj.exe` on Windows). A release without a valid signed manifest is refused with exit code 1 and nothing is installed; that includes releases published before signing started, which `--version` can name. A binary carries only the keys it was built with, so a release signed with a newer key is accepted only by a binary that already lists it. The signing steps are described in [SECURITY.md](../SECURITY.md).

The latest release is the tag that `https://github.com/CoreTools-Org/proj/releases/latest` redirects to, and everything is then fetched from that tag; `--check` reads only the tag and downloads no manifest. The new binary is written beside the running one, run once with `--version` to confirm it reports the expected version, and renamed into place, so a failed update never leaves a partial binary. Running `host` and `join` sessions are not touched; restart them to use the new version. A release can ship a changed agent skill: when an installed skill is behind, `update` and the first command of the new release say once to run `proj skills install` (`proj doctor` keeps showing it), and nothing refreshes the skill on its own.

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

Installs the proj skill, a short guide that teaches AI coding agents what proj is and how to drive it (host and join, cloud, remote machines and shared files, `proj run`, the `--no-tui` line protocol, exit codes, doctor, config, safety notes). The text is part of the binary.

| Command | What it does |
|---|---|
| `proj skills install [--claude] [--codex] [--all] [--force]` | Writes `SKILL.md`, `references/line-protocol.md` and `references/remote.md`. `--claude` targets `~/.claude/skills/proj`, `--codex` targets `~/.agents/skills/proj` (also read by Codex and other agents), `--all` both. With no flag, each agent whose directory (`~/.claude`, `~/.agents` or `~/.codex`) exists |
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
| `proj login --enroll-stdin [--name NAME]` | Signs in with a single-use enrollment key read from stdin (or `PROJ_ENROLL_TOKEN`) instead of the device flow; `proj sandbox up` uses it inside a sandbox. The machine is ephemeral: the server deletes it once it has been disconnected for 24 hours |
| `proj logout` | Revokes this machine on the server and removes `cloud.json` |
| `proj whoami` | Account, plan and usage |
| `proj machines [revoke ID]` | Lists the account's machines (current one starred) or revokes one by id, id prefix or name. The machines online in one project are `proj machines live` and `show`, see [remote machines](#remote-machines-jobs-and-shared-files) |
| `proj projects` | Lists owned and shared projects |
| `proj cloud create NAME [--relay]` | Creates a cloud project, or a relay project hosted from one of your machines. A relay project is a session: the server deletes it once it has had no host for 24 hours. A host that was online and finds the project gone after being offline for 15 minutes or more, time the machine spent asleep included, registers it again under the same name, so its approvals carry over, and says so; after a shorter absence the project was deleted and the host ends. Going online again takes over a same-name relay project that an earlier session of this machine left with no host online, never one another machine hosts. The server refuses to move a project to another machine while its host is connected |
| `proj cloud delete NAME [-y]` | Deletes a project after you type its name |
| `proj cloud push NAME [PATH]` | Creates (or reuses) a cloud project and uploads a tree, honouring `.gitignore` exactly like a host. It is an ordinary guest session over the cloud transport, so the server's compare-and-set, ignore and git rules apply, it needs no mount and no FUSE, and existing files with other content are reported, never overwritten. `.git` is attempted; if the project refuses it the rest is skipped and counted |
| `proj host --cloud [NAME] [PATH]` | Hosts PATH (default `.`) as the relay project NAME (default: the directory name), creating it if missing and hosting a relay project of that name that has no host online; one with a host online is refused. Put PATH after NAME, or before `--cloud`. A guest attaches only when the server lists it as a member and this machine approved its key, at the lower of its member role and the ceiling approved here; viewers are read-only; a plan going read-only re-attaches guests read-only. A machine connecting for the first time is shown with its name, fingerprint, role and code: `a` approves at that role, `v` as a viewer, `r` rejects; one approval is open at a time. A role above the approved ceiling asks, without a code, whether to raise it. A control connection that delivers nothing for 45 s is closed and dialled again. Without the control channel to the server for 60 s, every guest session is cut until a fresh member list arrives. mDNS and `--listen` do not apply. When the session ends the relay project is deleted, with its members and invites, and its directory link is removed; on a terminal, proj then asks what to do with the sandboxes joined to it |
| `proj host --upgrade [NAME]`, `proj host --offline [NAME]` | Asks a running LAN host over its control socket to also serve as the relay project named like its folder (`--upgrade`, which needs `proj login` and says so when you are signed out), or to end only that relay front and delete its project (`--offline`). NAME is the host's project or its root path; without it the host whose root holds the current directory is used, else the only one running. `--upgrade` always creates a new relay project and fails when a project of that name exists already, whatever its state: the server removes a relay project once it has had no host for 24 hours, and nothing is taken over. LAN guests stay connected through both, nothing re-pairs, and a guest of both fronts is revoked and forgotten from both stores. The same actions are the `o` key of the host console, the stdin commands `online` and `offline`, the control socket's `go_online` and `go_offline` (answers `online project=ID host=LABEL` and `offline`) and the Go online button in Proj.app. Quitting the host ends the relay project as for `host --cloud` |
| `proj join --cloud PROJECT [MOUNTPOINT]` | Mounts a cloud or relay project by id, name or `owner/name`. Viewers get a read-only mount. The first join of a relay host from this account shows a code to compare with the host's screen (`y` or `confirm yes`); the host machine is pinned only after both sides confirmed it, and stays pinned for every project it hosts. Relay projects upgrade to a direct peer-to-peer path when the network allows and fall back to the relay without dropping the session |
| `proj sandbox key set\|rm\|status` | Stores the instabox API key in a private `instabox.key` in the config directory (read from a hidden prompt or stdin), removes it, or validates it and shows the account and sizes. `INSTABOX_API_KEY` overrides the file; the key never goes to proj Cloud |
| `proj sandbox up [PROJECT] [--name N] [--mount PATH] [--cd] [--template T[@VERSION] \| --snapshot S] [--vcpus N --mem-mib M] [--auto-suspend S] [--max-run M]` | Creates an instabox box (or re-enrolls a box proj made, with `--name`; `--template` and `--snapshot` cannot apply to a box that exists and are refused with exit 2). The box starts from `--template` (the latest version unless `@VERSION` pins one; default `agent-browser`) or from `--snapshot` (an `sn_` id or a unique name of a ready snapshot, created in the snapshot's own workspace), and the size, template or snapshot is checked against `proj sandbox options` before anything is created: a size the plan does not list, a template the plan cannot start, a missing, ambiguous or not-ready snapshot, or a size that differs from a fixed size exits 2 and names the choices. A template that runs at one size and a snapshot taken at a fixed size start at that size. Then it installs proj at this version, signs it in with a single-use enrollment key and runs `proj join --cloud PROJECT` as the `proj-join` systemd service with the mount at `~/<project>` by default. PROJECT defaults to the project linked to the current directory. When no cloud project matches but a running `proj host` serves that project over the LAN only, a box could not join it, so `up` offers to run `proj host --upgrade` for it: on a terminal only `y` or `yes` does it; any other answer leaves the host on the LAN and exits with 2, and without a terminal it exits with 2 and names the command to run first. For a relay project the box first pins the host (`proj trust pin-host`) with the key this machine verified, prints its own key, and is approved at the editor ceiling before the service starts: over the host's control socket when this machine is the host, or by a vouch from this machine's own session when it is a guest (see `relay.vouch`). This machine must have joined the project once to verify the host. The enrollment key limits the box's sign-in to that one project at editor role or lower, and `proj exec policy init --sandbox` runs in the box so that machines approved there as editors can run commands without a prompt. The service is restarted 15 s after a failure, including an environment failure (exit code 3) such as a network that is not up yet, but not after a usage, sign-in or missing-project failure; before mounting, `join` without a console waits up to about two minutes for a server it cannot reach. A box that is still starting is waited for. Rate limits and gateway errors from instabox are retried for requests that are safe to repeat (never a command run in the box). Run `up --name` again to bring a box made by an older proj up to date |
| `proj sandbox options [--json]` | Shows what the instabox key's plan can start a box from: its allowed sizes (the first is the plan default), the built-in templates proj can run (the latest version of each, the default first; GPU, macOS, restricted and hidden templates are left out, and the free plan lists only `agent-browser`, `android` and `omarchy`) and your ready snapshots, newest first, each with the size it starts at and whether that size is fixed. `--json` prints `{plan, sizes: [{vcpus, mem_mib, disk_gib}], templates: [{id, version, description, default, vcpus, mem_mib, fixed_size}], snapshots: [{id, name, template, vcpus, mem_mib, fixed_size, created_at}]}`. It needs the stored key and makes no change |
| `proj sandbox ls [--json]` | Lists the boxes proj made, with state, project and the proj version each was set up with (`unknown` for a box that did not record it), and names the command that updates an older one. `--json` adds `proj_version` (null when unknown) and `outdated`; exits 6 when there are none |
| `proj sandbox down NAME [--delete\|--pause\|--keep] [-y]` | Stops `proj-join` in the box, so its ephemeral machine disconnects, then deletes, pauses or keeps the box; asks on a terminal, keeps it otherwise. Deleting also revokes the box's machine; pausing does not, so the box can reconnect for 24 hours |
| `proj sandbox rm NAME [-y]` | Deletes a box after confirmation and revokes its machine, so a copy of its token stops working. If that cannot be done, proj says so and prints the `proj machines revoke` command to run |
| `proj share PROJECT [EMAIL] [--role viewer\|editor]` | Lists members, or invites `EMAIL` (default viewer). Membership is by invitation only: it starts when the invitee signs in with that address, verifies it and accepts the invite in the console, the web dashboard or Proj.app, and the invitation expires after 7 days. An address that already is a member changes role at once, and the answer says so instead of waiting for an accept. The answer is the same for every address, so it cannot be used to find out who has an account |
| `proj unshare PROJECT EMAIL` | Removes access |
| `proj cache token [create NAME \| revoke ID]` | Lists, creates (shown once) or revokes build cache tokens |
| `proj dash` | Opens the [console](#terminal-interface) on the dashboard (Home), which lists projects, machines, invites and live sessions (carrier, round trip, git claim holder). With `--no-tui` (or without a terminal) it prints one JSON document |

### Build cache

The build cache is opt-in and off by default. Turn it on for every project with `proj config set build_cache.enabled true`, or for one project with `enabled = true` under `[cache]` in its `.proj`; a `.proj` that sets `tools` or `namespace` but not `enabled` stays off. While it is off, `proj run CMD...` and `proj shell` run plainly with no notice, no cache token is created and nothing goes over the network, `proj env` prints nothing on stdout and one line on stderr saying the cache is off and that only the user turns it on, in their own terminal, and the Builds view shows its cache line as off.

Once enabled, `proj run CMD...`, `proj shell` and `proj env [--shell bash|zsh|fish]` wire the cache of plan `cache` into build tools through environment variables only; nothing tracked is edited. Only tools whose markers exist in the current directory are enabled:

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

A cache token for the project is created on first use of the enabled cache and stored in `cloud.json`. Without the `cache` plan, or when signed out, the command runs plainly after one notice line. Tools that are not installed are reported once and skipped; `proj doctor` has a `build cache` check, which says `off (opt-in)` until the cache is enabled. An optional `.proj` TOML file in the project root turns the cache on for that project and overrides detection:

```toml
[cache]
enabled = true                      # required to use the cache here; false turns it off even when the config file enables it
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

`enabled` (default `false`) and `tools` fall back to `[build_cache]` in the central config, and `ram` and `ram_max` (together) to `[cache]` there. An invalid `.proj` is an error that names the file and the problem. For direnv: `eval "$(proj env)"` (bash, zsh) or `proj env --shell fish | source`.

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

## Remote machines, jobs and shared files

Every machine that runs `proj host` or `proj join` for a project runs a node beside the sync. The node answers the project's other machines over end-to-end sessions (hybrid Noise, the same keys as the sync): it reports what it has free, runs their commands under its own [exec policy](#exec-policy-file) and serves shared files. A node needs no cloud account for a LAN project: the host signals between its guests and forwards their ciphertext until a direct path takes over. Relay and cloud projects signal through the proj server, which also forwards ciphertext and never sees a command. These sessions carry a peer protocol version of their own, currently 2, next to the sync protocol (3): two machines on different versions of either refuse each other, and `proj update` on both fixes it. A peer mismatch says `the other machine speaks peer protocol N, this one 2; update proj on both`.

These commands find the project from `--project NAME`, else from the running session whose project folder or mount holds the current directory (the deepest wins), else, for the shared files of a cloud project only, from the directory's cloud link. They need that session on this machine and exit 5 without it, except `proj exec` and `proj jobs wait`, which exit 255. No project found exits 6 (`proj exec`: 255). `--json` works on all of them.

### `proj machines live` and `proj machines show M`

`live` lists the machines of the project that are online, from the running session: id, name, os and architecture, CPUs, free CPU cores, available memory, jobs running and the most the machine takes, its exec mode and when they were last heard from (this machine is starred). Machines announce their load about every 15 seconds and are marked stale after 45 seconds without one; the figures are advisory and the target checks again when a job arrives. `--json` prints `{"project": {id, name, mode}, "nodes": [...]}` with `machine_id`, `name`, `fpr`, `self`, `role`, `os`, `arch`, `cpus`, `load1`, `cpu_free`, `mem_total`, `mem_avail`, `jobs_running`, `jobs_max`, `exec` (`mode`, `you`), `pty`, `ephemeral`, `sandbox`, `via`, `seen_ms_ago` and `stale` per node.

`show M` asks one machine over an end-to-end session and prints what it reports: `machine_id`, `name`, `fpr`, `os`, `arch`, `caps` (`exec`, `pty`, `shared`, `mem_limit`), `cpus`, `load1`, `cpu_free`, `mem_total`, `mem_avail`, `jobs_running`, `jobs_max`, `exec_mode` and `version`. `M` is a machine id, a key id, a unique name, or an id or fingerprint prefix of 4 or more characters. `proj machines` without a subcommand is still the account's machine list.

### `proj exec --on M|auto [options] -- ARGV...`

Runs a command on another machine of the project and, unless `-d` is given, follows its output.

| Flag | Default | Meaning |
|---|---|---|
| `--on M\|auto` | required | The target machine, or `auto` to let proj place the job |
| `--os OS`, `--arch ARCH`, `--include-self` | any, any, off | With `auto` only: machines running `linux`, `macos` or `windows`, of `x86_64` or `aarch64`; this machine may take the job too |
| `-d`, `--detach` | off | Start the job and print `MACHINE:JOB` (a `job` event with `--json`) instead of attaching. Cannot be combined with `-i` |
| `-i`, `--interactive` | off | Send this command's stdin to the job |
| `--pty` | off | Run on a pseudo-terminal; not on Windows targets |
| `--cwd REL` | this directory's place in the project | Working directory relative to the project folder on the target |
| `--env K=V` | none | Set a variable, repeatable; the target's policy must list the name for callers |
| `--label L` | none | A label shown in job lists |
| `--timeout D`, `--cpu D`, `--mem SIZE` | the target's limits | Wall-clock, CPU and memory limits, such as `30m`, `10m` and `2G`; the target's policy caps them, and `--mem` works on Linux and Windows targets |
| `--shell STRING` | none | One shell command line instead of an argv; the target runs it without a prompt only when its policy lists that exact string |
| `--raw` | off | Print the output as it is; on a terminal escape sequences are stripped otherwise |
| `--project PROJECT` | from the current directory | Project name or id |

Everything after `--` is the argv, one element per word, and no shell runs it. `--on auto` takes a machine this machine has approved, with a fresh beacon whose exec mode is not `off`, with a free job slot and a matching `--os` and `--arch`, preferring the most free CPU, then the most available memory; this machine only with `--include-self`, and it needs no approval. A machine that is online but not approved by this one is never picked and never starts a code compare. A viewer of the project is refused unless it gives `--include-self`, and then only this machine is considered. When no machine qualifies, the error names the nearest unmet requirement: no other machine online, none approved, none with a fresh beacon, exec off, job slots full, or no match for `--os` and `--arch`. `--os` and `--arch` also take `darwin`, `win`, `amd64`, `x64` and `arm64` for the same systems. Durations take `s`, `m`, `h` or `d`; sizes take `K`, `M` or `G`. The target's output on its stderr goes to this command's stderr.

The exit code is the command's own, 128 plus the signal when a signal ended it, 127 when the program never started, and 255 when proj itself failed, or when the job ended with no code and no signal, as with `node-quit`, or the command exited 255; the last `--json` line says which. With `--json` the command prints one object per line, `t` first:

| `t` | Fields |
|---|---|
| `job` | `machine`, `job`, `state` (`pending` while the target's user is asked, then `running`) |
| `out` | `stream` (`out`, `err` or `pty`), `off` (byte offset in the job's output), `text`, or `b64` when the bytes are not UTF-8 |
| `dropped` | `bytes` of output lost because a reader fell behind |
| `exit` | `code`, `signal`, `reason` (`normal`, `killed`, `wall`, `cpu`, `mem`, `node-quit`, `spawn-failed`, `caller-revoked`), `elapsed_ms` |
| `error` | `code` (`denied`, `viewer`, `plan`, `offline`, `approval`, `not_found`, `ambiguous`, `usage`, `unsupported`, `limit`, `protocol`, `io`), `message` |

A job runs as the target's user with an empty environment plus the target's `env.pass` list and the names its policy lets callers set; `PROJ_EXEC_JOB` and `PROJ_EXEC_CALLER` are always set, and `PROJ_*`, `GIT_*`, `LD_*`, `DYLD_*`, `AWS_*`, `GITHUB_*` and names containing `TOKEN`, `SECRET` or `PASSWORD` are never taken from a caller. Giving `--on` this machine's own name runs the job here under the same policy, without a prompt.

### `proj jobs`

Jobs belong to the machine they run on. Interrupting `proj exec` or `proj jobs attach` only detaches; a job ends when it exits, hits a limit, is killed, its caller is revoked, or the target's `proj host` or `proj join` quits. A node keeps at most 64 jobs, keeps a finished job's output for an hour or until it is forgotten, and keeps each job's output in a ring (8 MiB by default, 64 MiB at most) that drops the oldest output when a reader is too slow. A job reference is `MACHINE:HEX` as `exec -d` prints it, or an unambiguous hex prefix.

| Command | What it does |
|---|---|
| `proj jobs [--on M \| --all]` | Lists the jobs run on this machine; `--on M` lists the jobs this machine started on M; `--all` lists the jobs on this machine and this machine's jobs on every approved machine online, asking those machines together and giving each at most 8 seconds. `--json` prints `{"jobs": [...], "skipped": [...]}`. A job has `machine`, `name`, `job`, `cmd`, `label`, `caller`, `state` (`pending`, `running`, `exited`), `code`, `signal`, `reason`, `elapsed_ms`, `created_ms`, `pty`, `first` and `end`. `skipped` names each machine that gave no answer, as `{"machine", "name", "code", "message"}`, with `code` one of `unpaired` (not approved here, or it has not approved this machine: the code compare is not started by a listing), `offline`, `timeout`, `denied` or `error`. A partial answer exits 0 and the same machines are named on stderr, except offline ones |
| `proj jobs logs JOB [-f] [--from OFF \| --tail N] [--raw]` | Prints the output so far, from a byte offset or the last N bytes; `-f` follows it until the job ends |
| `proj jobs attach JOB [--raw]` | Follows the output from the oldest byte kept until the job ends |
| `proj jobs input JOB [--eof]` | Sends this command's stdin to a job started with `-i`; `--eof` then closes the job's input |
| `proj jobs signal JOB SIG` | Sends `INT`, `TERM`, `KILL`, `HUP`, `QUIT`, `USR1` or `USR2` |
| `proj jobs kill JOB` | Sends `TERM`, then `KILL` after a short grace |
| `proj jobs wait JOB [--timeout D]` | Waits and exits with the job's exit code, 124 when `--timeout` passes first, 255 when proj failed |
| `proj jobs forget JOB` | Drops a finished job and its output from the target's table |

### `proj exec policy`

Reads and edits this machine's [exec policy file](#exec-policy-file). It works on the local file only; nothing sent over the network changes it. Each caller `C` is a key id, or the name or fingerprint prefix of a machine this one approved or that already has an entry.

| Command | What it does |
|---|---|
| `proj exec policy show` | Prints the policy in force |
| `proj exec policy mode MODE [--caller C]` | Sets the default mode, or one caller's: `off`, `ask`, `allow-list` or `allow-all` |
| `proj exec policy allow C PATTERN` | Lets caller `C` run commands matching a [pattern](#exec-policy-patterns) |
| `proj exec policy deny C PATTERN` | Refuses commands matching it; deny patterns win in every mode |
| `proj exec policy shell C STRING` | Lets `C` run one exact shell string |
| `proj exec policy rm C [PATTERN]` | Removes one pattern or shell string of `C`, or its whole entry; exits 6 when nothing matched |
| `proj exec policy test C -- ARGV` | Explains what the policy decides for that command (`run`, `ask` or `deny`); exits 4 when it is refused |
| `proj exec policy init --sandbox [--creator KEYID]` | Sets the sandbox default: `allow-all` for approved editors without a prompt, `allow_root` when run as root, and the creator named with `allow-all`. `proj sandbox up` runs it in the box |
| `proj exec policy audit [--tail N]` | The newest N (default 20) entries of the exec audit log |

### `proj shared`

Shared files belong to a project but are not part of the synced tree or the mount. Every approved machine of the project can read them, so they are no place for secrets.

| Command | What it does |
|---|---|
| `proj shared put FILE [--name N] [--tmp \| --keep DUR]` | Shares a file, at most 4 GiB. `--tmp` marks it temporary; `--keep 7d` gives it an expiry |
| `proj shared get NAME\|ID [--to PATH [--force] \| --tmp \| --downloads]` | Pulls a file and prints the path it wrote. The default is the current directory; `--to` is a directory or a file and replaces an existing file only with `--force`, which needs `--to` and cannot be used with `--tmp` or `--downloads`; `--downloads` uses the downloads folder and numbers a taken name; `--tmp` writes under a private path that the running session deletes when it ends |
| `proj shared ls` | Lists the files; on a relay or LAN project it asks the approved machines online together, giving each at most 8 seconds, and never starts a code compare. `--json` prints `{"files": [...], "skipped": [...]}`: a file has `id`, `name` (null when this machine cannot open it), `size`, `blake3`, `scope` (`temp` or `project`), `publisher`, `created`, `expires` and `online`; `skipped` names each machine that gave no answer, as `{"machine", "name", "code", "message"}`, with `code` one of `unpaired` (not approved here, or it has not approved this machine), `offline`, `timeout`, `denied` or `error`. A partial answer exits 0 and the same machines are named on stderr, except offline ones |
| `proj shared rm NAME\|ID` | Removes a file. On a relay or LAN project only the machine that shares a file can remove it: from another machine proj stops before sending, exits with 4 and says to run it on the machine that shares it |
| `proj shared tmp [--name HINT]` | Prints a fresh temporary path that the running session deletes when it ends |
| `proj shared usage` | Objects and bytes shared, how many are temporary, and where they are stored (`store`: `cloud` or `node`); on cloud projects also the retention and whether new files are allowed, and to the owner the plan allowance used. `--json` prints `store`, `objects`, `bytes`, `temp_objects`, `retention`, `object_max`, `objects_max`, `writable`, `account_used` and `account_quota` |
| `proj shared clean` | Removes the temporary files this machine shared |

A path from `--to` or `--downloads` is never cleaned up by proj. `--tmp` and `shared tmp` need the running session on this machine, because that session deletes the path.

- **Relay and LAN projects.** A file stays on the machine that shared it, under `state/shared/<project>/`, and is served while that machine's session runs. It is kept across sessions for as long as the project exists: a relay project is deleted when its host's session ends and is recreated under a new id, so its files go with it, and a LAN project is told apart by its host and its folder or name. Temporary files (`--tmp`) live under `state/shared/<project>/temp/` and go when the session ends, and a file with `--keep` expires on time. A node that starts removes the stores of other relay projects that no node has used for two days and of LAN projects unused for 30 days, never one that a running node holds and never a cloud project's. Relay and LAN names must be file names that every OS accepts. A pull goes to a `.proj~pull-...part` file beside the destination and is renamed into place only when its BLAKE3 hash matches the file's; a file of 64 MiB or more resumes an interrupted pull from that part.
- **Cloud projects.** Each file is sealed on the sending machine (see [shared files](how-it-works.md#shared-files)) and uploaded in parts through the proj server, which stores ciphertext, encrypted names and lifecycle data. Writes need the project owner's active `cache` plan, reads last through its read-only grace period. A project holds at most 1000 files, and the shared bytes count against the owner's cache allowance in a counter of their own. The build cache is not used and stays opt-in. These commands work from a directory linked to the project (`proj link`) without a running session, except `tmp` and `get --tmp`; a machine that has no project key yet waits for a machine that has it to approve it, and `put` and `get` exit 5 until then, with no command to run.
- **Retention.** The project owner sets one retention for the project on the project page of the web dashboard: `keep` (until deleted), `after-session:<n>h|d` (temporary files expire that long after the project's last session closed; other files are kept; the default is `after-session:24h`) or `age:<n>h|d` (every file expires that long after it was shared), up to 3650 days. `--keep DUR` moves one file's expiry within what that retention allows. `proj shared usage` shows the setting.

### Exec policy file

`config/exec-policy.toml` decides what other machines may run here. It is private (mode 0600, refused when group or others can read it), replaced atomically on every edit, and read fresh for each request. A missing file means the default: mode `off`.

```toml
version = 1
mode = "off"                  # off, ask, allow-list or allow-all
prompt_timeout = "120s"       # how long a prompt waits; at most 1d
allow_root = false            # a node running as root refuses requests unless true
cwd_any = false               # allow a working directory outside the project, the home folder included

[limits]
jobs = 4                      # running jobs, all callers
jobs_per_caller = 2
spawns_per_min = 10
wall = "12h"                  # at most 30d
ring = "8M"                   # output kept per job; at most 64M
cpu = ""                      # empty: no limit
mem = ""

[env]
pass = ["PATH", "HOME", "USER", "LOGNAME", "SHELL", "LANG", "LC_*", "TZ", "TMPDIR", "TERM"]
caller = []                   # names a caller may set with --env; never `*` or a glob reaching a refused name

[[caller]]
key = "<base64 key id>"
name = "laptop"
mode = "allow-list"           # overrides the default mode for this caller
allow = ["cargo build **", "git status"]
deny = ["cargo ** --config *"]
shell = ["make clean && make"]
```

A request is decided in this order, and the first refusal ends it: the caller's key is denied; its key is not approved on this machine; on a relay or cloud project it is not on the roster; its effective role (the lower of the roster role and the ceiling approved here, on a LAN project the ceiling) is below editor; the roster flags it as ephemeral or scoped and no `[[caller]]` entry names it; this node runs as root and `allow_root` is false; the mode is `off`; the working directory is outside the project and `cwd_any` is false; the request exceeds the limits; then the deny rules, then the mode: `allow-all` runs it, `ask` prompts, and `allow-list` runs a listed command and prompts for any other. A prompt that nobody can answer (no console, no line client with its input open) is a refusal. Answering a prompt with `A` adds an exact command to the caller's list and, in `ask` mode, moves the caller to `allow-list`; `A` is off while the card does not show the whole command. A prompt left unanswered holds its caller off for a minute, and three rejected or unanswered prompts in ten minutes for an hour.

On Windows the default `pass` list also has `SystemRoot`, `PATHEXT`, `TEMP`, `TMP`, `USERPROFILE`, `COMSPEC`, `ProgramData`, `APPDATA` and `LOCALAPPDATA`. A caller can never set a variable that carries a secret, locates proj or makes a program load code or config the node did not choose, whatever `caller` says: among them `PATH`, `HOME`, `ZDOTDIR`, `XDG_CONFIG_*`, `PAGER`, `EDITOR`, `VISUAL`, `ENV`, `BASH_ENV`, `PROMPT_COMMAND`, `PS4`, `BASH_FUNC_*`, `LD_*`, `DYLD_*`, `GIT_*`, `MAKEFLAGS`, `MFLAGS`, `GNUMAKEFLAGS`, `NPM_CONFIG_*`, `RUSTC`, `RUSTC_WRAPPER`, `RUSTC_WORKSPACE_WRAPPER`, `RUSTFLAGS`, `CARGO_BUILD_*`, `CARGO_ENCODED_RUSTFLAGS`, `CARGO_TARGET_*_RUNNER`, `CARGO_TARGET_*_LINKER`, `CARGO_HOME`, `PYTHONPATH`, `PYTHONSTARTUP`, `PERL5OPT`, `PERL5LIB`, `RUBYOPT`, `RUBYLIB`, `NODE_OPTIONS`, `NODE_PATH`, `JAVA_TOOL_OPTIONS`, `_JAVA_OPTIONS`, `JDK_JAVA_OPTIONS`, `GOFLAGS`, `GOROOT`, `GOPATH`, `GOPROXY`, `OPENSSL_CONF`, `SSL_CERT_FILE`, `SSL_CERT_DIR`, `HTTP_PROXY`, `HTTPS_PROXY`, `ALL_PROXY`, `NO_PROXY`, and any name with `TOKEN`, `SECRET` or `PASSWORD` in it or ending in `_KEY`. Names are compared without case. A `caller` glob that could match one of the named ones, such as `*` or `H*`, makes the file an error.

Every decision is appended to `state/audit/exec.jsonl`, one JSON object per line with the time, kind, side, machine name, command, decision and reason; environment values are never logged. The file rotates at 8 MiB and keeps ten files in all. Revoking or denying a key refuses its new requests and ends its running jobs.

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

[relay]
vouch = "ask"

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
| `cache.size` | size, at least 256 MiB | smaller of 10 GiB and 20% of free space, counting what the cache already holds as free | `join`: blob cache limit; `--cache-size` overrides |
| `mount.macos_backend` | `auto`, `native`, `fskit` | `auto` | macOS `join`: `native` is proj's own FSKit module, `fskit` is macFUSE's FSKit backend. `auto` uses native when the module is installed and `fskit` only when it is not; the others try only that backend. A config file that still says `kext` is read as `auto` with a one-time warning |
| `mount.allow_other` | `true`, `false` | `false` | `join`: same as `--allow-other` |
| `network.all_interfaces` | `true`, `false` | `false` | `host` and `join`: same as `--all-interfaces` |
| `relay.vouch` | `ask`, `auto` | `ask` | `host --cloud`: a sandbox an editor or owner guest creates, which that guest vouches for, is shown as a prompt without a code for a sandbox that guest is creating (`ask`) or approved at once (`auto`). A sandbox this host machine creates is approved over its control socket and never asks. A vouch is never above the voucher's own ceiling and never changes a machine approved already. A host keeps at most 256 approvals and 32 per voucher, and takes at most 4 vouches a minute from one guest. Revoking a guest revokes every machine approved through its vouches |
| `ui.motion` | `full`, `reduced`, `off` | `full` | terminal interface animation |
| `ui.theme` | `auto`, `dark`, `light` | `auto` | terminal interface colours |
| `updates.check` | `true`, `false` | `true` | `host` and `join` print a one-line hint when a newer release exists. The lookup runs in the background at most once a day, with the same GitHub source as `proj update --check`, and nothing is ever installed |
| `build_cache.enabled` | `true`, `false` | `false` | `proj run`, `shell`, `env` and the Builds view use the build cache only when this or `.proj` `enabled` is `true`; `.proj` `enabled` overrides |
| `build_cache.tools` | list of `sccache`, `ccache`, `go`, `gradle`, `maven`, `bazel`, `turbo`, `nx` | detected from the project | same; `.proj` `tools` overrides. On the command line: `proj config set build_cache.tools go,nx` |
| `build.prefer_frust` | `true`, `false` | `true` | `run` and the Builds view use frust instead of plain cargo when it is installed; `.proj` `[build] prefer_frust` overrides |

An unknown key prints a warning once per run and is kept when proj rewrites the file. An invalid value stops the command with exit code 2 and a message naming the file and the key, for example `config.toml: key 'cache.ram_max': cache size must be at least 256 MiB`. A syntax error names the file and line. The file is written atomically with mode 0600 in a 0700 directory, and a symlinked file is written through, so dotfile managers keep working. Reading does not require any particular mode.

## Exit codes

| Code | Meaning |
|---|---|
| 0 | Success |
| 1 | Failure not covered below (for example the listen port is in use) |
| 2 | Usage: bad arguments, project root not a directory, `--connect` without `MOUNTPOINT`, several trusted hosts without `--host`, an invalid config file or value |
| 3 | Environment: FUSE or mount point problems (on macOS, no usable file system module: neither proj's own nor a working macFUSE), `join` on a system other than Linux, macOS or Windows, an unreadable or insecure identity or trust file, a proj Cloud or instabox server that cannot be reached (`join --cloud` without a console first waits about two minutes), a failed `doctor` check |
| 4 | Trust or pairing refused (host key mismatch, pairing declined or timed out, guest revoked), or another permission error, such as a plan that is required, a `machines`, `shared` or `jobs` request that the target or the project's roles refuse (`denied`, `viewer`), `shared rm` of another machine's file, or `exec policy test` for a command the policy refuses |
| 5 | `status` found no running session, or `stop`, `logs`, `pending`, `accept` or `reject` no running host; or `machines live`, `machines show`, `jobs` or `shared` found no session for the project on this machine, or the target machine is offline, or this machine still waits for the project key of a cloud project |
| 6 | `accept` or `reject` named a request that is gone, or `logs` a host that is not detached; `forget`, `trust list`, `trust allow`, `unlink` or `links` matched nothing; or `machines live`, `machines show`, `jobs` or `shared` found no project, machine, job or file to match |
| 10 | `update --check` found a newer release |
| 124 | `proj jobs wait --timeout` passed before the job ended |
| 130 | Interrupted by SIGINT, or stopped by a second signal before a clean shutdown finished |
| 255 | `proj exec` or `proj jobs wait` failed in proj itself, not in the command, or the job ended with no exit code and no signal (see [remote machines](#remote-machines-jobs-and-shared-files)); `exec` and `jobs wait` otherwise exit with the remote command's code, 128 plus the signal that ended it, or 127 when the program never started |

## Terminal interface

`proj` on a terminal opens a full-screen console: in a project directory it opens that project, anywhere else it opens Home. `proj host` and `proj join` open the console on the Sync view with that session running, and `proj dash` opens it on Home. Without a terminal, with `--no-tui` or with `TERM=dumb`, proj uses the [line protocol](#line-protocol) instead, and plain `proj` with no terminal is a usage error.

| Key | View | What it shows |
|---|---|---|
| `1` | Home, or Overview inside a project | Home: sign-in, a new local project, recent projects, activity, machines and invites. Overview: the sync, git, builds and cloud state of the project, plus the network and event cards |
| `2` | Sync | The session state, counters for files, bytes, fetches, commits, merges and refusals, each peer with its path (`lan`, relay or direct) and round trip, and a ledger of every change and notice. Pairing, picking a host and diffs take over the body. A session run by another proj process on this machine shows as attached, read only |
| `3` | Git | A workbench over the project's repository: status with hunk and line staging, log, branches, stash, commit, pull, push, fetch, and GitHub pull requests, issues, workflow runs, releases and review threads through a token (`GH_TOKEN` or `GITHUB_TOKEN`) or the `gh` CLI. Git itself runs as your own `git` |
| `4` | Builds | The tasks found in the project (Cargo, package.json scripts, make targets, Gradle, Go, Bazel), run through the [build cache](#build-cache) with history, a live log, jump to the first error, and the cache card |
| `5` | Machines | The project's machines that are online with what each has free, the jobs running for each, and which machines may run commands here: `m` sets the mode for the selected machine (or the default, on this machine), `n` allows a command pattern, `S` one exact shell string, `x` removes a rule, `r` reads the [exec policy](#exec-policy-file) again. Exec requests from other machines are answered here as well |
| `6` | Jobs | The jobs running here for other machines and the jobs this machine started elsewhere, with the output of the selected one; `i` sends it a line, `E` closes its input, `s` sends a signal, `x` kills it and `D` forgets an ended job. Every action is the op a `proj jobs` command sends |
| `7` | Account | Projects, machines, invites, build cache tokens and the plan of the signed-in account, with share, host, mount, revoke and purge |
| `8` | Help | A keyboard sheet per view, drawn as keycaps from the code that handles the keys, and the settings of the [config file](#central-config-file) |

Global keys:

| Key | Action |
|---|---|
| `1` to `8`, `[` and `]` | Switch view, or step to the previous or next one |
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
| `o` | Host with a LAN front: take the relay front online (needs `proj login`) or offline |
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

Each record is `kind key=value ...`. Values are percent-escaped: any byte that is not a visible ASCII character (a space included), and `%` and `=`, become `%XX`, so a record always splits on spaces.

Records printed as the state changes:

| Kind | Fields |
|---|---|
| `session` | `role`, `pid`, `project`; on a host `root`, `listen`, `host` (the label guests join by, while it serves through proj Cloud) and `online` (`true` or `false`: whether it serves through proj Cloud, alone or beside its LAN front); on a guest `host` (address), `mount` and `mounted`, and `backend` and `inval` once its mount is up; `room` once the session has a place at its project's peer node, and `serves` (server and project id) on a host while it serves through proj Cloud |
| `mounted`, `unmounted` | `path` |
| `peer` | `id`, `name`, `fpr`, `state`, and per state: `sas` (pairing), `done` and `total` (syncing), `since_ms` (disconnected). `peer id=N state=gone` when a peer leaves |
| `pairing` | `peer`, `name`, `sas`, `expires_ms`, `reply` (`accept\|reject` on a LAN host, `accept [viewer\|editor]\|reject\|deny` on a relay host, `confirm yes\|no` on a guest). A relay host adds `fpr`, `ask` and `role`. `pairing state=closed` when the request ends. With `ask=peer` it is a code compare with another machine of the project: `peer` (an id from 2^40 up), `name`, `sas`, `expires_ms`, `fpr`, `role` (`viewer` when the other machine opened the session, else `editor`), `dir` (`in` or `out`) and `reply` (`accept N [viewer\|editor]\|reject N\|confirm yes\|no`); `pairing peer=N ask=peer state=closed` ends it |
| `exec_request` | Another machine asks to run a command here and the policy leaves the decision to the user: `id`, `caller`, `fpr`, `role`, `argv` (a JSON array when `shell=0`, the shell string when `shell=1`), `shell`, `cwd`, `pty`, `stdin` (`1` when the caller can send the job input), `env` (names), `truncated` (`1` when the session cut the request on its way; it can be allowed but not remembered), `limits` (when set), `expires_ms` (Unix ms) and `reply` (`exec allow N [remember]\|exec deny N [forever]`). `exec_request id=N state=closed` ends it |
| `remote` | `jobs` (jobs other machines run here), `incoming` and `outgoing` (end-to-end sessions opened to and by this machine); printed when a count changes |
| `found` | A host seen during discovery: `index`, `label`, `addr`, `fpr`, `paired` |
| `gitclaim` | Guests of a host with a git claim only: `state` (`free`, `held`, `busy` or `off`) and `holder` when busy |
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
| `accept [ID] [viewer\|editor]` | Host: accept the pending pairing (or the one from peer `ID`); on a relay host a role sets the ceiling the machine is approved at. Without an ID it answers the pending pairing, else the oldest `ask=peer` prompt; with an `ask=peer` ID it approves that machine at the role given (default: the `role` of the record) |
| `reject [ID]` | Host: reject it; on a relay host the machine is not prompted for again for 10 minutes, doubling per reject, and the third reject denies it. Also rejects an `ask=peer` prompt |
| `deny [ID]` | Relay host: reject it and deny the machine until `proj trust allow` |
| `confirm yes\|no` (or `yes`, `no`) | Guest: confirm or decline the pairing code; with none of this session's own pending, the oldest `ask=peer` prompt |
| `exec allow N [remember]` | Allow the `exec_request` with id `N` once; `remember` also keeps that exact command for the caller |
| `exec deny N [forever]` | Refuse it; `forever` also denies the caller's key |
| `join N` | Guest: join the host listed in `found index=N` |
| `revoke ID` | Host: revoke the guest with peer id `ID` |
| `release` | Guest: give up the git claim this session holds |
| `online`, `offline` | Host: take the relay front up (needs `proj login`) or end only it; LAN guests stay connected |
| `status` | Print a full report (below) |
| `help` | Print the command list |
| `quit` (or `exit`) | Shut down cleanly |

### Status report

A `session` record carries `version`, `detached` and, for a detached host, `log`. A `host` or `join` that ends with its command (every one but `host --detach`) prints a `lifetime` record (`ends=command`, `text`) after the first `session` record. A session whose stdout is closed stops printing and keeps running.

The `status` command and `proj status` print a full report: `session`, then one `peer` per peer (with `rtt_us`, and `tx`, `rx` and `pending` where known), `pairing`, one `host` per discovered host (same fields as `found`), `stats`, a `guest` record on guests (`hits`, `misses`, `inflight`, `prefetch_done`, `prefetch_total`, `passthrough`, `ram_cap`, `ram_bytes`, `ram_hits`, `ram_misses`, `ram_evictions`), a `gitclaim` record on a guest of a host with a git claim, one `exec_request` per open exec prompt, one `verify` record per open `ask=peer` prompt (the fields of the `pairing` record above), a `remote` record when any of its counts is not zero, the last 20 `notice` records and every `hint`.

`proj status --json` turns each report into one object: `session`, `stats`, `guest`, `pairing` and `remote` become objects, and the repeated kinds become arrays named `peers`, `hosts`, `notices`, `hints`, `exec_requests` and `verifys`. Counters and `true`/`false` fields are JSON numbers and booleans.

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
| `config/identity` | both | The identity: an X25519 secret key and an ML-KEM-768 seed, 104 bytes, see [trust files](#trust-files) |
| `config/peers` | both | The trust file, see [trust files](#trust-files) |
| `config/approved`, `config/denied` | relay host | Guest keys this machine approved or denied, see [trust files](#trust-files) |
| `state/cloud-pins/v3/<project id>` | guest | The server key of a cloud project, pinned on first connect |
| `state/cloud-pins/v3/<account>/<machine id>` | guest | The key of a relay host machine, pinned after the code was compared. `<account>` is the first 16 hex digits of BLAKE3 over the server url and user id |
| `config/identity.v2`, `config/peers.v2` | both | Only after an upgrade from protocol 2: the old identity and trust file, set aside and no longer read |
| `config/exec-policy.toml` | both | What other machines may run here, see [exec policy file](#exec-policy-file); mode 0600, absent until a policy is set |
| `state/audit/exec.jsonl` | both | The exec audit log: the live file and nine older ones of up to 8 MiB each |
| `state/audit/jobs/` | both | One record per running job. The next node to start ends what is left of a job whose node died and logs it as `node-crash` |
| `state/shared/<project>/` | both | Files this machine shares on a relay or LAN project, with their `.offer` records and a `kind` file naming the transport and when a node last used the store; temporary ones are under `temp/` and go when the session ends, and an idle store of a relay or LAN project is removed by the next node that starts |
| `state/shared-tmp/<node>/` | both | Temporary pull paths of one running session (`proj shared get --tmp`, `shared tmp`); the session removes them when it ends and the next start removes those of a dead session |
| `state/shared-spool/` | both | Encrypted copies of uploads read from a stream rather than a file, waiting to upload to a cloud project; each is dropped with its upload. `proj shared put` seals a file as its parts are sent and never copies it here |
| `state/projects/<id>/index.rkyv` | host | Saved index for one project root and, on macOS, the FSEvents resume token. `<id>` is 12 hex digits derived from the canonical root path. Files whose hash the host has not computed yet are saved as pending and stay so until the hasher reaches them |
| `state/projects/<id>/index.rkyv.clean` | host | Written after a clean shutdown and consumed on the next start |
| `state/hosts/<fpr>-N/`, `cache/<fpr>-N/` | guest | The same as `<fpr>/` below for a second and further session with that host at the same time, N from 2 to 16 |
| `state/run/node-<id>.sock` | both | Control socket of the session that runs a project's peer node; the other sessions of the project send their commands there |
| `state/hosts/<fpr>/session.live` | guest | Marker written when a session starts and removed only by the wipe at its end. Finding it at the next start means the earlier session did not end cleanly |
| `state/hosts/<fpr>/overlay/` | guest | Guest-only files for paths the host ignores, for the length of one session |
| `cache/<fpr>/blobs/<xx>/<hash>` | guest | Cached file contents, named by BLAKE3 hash, sharded by its first byte; for one session |
| `cache/<fpr>/tmp/` | guest | Blobs being filled |
| `cache/<fpr>/lru.bin` | guest | Cache recency, used to pick eviction order inside the session |
| `~/.config/proj/config.toml` | both | The [central config file](#central-config-file), see there for the location rules |
| `state/links.json` | both | Directory to cloud project links, see `proj link` |
| `state/update-check` | both | Time and tag of the last `updates.check` lookup |
| `state/skills-notice` | both | The release whose first run last told you that the installed agent skill was outdated |
| `<skill dir>/.proj-install.json` | both | Hashes of the skill files proj installed, in `~/.claude/skills/proj` or `~/.agents/skills/proj` |
| `state/run/host-<id>.sock`, `state/run/guest-<id>.sock` | both | Control sockets used by `status`, `forget`, `exec`, `jobs`, `shared`, `machines live` and `show` and, on a relay host, the `approve` request of `proj sandbox up`, mode 0600, one per running session. `<id>` derives from the project root or mount point. A request is one JSON object per line and the answer is event lines that end with `{"t":"end"}`; a quiet stream gets a keepalive every 10 seconds and is cut after 60 seconds without a line |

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

- Default: 20% of the free space on the filesystem holding the cache directory, at most 10 GiB, measured when `proj join` starts. Blobs a session that did not end cleanly left in the cache directory count as free space, so a low disk does not shrink the cap at every new join.
- `--cache-size SIZE` sets it directly. `SIZE` is a number with an optional unit `K`, `M`, `G` or `T` (also `KB`/`KiB` and so on; all binary multiples, case-insensitive). Decimals are allowed, for example `1.5G`. The minimum is 256 MiB.

When the cache passes its cap, the least recently used blobs are removed until it is at 95% of the cap. Blobs of open files are never removed, and blobs opened in the last 15 minutes go only when nothing else is left. Background warming stops once the cache reaches 90% of the cap.

Staging copies of files being written are anonymous temporary files on the cache filesystem. On a filesystem that supports reflinks (`FICLONE` on Linux, `clonefile` on APFS) they share blocks with the cached version; otherwise they are full copies. `proj doctor` reports which applies.

## Trust files

`config/identity` is 104 bytes: the magic `projid3\0`, the 32-byte X25519 secret key and the 64-byte seed of an ML-KEM-768 key. proj refuses a file of any other length. It is created on first use. The key id is a BLAKE3 hash over the two public keys, and `proj key show` prints its first 8 bytes as the fingerprint.

When proj finds an identity from protocol 2 (a 32-byte file), it renames it to `identity.v2` and `peers` to `peers.v2`, creates a fresh identity and prints the notice "new post-quantum identity: run `proj login` again and re-pair LAN peers". Nothing is deleted, but the old files are never used again. The new identity has a new fingerprint, so `proj login` must be run again and LAN peers must be paired again (or added with `proj trust add`). If `identity.v2` or `peers.v2` already exists with different content, the migration stops with an error and leaves the old files where they are. The notice is shown once; later, `proj doctor` compares the key the server holds for this machine with the new identity and says "run `proj login` again" while they differ, and a connect that finds the host's key unusable or different tells you to run `proj login` again on the host.

`config/peers` has one line per trusted peer:

```
<role> <base64 key id> <base64 public keys> <name> <unix time added>
```

`role` is `host` or `guest`. The public keys are the 1216 bytes of both public keys; a line whose key id is not the hash of its public keys is refused. Names may contain spaces but no control characters. Empty lines and lines starting with `#` are skipped when loading, but proj rewrites the whole file whenever it changes it, so comments do not survive. The file is replaced atomically, and a file larger than 1 MiB or with a malformed line or duplicate key is refused.

To set up trust without pairing (for CI), run `proj key show --export` on each machine, then `proj trust add <host line> --role host` on the guest and `proj trust add <guest line> --role guest` on the host, where each line is the `proj-pub3:` output of the other machine.

Approvals of other machines (relay guests, peer callers, holders of a cloud project's shared key) are kept apart from `peers`, one line per key and scope in `config/approved`:

```
v3 <base64 key id> <viewer|editor> <base64 public keys> <name> <unix time added> <via> [in:<scope>] [until:<unix time>]
```

`via` is `sas` (approved by comparing the code), `local` (approved on this machine, for a sandbox it created) or `vouch:<base64 key id>` (vouched for by that guest). `in:` names where the approval holds, as `#` and a digest: of a cloud project's server and id, or of a relay project's server, owner (the hosting account on the host, the verified host machine on a guest) and name, which a new relay session keeps. A line without `in:` is LAN trust; lines from earlier builds of this release have none, so they count only for LAN peer sessions and a relay or cloud project approves those machines again. `until:` is when a sandbox's approval lapses; a running host renews it while the box is attached, and a lapsed line is dropped on the next write. `config/denied` has one line per denied key, `v3 <base64 key id> <unix time> <name>`, and a deny holds in every scope. A deny always wins over an approval, and `proj trust allow` is the only way to lift it. Both files follow the rules of `peers`: 0600, replaced atomically, malformed lines refused. Writers hold an exclusive lock on `config/approvals.lock` while they read and rewrite them, and a running host notices changes another proj process makes to them.

`config/shared-epochs` records, per cloud project, the highest shared key epoch this machine held and since when: `v1 #<digest of the server and project id> <epoch> <unix time>`. A machine refuses to seal a shared file or start an epoch while the server names an older epoch. The file is 0600 and replaced atomically under the same lock.

If the server restores a database backup that lost its newest epochs, every machine that remembers a newer epoch refuses to seal or rotate. The project's owner recovers each such machine with `proj shared reset-epoch PROJECT [--yes]`, a human recovery step that nothing runs automatically and agents must never run. It asks the server for the project (only the owner's account passes) and for its latest epoch, shows this machine's mark, the server's epoch and that files sealed under the epochs in between can no longer be opened here if they were lost with the restore, and asks `[y/N]`; without a terminal it needs `--yes`. It then lowers only that project's mark to the server's epoch, never raises it, and refuses when the server's epoch is not below the mark or the server cannot be reached. Each reset appends one JSON line (`ts_ms`, `kind` `epoch-reset`, `server`, `project`, `name`, `from`, `to`) to `state/audit/shared.jsonl`, private like `exec.jsonl`. Every other machine of the project keeps its higher mark until the command is run on it too.

## Exec policy patterns

`config/exec-policy.toml` decides what other machines of a project may run here. Allow and deny patterns are split with POSIX quotes and matched one token per argv element; `*` and `?` glob inside one element and a lone `**` takes any number of elements.

- The program token decides which program a pattern can match. A bare name (`git`) matches only an argv[0] without a directory that this machine found through its own `PATH`. A path pattern is compared with the program's canonical path, symlinks resolved, and there `*` never crosses a `/`: `/usr/bin/git` for a program outside the project, `./scripts/test` for one inside it. No bare or absolute pattern ever matches a program inside the project, also when the tree is reached through an alias such as `/System/Volumes/Data/...`. An argv[0] with a `..` component, or one that does not resolve to a file this machine can run, is refused. The canonical file is what runs.
- `A` at a prompt remembers the exact command: by name for a bare argv[0], by its canonical path for one given as a path, and as `./path` inside the project.
- Shells, `env`, `sudo`, `nice`, `timeout`, `xargs`, `watch`, `awk`, interpreters given code and similar wrappers only match fully literal patterns. A shell string (`--shell`) matches only an exact `shell = [...]` entry.
- Deny patterns and the built-in deny list win in every mode. They also look inside the wrappers proj recognises (`env`, `env -S`, `nice`, `timeout`, `stdbuf`, `setsid`, `sudo`, `sh -c` and others) and at the simple commands of a shell string. In `allow-all` this is defence in depth only: variables, `eval`, aliases, functions, scripts and unknown wrappers get past it.
- Allowing a tool that reads project files or config (`cargo`, `npm`, `pip`, `make`, `python`, `node`, or `git` with a repository config the project carries) is the same as `allow-all` for anyone who can edit the project, and on a cloud project for the server, which can change synced files.
- A job that runs git, directly or through a wrapper or shell string, gets this machine's hardened git config as `GIT_CONFIG_COUNT`/`GIT_CONFIG_KEY_n`/`GIT_CONFIG_VALUE_n` (no hooks, no fsmonitor, `safe.bareRepository=explicit`, no `file` or `ext` transport, no submodule recursion) and `GIT_CEILING_DIRECTORIES` set to the folder above the project. Every job gets `LESSSECURE=1`. A caller can never set `GIT_*`.
- `cwd_any = true` is needed for a working directory outside the project, the home folder included. `limits.wall` is at most `30d`.

## Doctor checks

Checks run in this order. A check for another platform is skipped. The macFUSE checks have not been run against a real macFUSE install.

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
| `base mounts` | Windows | Lists the padded bases a running `proj join` of yours owns and the projects attached to each, marking the owner's own project and any not mounted yet; information when there are none. Ending the owner unmounts the base and every project in it |
| `mount point` | Linux, macOS, Windows | The `--mount` path is missing, or an empty directory you own, and not a stale mount; or it is the base of a running `proj join` on Windows. On macOS a lone `.DS_Store` is accepted and removed by `join` |
| `stale mounts` | Linux, macOS | No proj mount on this machine is dead: `ENOTCONN` on Linux, `ENOTCONN` or `ENXIO` on macOS, where mounts are found from the output of `mount` |
| `winfsp` | Windows | The WinFsp library loads (fail otherwise: `proj join` cannot mount); the fix is `winget install WinFsp.WinFsp` |
| `symlinks` | Windows | This account can create symlinks, which needs Developer Mode (warning otherwise: a guest's symlinks are refused on this host) |
| `long paths` | Windows | `LongPathsEnabled` is 1 (information when off: git and build tools may fail on paths over 260 characters) |
| `project volume` | macOS, Windows | The current directory is on a local volume, which proj host needs to see changes (warning on a network volume); information when the volume is case-insensitive, because guests then cannot create names that differ only by case |
| `cache space` | all | At least 2 GiB free under the cache directory; also prints the default cache cap |
| `reflink` | Linux | The cache filesystem supports reflinks (information only) |
| `clonefile` | macOS | The cache volume is APFS, so staging copies are clones (information only) |
| `max_user_watches` | Linux | `fs.inotify.max_user_watches` is at least 524,288, which matters for a Linux host |
| `clock skew` | all | A running session measured less than 1 s between host and guest |
| `git` | all | `git --version` runs; without git on a host, tracked files under ignored paths are not synced |
| `github` | all | The `gh` CLI is installed and signed in to github.com (information when `GH_TOKEN` or `GITHUB_TOKEN` can stand in for it or `gh` is missing; warning when `gh` is signed out and there is no token). No token is read or shown |
| `build cache` | all | Information: `off (opt-in)` until the cache is enabled by `.proj` or the config file, or `disabled by .proj or the config file`. Once enabled it lists the tools detected in the current directory (pass; information when there are none) and warns about those that are not installed |
| `trust files` | all | The config directory, `identity`, `peers`, `approved`, `denied`, `approvals.lock` and `shared-epochs` are private to you |
| `account key` | all | Only when signed in: compares the key the server holds for this machine as host of your relay projects with this machine's identity (warning with the fix "run `proj login` again" when they differ, for example after the identity migration; information `skipped` when the server cannot be reached, and information when the server holds no host key for this machine) |
| `config file` | all | The central config file parses (fail when it does not, warning for unknown keys, information when it does not exist) |
| `server` | all | Information: the cloud url in effect and whether it comes from env, config or the default (fail when the url is invalid) |
| `macOS backend` | macOS | Information: `auto`, or the one backend (`native` or `fskit`) `mount.macos_backend` forces |
| `agent skill` | all | Passes when the proj skill is installed and current for Claude Code or Codex; otherwise information with the fix `proj skills install`, also when an installed skill is outdated |
| `frust` | all | Passes when `fcargo` and `fclippy` are on `PATH`, saying whether `prefer_frust` is on; information when frust is not installed |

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
| `v` | Protocol version (currently 3) |
| `k` | The host key's 16-hex-digit fingerprint |

Guests ignore advertisements with a different protocol version, without a port or without a usable address, and use at most 8 addresses per host, IPv4 first. Link-local IPv6 addresses are skipped.

By default both advertising and discovery skip point-to-point interfaces and interfaces whose names start with `utun`, `tun`, `tap`, `wg`, `ppp`, `ipsec`, `tailscale`, `zt`, `gif`, `stf`, `awdl` or `llw`. `--all-interfaces` includes them. If mDNS is unavailable on your network, start the host with `--no-mdns` and join with `--connect`.
