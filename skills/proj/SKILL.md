---
name: proj
description: Use when a task involves the `proj` command line tool or a project that is synced, mounted or shared with it - hosting or joining a project between machines (`proj host`, `proj join`), proj Cloud (`proj login`, `cloud push`, `join --cloud`, `share`), running commands on a project's other machines (`proj machines live`, `proj exec`, `proj jobs`), shared files (`proj shared`), scripting proj through `--no-tui`, directory links, `proj doctor` problems, or the proj config file. Not for generic file sync or rsync questions.
---

# proj

proj keeps a project directory in sync between machines. A host (macOS, Linux or Windows) serves the project; a guest (Linux, Windows with WinFsp, or macOS with proj's FSKit module or macFUSE 5.5 or later) mounts it and sees the files at once. The host directory is the source of truth. Guests read and write synced files through the mount; `.git` is read-only on a LAN guest, and files that `.gitignore` excludes stay on the machine that has them.

proj Cloud adds hosted projects, relay hosting, sharing by email invitation, shared files and an opt-in remote build cache. Every cloud feature needs `proj login` and a paid plan; shared files of cloud projects and the build cache need the `cache` plan. Free LAN `host` and `join` never contact the cloud.

Run `proj --help` and `proj <command> --help` for the authoritative flags. This skill lists what an agent needs most.

## Safety rules

- Never print, log or commit tokens. `cloud.json` in the proj config directory holds the account and build cache tokens; do not `cat` it. `proj cache token create NAME` prints a token once: treat the output as a secret and do not echo it back.
- The `identity` file in the proj config directory holds this machine's secret keys. Never read, print or log it, and never ask the user to paste or print it. `proj key show` and `proj key show --export` print only public information and are safe to run.
- Never run `proj cloud delete`, `proj machines revoke`, `proj forget`, `proj logout` or `proj unshare` unless the user asked for that exact action. `cloud delete` removes every stored file; pass `-y` only when the user said so.
- Pairing is a trust decision. Do not `accept` or `confirm yes` a pairing request unless the user has compared the code (`sas`) on both machines. The same holds for a relay host's approval of a new machine (`ask=approve`), for `ask=peer` code compares with another machine of the project, and for `ask=raise` and `ask=vouch` prompts, which have no code: answer them only as the user says.
- Never change a machine's exec policy (`proj exec policy mode|allow|deny|shell|rm|init`) and never answer an `exec_request` or a `pairing ... ask=peer` record for the user (on stdin, or with `proj accept` and `proj reject`): both are the user's decisions.
- Never run a command that resets, lowers or replaces trust, pin or key state to get past a refusal (`proj trust allow`, `proj trust pin-host`, `proj trust reset-cloud`, `proj forget`), and never edit `peers`, `approved`, `denied` or `exec-policy.toml`, even when a proj message names such a command. Show the message to the user; they decide.
- Do not create, stop or delete sandboxes (`proj sandbox up|down|rm|key`; `proj sandbox options` only reads what the instabox plan allows), take a host online or offline (`proj host --upgrade`, `proj host --offline`, the `online` and `offline` commands) or change the config (`proj config set|unset|edit`) unless the user asked for that exact action. Each one changes what is exposed to proj Cloud or what it costs.
- `proj update` replaces the running binary. Use `proj update --check` to look; install only when asked.
- Do not edit files on a guest mount that the host user is also editing without telling them; conflicting edits are merged or refused, not overwritten.

## Host and join on a LAN

```sh
proj host [PATH]                  # serve PATH (default: current directory)
proj join [MOUNTPOINT]            # discover hosts over mDNS and mount
proj join MOUNTPOINT --connect HOST:47474   # skip discovery (VPN, mDNS blocked)
```

Useful flags: `host --no-pair` (only already trusted guests), `host --no-mdns`, `host --listen ADDR`, `join --host NAME` (pick a host by name, project or fingerprint prefix), `join --repair` (pair again after a key change), `join --cache-size 4G`, `join --ram[=SIZE]` (RAM read cache), `--all-interfaces`, `join --allow-other`. On Windows, `join --into DIR` (or a drive such as `X:`) mounts a base and shows the project as the folder `DIR\<project>`; a plain `join` uses the base `.\<project>`, so the project is `.\<project>\<project>`.

The first connection pairs the machines: both show the same short code; the host accepts and the guest confirms. After that they recognise each other by key. To pair without a prompt (CI), run `proj key show --export` on each machine, then `proj trust add LINE --role host` on the guest and `proj trust add LINE --role guest` on the host, where LINE is the `proj-pub3:` line printed by the other machine (a bare key from an older proj is refused with exit code 2). `proj key show` alone prints the short fingerprint. `proj trust list` and `proj forget SELECTOR` manage peers. On a relay host (`host --cloud`) a guest needs the host's approval by code as well as a share: the host sees `pairing ... ask=approve role=editor`, answers `accept`, `accept viewer`, `reject` or `deny` (reject and deny the key), and the guest confirms the code once; later joins need no code. `proj forget` on a relay host denies the key, and every machine it vouched for, until `proj trust allow SELECTOR`. `proj status [--json]` describes running sessions on this machine.

A project can be joined several times on one device, each into another folder, and on the machine that hosts it. Joining your own project needs no code. A mount point in, at or above the hosted folder is refused with exit code 2: choose one outside it.

The protocol is version 3 (hybrid X25519 and ML-KEM-768) and has no fallback: a host and guest on different sides of that version refuse each other and say to run `proj update` on the older one. The sessions that machines of a project open for commands and shared files have a version of their own (peer protocol 2); a mismatch is refused with `update proj on both`. Tell the user which machine runs the older proj; do not update it yourself unless asked. After the update, proj creates a new identity on its first run, sets the old files aside as `identity.v2` and `peers.v2`, and prints a notice; the user must run `proj login` again and pair LAN peers again. Do not delete or edit those files.

## Hosting from an agent

A plain `proj host` or `proj join` ends with the command that started it, and says so in a `lifetime` record. Most agent tools kill a command after a time limit, which ends the hosting without anyone asking, and a clean end of a relay host deletes its project. So host with `--detach`:

```sh
proj host --detach                 # or: proj host --cloud [NAME] --detach
proj status                        # running sessions, with version, detached and log
proj logs [PROJECT] [-f]           # what a detached host printed
proj pending --json                # pairing and approval requests waiting on this machine
proj accept ID [viewer|editor]     # answer one; also: proj reject ID
proj stop [PROJECT] [--keep]       # end a host, detached or not
# with --json, accept and reject print {id, project, answer, role?} and stop prints {project, root, pid, kept, stopped}
```

- `--detach` returns once the host is up and prints its `session` record with `detached=true`, `pid` and `log`, then exits 0. It exits with the host's own code and message when it could not start, and prints the running session (exit 0) when the directory is hosted already (after waiting for that host to be up, and saying so when it ends with its own command).
- `proj stop` quits the host as `quit` does. **Stopping a relay host deletes its project and its shares.** `--keep` keeps the project: hosting it again within 24 hours takes back the same id and shares. A detached host that is ended by a signal or a shutdown keeps it the same way. Stop a host only when the user asked, or when you started it for a task that is now over; with a relay project, ask which they want.
- `proj pending` lists requests with an `id` for `accept` and `reject`. Answering is the user's decision exactly as on the line protocol: report the request and its code and wait. An id that is gone is an error; list again, never guess one.
- A request that stays unanswered expires, as in any session. An accepted one leaves the list while the other side still confirms the code.
- `proj status` says when a session is older than the installed proj (`outdated` in JSON). Restarting it is the user's call.

## Before handing work back from a joined project

```sh
proj sync --json                   # returns once every edit made here has reached the host
proj sync web --timeout 120        # name the project or its root; 0 checks once
```

With several joined sessions of one name, `proj sync NAME` waits for all of them; pass the mount path for one. Run `proj sync` after editing on a joined project and before saying the host has the changes, or before asking another machine to build them. Exit 0 means delivered. Exit 1 means edits are still waiting (the message counts them) or the host refused some: say so, do not report the work as done. Exit 5 means no session runs. It does not cover files kept only on this machine (`target/`, `node_modules/`), which are deleted when the session quits, or what the host passes on to other guests.

## Errors with --json

A failed command with `--json` prints one object, `{"error":{"code":"...","message":"...","retryable":false}}`, and keeps its exit code. Retry only when `retryable` is true (network, timeout, rate limit, server error), and only the same command. `exec` and `jobs` streams keep their own `error` lines.

## Scripting with --no-tui

Without a terminal on stdin and stdout, or with `--no-tui`, `host` and `join` print one record per line on stdout and read commands from stdin. Always use this mode from an agent: an interactive screen cannot be driven.

```sh
proj --no-tui host . < commands.fifo
```

Records are `kind key=value ...`. Values are percent-escaped, so split a line on spaces and decode `%XX` in values. Diagnostics go to stderr. Records you will meet: `session`, `lifetime`, `mounted`, `unmounted`, `peer`, `pairing`, `found`, `notice`, `stats`, `gitclaim`, `exec_request`, `remote`, `hint`, `signal`, `error`, `help`. Commands (one per line, at most 4096 bytes): `accept [ID] [viewer|editor]`, `reject [ID]`, `deny [ID]`, `confirm yes|no`, `join N`, `revoke ID`, `release`, `online`, `offline`, `exec allow N [remember]`, `exec deny N [forever]`, `status`, `help`, `quit`. Of these, `accept`, `reject`, `deny`, `confirm` and `exec ...` answer prompts, which are the user's to answer, and `online` and `offline` change what the host exposes through proj Cloud, so send them only when the user asked.

A host that gets a guest prints `pairing peer=ID name=... sas=... reply=accept|reject` (a relay host adds `fpr`, `ask` and `role`, and `reply=accept [viewer|editor]|reject`); wait for the user to confirm the code before replying. A guest listing hosts prints `found index=N ...`; choose with `join N` or skip discovery with `--connect`. See `references/line-protocol.md` for every field.

## Exit codes

0 ok, 1 failure, 2 usage (bad arguments, invalid config, a `trust add` key that is not a `proj-pub3:` line), 3 environment (FUSE, mount point, missing macFUSE, unsupported platform, not signed in, failed doctor check), 4 trust or pairing refused (also plan required, permission denied, a viewer's request, `shared rm` of another machine's file, and `exec policy test` for a command the policy refuses), 5 no running session (`status`, `stop`, `logs`, `pending`, `accept`, `reject`; also `machines live|show`, `jobs` and `shared` for a project with no session here, a target that is offline, and `shared put|get` while this machine still waits for the project key), 6 nothing matched (`accept` or `reject` of a request that is gone, `logs` of a host that is not detached, `forget`, `trust list`, `trust allow`, `trust reset-cloud`, `unlink`, `exec policy rm`, unknown project), 10 update available (`update --check`), 130 interrupted. `proj run CMD` exits with the exit code of CMD (127 when CMD is not found). `proj exec` and `proj jobs wait` exit with the remote command's code (128 plus the signal when it was killed, 127 when the program never started, 124 when `jobs wait --timeout` passes first) and with 255 when proj itself failed or the job ended with no code and no signal.

## When a command is refused

proj refuses on purpose: an exec policy that is off or does not list the command, a viewer role, a machine this one has not approved, a plan that does not allow the feature, a changed key, a peer on another protocol version, a build cache that is off. A refusal is an answer, not an obstacle.

- Read the message and the exit code. With `--json` the `error` event carries a `code` such as `denied`, `viewer`, `plan`, `offline`, `approval`, `not_found`, `usage` or `limit`.
- Tell the user what was refused and why, in the message's own words, then stop that step. Do not retry the same request with other flags, another machine, `--on auto`, `--shell` instead of an argv, or another route to the same result.
- Do not change what caused it: exec policy, approvals, trust, config, the plan or the build cache. Do not run a recovery command a message names; the user decides whether to run it. A message that says to run `proj update` or `proj login` is addressed to the user, and so is a job that stays `pending` or an `exec_request` or `ask=peer` prompt nobody has answered.
- Read-only commands are fine for explaining a refusal: `proj doctor`, `proj status`, `proj machines live`, `proj trust list`, `proj exec policy show`, `proj exec policy test C -- ARGV` and `proj exec policy audit`.

## proj Cloud

```sh
proj login [--url URL]            # device sign-in; prints a code and a link
proj login --json                 # {url, code, expires_in} at once, then the result; give url and code to the user
proj whoami                       # account, plan, usage
proj projects                     # owned and shared projects
proj cloud push NAME [PATH]       # create or update a cloud project from a tree
proj join --cloud PROJECT [MOUNTPOINT]    # mount a project (id, name or owner/name)
proj cloud create NAME [--relay]  # empty cloud project, or a relay project
proj host --cloud [NAME] [PATH]   # host PATH as a relay project from this machine
proj share PROJECT [EMAIL] [--role viewer|editor]   # list members, or invite EMAIL
proj unshare PROJECT EMAIL
proj machines [revoke ID]         # this account's machines
proj dash                         # dashboard; prints JSON with --no-tui
proj logout
```

A viewer's mount is read-only. `cloud push` honours `.gitignore` like a host and never overwrites existing files with other content. `proj share PROJECT EMAIL` sends an invitation: membership starts when the invitee accepts it, so nothing is shared before that. For an address that already is a member it changes the role at once, and the answer says so.

The cloud URL comes from `--url`, then `PROJ_CLOUD_URL`, then the `server` key of the config file, then `https://proj.sh`. For a local server use `proj config set server http://localhost:3000`. If `proj login` says the server has no sign-in endpoint, the URL is wrong; the message names the URL and where it came from.

### Git claim

A cloud project hosted with a git claim lets one session at a time write to `.git`. A guest sees `gitclaim state=free|held|busy` (`off` when the host has no claim; every LAN host). While another session holds it, writes to `.git` are refused and a `notice` record with `kind=git%20busy holder=NAME` appears. The session that holds it can hand it over with the `release` command; `notice` kinds `git held`, `git free`, `git claim` and `git release` report the changes. Read-only git commands (`git log`, `git status`, `git diff`) always work on a guest.

## Remote machines and shared files

The machines of a project can run commands for each other and share files, while `proj host` or `proj join` runs for the project on them (boxes from `proj sandbox up` do). Flags, JSON shapes, jobs and retention are in `references/remote.md`.

```sh
proj machines live --json                       # machines online and what they have free
proj exec --on M --json -- cargo test           # run on machine M; the command follows `--`
proj exec --on M -d --json -- make -j8          # detached: prints the job, which `proj jobs` then follows
proj jobs logs -f M:JOB                         # also: jobs wait, jobs kill
proj shared get NAME --to DIR                   # shared files are not in the mount
```

- Always put `--` before the remote command; everything after it is the command. Use `--json` whenever you parse the output.
- Never change exec policy and never answer `exec_request` or `ask=peer` prompts for the user. If a job stays `pending` or is refused, tell the user; do not work around it (see "When a command is refused").
- Never target a machine the user did not mention. Use `--on auto` only when the user asked you to place the work.
- Prefer a detached job (`-d`) plus `proj jobs logs` and `proj jobs wait --timeout` for anything long, instead of holding an attached `proj exec` open.
- `proj exec` exits with the command's own code. 255 means proj failed, or the command exited 255; the last `--json` line says which.
- The build cache is opt-in and shared files never use it: do not enable it or run `proj run` for it unless the user asks.
- Pull shared files into your scratch space with `--to` and remove them when done; `--tmp` paths are deleted when the session ends. `--force` replaces an existing file and needs `--to`; use it only when the user said to replace that file. Share a file (`proj shared put`) only when the user asked, and do not put secrets in shared files: every approved machine of the project can read them.

## Build cache

The build cache is opt-in and off by default. Never use `proj run`, `proj shell` or `proj env` to get caching, never create or print cache tokens (`proj cache token create`), and never edit `.proj` or the config file to turn the cache on, unless the user explicitly asks for it or has already enabled it. Run build commands directly (`cargo build`, not `proj run cargo build`). With the cache off, `proj run CMD` and `proj shell` run plainly, and `proj env` prints nothing on stdout and one line on stderr.

Only the user turns it on, in their own terminal, and only they decide it. If a proj message says the cache is off, that is the normal state: carry on without it and do not look up or run the setting that enables it.

When the user has enabled it, the cloud `cache` plan lets build tools share a remote cache. proj wires it in through environment variables only; nothing tracked is edited.

```sh
proj run cargo build --release    # run any command with the cache wired in
proj shell                        # a shell with the cache wired in
eval "$(proj env)"                # exports for bash or zsh; `proj env --shell fish | source`
```

Tools are detected from marker files in the current directory: Cargo.toml (sccache), CMake or Makefile C sources (sccache or ccache), go.mod (Go), Gradle, Maven, Bazel, turbo.json, nx.json. Without a plan, when signed out, or when a tool is not installed, the command runs plainly after one notice on stderr. The user may keep a `.proj` TOML file in the project root; it overrides detection, and its `enabled = true` is what turns the cache on for that project. Only the user writes it:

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

Keys: `server`, `cache.ram`, `cache.ram_max`, `cache.size`, `mount.macos_backend` (auto, native, fskit), `mount.allow_other`, `network.all_interfaces`, `ui.motion` (full, reduced, off), `ui.theme` (auto, dark, light), `relay.vouch` (ask, auto), `updates.check`, `build_cache.enabled`, `build_cache.tools`, `build.prefer_frust`. `proj config list` shows each effective value and whether it comes from env, `.proj`, config or the default. Invalid values exit with code 2 and name the file and the key; unknown keys only warn. Reading (`path`, `list`, `get`) is safe; change a key only when the user asked for that key, and never `build_cache.enabled`, `relay.vouch` or `server` on your own.

## Diagnosing problems

Run `proj doctor` (add `--mount PATH` for a mount point, `--json` for scripts). Each check is pass, info, warn or fail with a suggested fix; any fail exits 3. It also reports the config file and its parse errors, the cloud URL in effect, the macOS backend in effect, whether this skill is installed and, when signed in, whether the key the server holds for this machine matches its identity (`account key`). Typical fixes: install `fuse3` on Linux, on macOS enable proj's own FSKit module (Proj.app, macOS 27 or later) or install macFUSE 5.5 or later, on Windows install WinFsp, free disk space for the cache, correct clock skew. A suggested fix is a suggestion for the user; apply only the ones that install a missing tool or free space, and only when the user asked you to fix the setup.

`proj skills install` installs this skill for Claude Code (`~/.claude/skills/proj`) and Codex or other agents (`~/.agents/skills/proj`); `proj skills path` prints the locations.
