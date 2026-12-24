Every `proj` command and flag. Config keys, exit codes and files are in [configuration](configuration.md).

## Hosting

A host serves one project directory, which is the source of truth, to guests over the LAN or through proj Cloud.

### proj host

Serves the project at `PATH` (default: the current directory). Runs on macOS, Linux and Windows.

```sh
proj host                    # the current directory, on the LAN
proj host --detach ~/web     # keep running after the command returns
proj host --cloud web ~/web  # as a relay project named web
```

| Flag | Default | Effect |
|---|---|---|
| `--listen ADDR` | `0.0.0.0:47474` | TCP address to listen on. Port 0 picks a free port |
| `--no-pair` | off | Refuse new pairings. Only trusted guests can connect |
| `--no-mdns` | off | Do not advertise over mDNS. Guests use `--connect` |
| `--all-interfaces` | off | Also advertise on VPN and point-to-point interfaces |
| `--cloud [NAME]` | off | Host as a relay project (default name: the directory name). Put `PATH` after `NAME` |
| `--upgrade [NAME]` | off | Also take a running LAN host online as a relay project |
| `--offline [NAME]` | off | Take that relay front down and delete its project |
| `--detach` | off | Return once the host is up and leave it running |

`--cloud` cannot be combined with the four LAN flags. `--upgrade`, `--offline` and `--detach` have these limits:

| Flag | Cannot be combined with |
|---|---|
| `--upgrade` | the four LAN flags, `--cloud`, `--offline`, `--detach` |
| `--offline` | the four LAN flags, `--cloud`, `--upgrade`, `--detach` |

- A directory has one host at a time. A second `proj host` of it fails. A folder inside a mount of the same project is
  refused.
- A password or token in a git remote URL travels with `.git` to every guest. proj warns about it.
- If the directory is already hosted, `--detach` prints that session and exits 0. Read the log with `proj logs`.
- A signal to a detached host releases its relay project instead of deleting it.

`--upgrade` and `--offline` pick a running host by project name or root path, else the one for this directory, else the
only one. LAN guests stay connected and nothing re-pairs.

`--upgrade` needs `proj login`. It reuses a relay project of the same name that this machine left with no host online. It
fails if the name belongs to a cloud project, or to a relay project that has a host online or another host machine.

A relay host (`--cloud`, or after `--upgrade`):

- A guest attaches only when the server lists it as a member and you approved its key. It gets the lower of its member
  role and the level you approve.
- A new machine shows its name, fingerprint, role and code. In the console, `a` approves at that role, `v` as viewer,
  `r` rejects.
- Quitting deletes the relay project, its members and invites, and the directory link. On a terminal, proj then asks
  what to do with sandboxes that use it.
- Without the server's control channel for 60 s, every guest session is cut until a fresh member list arrives.

### proj stop

Stops a host running on this machine, detached or not.

```sh
proj stop            # the host for this directory, else the only one
proj stop web --keep
```

| Argument or flag | Default | Effect |
|---|---|---|
| `PROJECT` | this directory's host, else the only one | Project name or root directory |
| `--keep` | off | Keep the relay project. Hosting it again within 24 hours takes back the same id and shares |

**Stopping a relay host without `--keep` deletes the relay project and its shares.** A host that cannot reach the server
deletes nothing; the server removes the project 24 hours after it disconnected. Exits 5 when no host matches.

### proj logs

Prints the log of a detached host, also after it has ended.

```sh
proj logs web -f
```

| Argument or flag | Default | Effect |
|---|---|---|
| `PROJECT` | this directory's host, else the only one | Project name or root directory |
| `-f`, `--follow` | off | Keep printing until the host ends |

A host that is not detached writes where it was started, and the command exits 6.

### proj pending, accept and reject

Lists and answers the pairing, code compare and exec requests of every host running on this machine.

```sh
proj pending
proj accept 3f9a viewer
proj reject 3f9a --forever
```

| Command or flag | Default | Effect |
|---|---|---|
| `pending` | | Lists open requests, each with an `id` |
| `accept ID` | the role the request shows | Accepts the request. Add `viewer` or `editor` to choose the access |
| `accept --remember` | off | Exec requests only: the caller may run the same command again without asking. Not with a role |
| `reject ID` | | Rejects the request |
| `reject --forever` | off | Also denies a relay guest or an exec caller from now on |

Compare the code on both machines before you accept. `pending` exits 5 with no host running, and using an `id` that is
gone exits 6.

## Joining

A guest mounts the host's project and edits it in place.

### proj join

Connects to a host and mounts its project, on Linux (FUSE), Windows (WinFsp) and, experimentally, macOS.

```sh
proj join                              # pick a host, mount at ./<project>
proj join ~/web --connect 192.168.1.20
proj join --cloud you@example.com/web
```

| Argument or flag | Default | Effect |
|---|---|---|
| `MOUNTPOINT` | `./<project>` | Empty directory to mount on, created if missing |
| `--into DIR` | none | Windows only: mount a base at `DIR` or a drive such as `X:`, with the project at `DIR\<project>` |
| `--connect HOST:PORT` | mDNS discovery | Connect to this address. Port defaults to 47474 and IPv6 goes in brackets |
| `--host NAME` | none | Pick the host by name, project or fingerprint prefix |
| `--repair` | off | Pair again, after a host key change or a failed resume |
| `--allow-other` | off | Let other users access the mount. Linux needs `user_allow_other` in `/etc/fuse.conf` |
| `--cache-size SIZE` | smaller of 10 GiB and 20% of free space | Disk blob cache limit, such as `4G` |
| `--name NAME` | this machine's hostname | Name shown to the host. At most 64 characters, no `/` |
| `--all-interfaces` | off | Also discover hosts on VPN and point-to-point interfaces |
| `--ram[=SIZE]` | off | RAM read cache. Without a size, a quarter of available memory. Overrides `.proj` |
| `--cloud PROJECT` | none | Join a cloud or relay project by id, name or `owner/name` |

`--into` cannot be used with `MOUNTPOINT`. `--cloud` cannot be used with `--connect`, `--host`, `--repair` or
`--all-interfaces`. `--connect` needs `MOUNTPOINT` (or `--into` on Windows).

Which LAN host is used:

1. With `--connect`: no trusted host pairs, one trusted host resumes with its key, several need `--host`.
2. Without it: proj connects on its own when `--host` matches an advertised host, or when the only trusted host appears.
3. Otherwise you choose from the list and compare the pairing code.

Platform behaviour:

- **Linux.** A stale proj mount at the mount point is cleared first.
- **macOS (experimental).** `join` uses proj's FSKit module when `Proj.app` provides it (macOS 27 or later), else
  macFUSE 5.5 or later. Both need macOS 15.4 or later. `mount.macos_backend` in the
  [config file](configuration.md#config-file) can force one.
- **Windows.** A plain `proj join` mounts a base at `./<project>` and shows the project in `./<project>/<project>`,
  because some tools will not run inside a mount point. Passing `MOUNTPOINT` makes the project the mount point itself.

Windows bases:

- A second join into a mounted base adds a folder to it and shows the full console in the second terminal. Diffs open
  only in the owning terminal.
- **Quitting the terminal that owns a base unmounts it and ends every project in it.** Quitting another terminal
  detaches only its project.
- All terminals of one base must run the same proj version.

Sessions:

- **Quitting deletes the files kept only on this machine** (`target/`, `node_modules/` and the like). The console asks
  first when they pass 50 MB or 1,000 files.
- A project can be joined more than once on a device, including the device that hosts it. Each session has its own mount
  and overlay.
- Joining your own project asks for no pairing code. A mount point that overlaps the hosted folder is refused.
- A viewer gets a read-only mount.
- The first join of a relay host machine from an account shows a code to compare with its screen (`y` or
  `confirm yes`).

## Syncing and status

Use these to see what is running and to wait for your edits to arrive.

### proj status

Shows every proj session running on this machine under your user and `PROJ_HOME`.

```sh
proj status
```

No flags of its own. Exits 5 when no session is running. It names any session older than the installed proj, so you can
restart it.

### proj sync

Waits until every edit made on this machine before the call has reached the host.

```sh
proj sync && proj exec --on build-box -- cargo test
proj sync web --timeout 0    # check once
```

| Argument or flag | Default | Effect |
|---|---|---|
| `PROJECT` | this directory's session, else the only one | Project name, root or mount path |
| `--timeout SECONDS` | 60 | How long to wait. `0` checks once |

| Exit code | Meaning |
|---|---|
| 0 | Delivered |
| 1 | Edits still waiting at the timeout, or the host refused some (`proj status` names them) |
| 5 | No running session, or it did not answer |

- Writes, deletes, renames and files still open are covered. Files kept only on this machine are not, and neither is
  what the host passes on to other guests.
- On Windows a file's writes count once it is closed or flushed.
- A name joined more than once waits for all those mounts. A hosting session has nothing to deliver.
- A session running an older proj must be restarted first.

## Output and scripting

On a terminal, `proj` with no command opens the [console](configuration.md#terminal-interface). Without a terminal it is
a usage error.

Two flags work before or after any command:

| Flag | Effect |
|---|---|
| `--no-tui` | Print one status record per line and read commands from stdin. Automatic without a terminal |
| `--json` | Print only the result, as JSON. Never prompts |

`--help` and `--version` work as usual.

### Output forms

Commands that run and exit print in one of three forms.

| Form | When | What you get |
|---|---|---|
| Styled | stdout is a terminal, with none of `--no-tui`, `--json`, `NO_COLOR` or `TERM=dumb` | Cards, tables and progress bars |
| Plain | pipes and scripts | Plain lines. Errors are `proj: MESSAGE` on stderr |
| JSON | `--json` | One document, or one object per line for streams |

Progress and spinners go to stderr. Records and stdin commands for long-running sessions are the [line
protocol](configuration.md#line-protocol). Exit codes are in [exit codes](configuration.md#exit-codes).

### Which commands take --json

| Area | Commands |
|---|---|
| Sessions | `host --detach`, `stop`, `pending`, `accept`, `reject`, `status`, `sync` |
| Account | `login`, `whoami`, `machines` (list, `live`, `show`), `projects`, `share`, `cloud push`, `cache token` (list) |
| Sandboxes | `sandbox up`, `down`, `rm`, `ls`, `options`, `key set`, `key rm` |
| Remote | `exec` (and `exec policy`), `jobs`, `shared` |
| Maintenance | `doctor`, `config list`, `links`, `update`, `bench` |

Any other command exits 2. A failure prints one object on stdout and keeps its exit code:

```sh
proj status --json
# {"error":{"code":"...","message":"...","retryable":false}}   on failure
```

`exec` and the streams of `jobs` report their own failures as `{"t":"error"}` lines.

### JSON output

| Command | Fields |
|---|---|
| any failure | `error`: `code`, `message`, `retryable` |
| `status` | array of sessions: `session` (with `outdated`, `installed` on an old one), `stats`, `peers[]`, `hosts[]`, ... |
| `host --detach` | `session`: `role`, `pid`, `version`, `detached`, `log`, ... |
| `stop` | `project`, `root`, `pid`, `kept`, `stopped` (`false` while still shutting down) |
| `pending` | array: `id`, `kind`, `project`, `root`, `reply` and the request's [record fields](configuration.md#records) |
| `accept`, `reject` | `id`, `project`, `answer`, and `role`, `remember` or `forever` when given |
| `sync` | `synced`, `project`, `role`, `sessions` |
| `login` | first `url`, `code`, `expires_in`, then `signed_in`, `server`, `email` |
| `login --enroll-stdin` | `signed_in`, `server`, `machine`, `ephemeral` |
| `whoami` | `name`, `email`, `server`, `plan` (`name`, `state`, `read_only_until`), `usage` (`storage_*`, `cache_*`) |
| `machines` | array: `id`, `name`, `os`, `arch`, `created_at`, `last_seen_at`, `current` |
| `projects` | array: `id`, `name`, `mode`, `role`, `owner_email`, `storage_bytes`, `host_online`, `created_at` |
| `cache token` | array: `id`, `name`, `created_at`, `last_used_at` |
| `share PROJECT` | `project`, `project_id`, `members[]` (`user_id`, `email`, `role`), `invites[]` (`id`, `email`, `role`) |
| `share PROJECT EMAIL` | `project`, `project_id`, `email`, `role`, `previous_role`, `invited` |
| `cloud push` | `project`, `project_id`, `server`, `path`, `files`, `bytes`, `dirs`, `links`, `unchanged`, `refused`, ... |
| `sandbox up` | `name`, `id`, `project`, `project_id`, `mount`, `cd` |
| `sandbox down`, `rm` | `name`, `id`, `action` (`deleted`, `paused`, `kept`), `machine_revoked` |
| `sandbox ls` | array: `name`, `id`, `state`, `project`, `project_id`, `server`, `proj_version`, `outdated` |
| `sandbox options` | `plan`, `sizes[]`, `templates[]`, `snapshots[]` |
| `sandbox key set`, `rm` | `key` (`saved`, `removed`, `none`), `env_override` |
| `machines live` | `project` (`id`, `name`, `mode`), `nodes[]` |
| `machines show` | `machine_id`, `name`, `os`, `arch`, `caps`, load and memory figures, `exec_mode`, `version` |
| `jobs` | `jobs[]` (`machine`, `job`, `cmd`, `state`, `code`, `signal`, `reason`, ...), `skipped[]` |
| `shared ls` | `files[]` (`id`, `name`, `size`, `blake3`, `scope`, `publisher`, `expires`, `online`, ...), `skipped[]` |
| `shared get`, `tmp` | `path` |
| `shared usage` | `store`, `objects`, `bytes`, `temp_objects`, `retention`, `writable`, `account_used`, `account_quota`, ... |
| `exec policy show` | `path`, `mode`, `limits`, `env`, `callers[]`, `warnings`, ... |
| `exec policy test` | `decision` (`run`, `ask`, `deny`), `explanation` |
| `doctor` | array: `check`, `level`, `detail`, `fix`, `run` (argv of the fix, or null) |
| `config list` | array: `key`, `value`, `source` |
| `links` | array: `path`, `project_id`, `project`, `url`, `linked_unix`, `exists` |
| `update --check` | `current`, `latest`, `available`, `target`, `path` |
| `update` | `updated`, `from`, `to`, `target`, `path` |

`skipped[]` entries have `machine`, `name`, `message` and `code` (`unpaired`, `offline`, `timeout`, `denied`, `error`).

`error.code` is the server's code when it gave one. Otherwise it is one of `usage`, `environment`, `refused`,
`no_session`, `not_found`, `not_signed_in`, `plan_required`, `conflict`, `network`, `timeout`, `protocol`,
`interrupted`, `failed`, `too_many_sessions`, or a code from the table below. `retryable` is `true` for network failures,
timeouts, HTTP 408, 429 and 5xx, and for `offline`, `busy` and `too_many_sessions`.

`exec` and `jobs` print one object per line:

| `t` | Fields |
|---|---|
| `job` | `machine`, `job`, `state` (`pending`, `running`) |
| `out` | `stream` (`out`, `err`, `pty`), `off`, and `text`, or `b64` when not UTF-8 |
| `dropped` | `bytes` lost because the reader fell behind |
| `exit` | `code`, `signal`, `elapsed_ms`, `reason` (`normal`, `killed`, `wall`, `cpu`, `mem`, `node-quit`, `spawn-failed`, `caller-revoked`) |
| `error` | `message`, `code` (`denied`, `viewer`, `plan`, `offline`, `approval`, `not_found`, `ambiguous`, `usage`, `unsupported`, `limit`, `busy`, `exists`, `io`, `protocol`) |

### Sessions without a terminal

A session started from a script or agent ends with its command. To keep a host running, detach it and work it from later
commands.

```sh
proj host --detach --json
proj pending --json
proj accept 3f9a
proj logs -f
proj stop
```

A guest session cannot be detached. Keep its process running, and drive it through the line protocol.

## Trust and keys

Pairing stores each peer's public key, so later connections need no code. See [pairing and
keys](how-it-works.md#pairing-and-keys) and [trust files](configuration.md#trust-files).

### proj key show

Prints this machine's key, creating the identity on first use.

```sh
proj key show
proj key show --export   # give this line to the other machine
```

| Flag | Default | Effect |
|---|---|---|
| `--fingerprint` | on | Print the 16-hex-digit fingerprint. Not with `--export` |
| `--export` | off | Print the `proj-pub3:` public key line that `proj trust add` takes |

### proj trust add

Trusts a key from the other machine without the interactive pairing code.

```sh
proj trust add 'proj-pub3:...' --role host --name workstation
```

| Argument or flag | Default | Effect |
|---|---|---|
| `KEY` | required | The `proj-pub3:` line of `proj key show --export` |
| `--role` | required | What the other machine is: `host` or `guest` |
| `--name NAME` | `<role>-<fingerprint>` | Name to remember it by |

To pair two machines this way:

1. Run `proj key show --export` on both.
2. On the guest, run `proj trust add <host's line> --role host`.
3. On the host, run `proj trust add <guest's line> --role guest`.

Adding a trusted key again replaces its entry. Your own key is refused, and so is a key from an older proj: update the
other machine.

### proj trust list

Lists trusted peers, then the machines a host approved or denied.

```sh
proj trust list
```

Each approval shows `viewer`, `editor` or `denied`, how it was approved and where it holds (a project or the LAN).
Sandbox approvals show when they lapse. Exits 6 when there are none.

### proj trust allow

Lifts the deny on a machine a relay host revoked.

```sh
proj trust allow laptop
```

| Argument | Effect |
|---|---|
| `SELECTOR` | Name, fingerprint prefix (4 or more hex digits) or full key |

The machine is not approved again: the host shows a code the next time it connects. Exits 6 when nothing matched.

### proj trust pin-host

Pins a relay host machine's key for an account, so joins of its projects need no code.

```sh
proj trust pin-host usr_123 mch_456 'proj-pub3:...'
```

| Argument | Meaning |
|---|---|
| `ACCOUNT` | User id of the proj account |
| `MACHINE` | Machine id of the relay host |
| `KEY` | The host's `proj-pub3:` line |

`proj sandbox up` runs this inside a box. A different key already pinned is kept and the command exits 4.

### proj trust reset-cloud

Forgets the key pinned for a cloud or relay project, so the next connect pins the key the server reports.

```sh
proj trust reset-cloud web
```

| Argument | Effect |
|---|---|
| `PROJECT` | Project id, name or `owner/name` |

**Run this only when you know the host was set up again**, because it drops the protection the pin gives. For a relay
project the pin belongs to the host machine, so it applies to every project that machine hosts. Exits 6 when nothing was
pinned.

## Cloud

proj Cloud needs `proj login`. LAN `host` and `join` never use the cloud.

Creating, hosting, uploading to and joining cloud or relay projects, inviting and accepting invites, sandboxes, shared
files and the build cache need a paid plan. `whoami`, `machines`, `projects`, listing members, `unshare` and
`cloud delete` do not.

| Situation | Exit code |
|---|---|
| Not signed in, or server unreachable | 3 |
| A paid plan is required | 4 |
| No such project or machine | 6 |

Hosting and joining through the cloud are `proj host --cloud` ([Hosting](#hosting)) and `proj join --cloud`
([Joining](#joining)). See also [how the cloud works](how-it-works.md#cloud).

### proj login

Signs this machine in by device code: it prints a link and a code, and opens the browser when it can.

```sh
proj login
echo "$KEY" | proj login --enroll-stdin --name ci-box
```

| Flag | Default | Effect |
|---|---|---|
| `--url URL` | `PROJ_CLOUD_URL`, then config `server`, then `https://proj.sh` | Server to sign in to. Later commands reuse it |
| `--enroll-stdin` | off | Read a single-use enrollment key from stdin instead of using a browser |
| `--name NAME` | this machine's hostname | Name of this machine in the account |

- `PROJ_ENROLL_TOKEN` also supplies an enrollment key.
- An enrolled machine is ephemeral: the server deletes it after 24 hours disconnected.
- `--json` prints `{"url","code","expires_in"}` first, then the result, and opens no browser.

### proj logout

Revokes this machine on the server and removes the stored account.

```sh
proj logout
```

If the server cannot be reached, revoke the machine from another one with `proj machines revoke`.

### proj whoami

Shows the signed-in account, plan and usage.

```sh
proj whoami
```

### proj machines

Lists the account's machines, with the current one marked.

```sh
proj machines
proj machines revoke build-box
```

| Command | Effect |
|---|---|
| `machines revoke ID` | Revokes a machine by id, id prefix (4 or more characters) or name. Revoking this one signs you out |

For the machines online in one project, see [`machines live` and `show`](#proj-machines-live-and-show).

### proj projects

Lists the cloud projects you own and those shared with you.

```sh
proj projects
```

### proj cloud create

Creates a cloud project, or with `--relay` a project that one of your machines hosts.

```sh
proj cloud create web
proj cloud create web --relay
```

| Flag | Default | Effect |
|---|---|---|
| `--relay` | off | The cloud only relays. The server deletes the project after 24 hours without a host |

### proj cloud delete

Deletes a cloud project and its stored files. Owner only.

```sh
proj cloud delete web
```

| Flag | Default | Effect |
|---|---|---|
| `-y`, `--yes` | off | Delete without asking. Required without a terminal |

**This cannot be undone from the CLI.** Without `--yes` you must type the project's name.

### proj cloud push

Creates a cloud project (or reuses it) and uploads a tree, honouring `.gitignore` like a host.

```sh
proj cloud push web ~/web
```

| Argument | Default | Effect |
|---|---|---|
| `NAME` | required | Project name |
| `PATH` | current directory | Tree to upload |

- It needs no mount.
- A file that already exists with other content is reported, never overwritten. The command exits 1 if anything
  conflicts, is refused or fails.
- It links the directory to the project.

### proj share

Lists a project's members, or invites an email address.

```sh
proj share web
proj share web sam@example.com --role editor
```

| Argument or flag | Default | Effect |
|---|---|---|
| `PROJECT` | required | Project id, name or `owner/name` |
| `EMAIL` | list members | Address to invite |
| `--role` | `viewer` | `viewer` or `editor` |

Access starts when the invitee signs in with that address and accepts, which needs a paid plan on their account. An
invitation expires after 7 days. An existing member changes role at once.

### proj unshare

Removes a member, or withdraws an invitation.

```sh
proj unshare web sam@example.com
```

Exits 6 when the address has no access.

### proj dash

Opens the console on the account dashboard: projects, machines, invites and live sessions.

```sh
proj dash
```

With `--no-tui` or without a terminal it prints one JSON document.

## Sandboxes

A sandbox is an instabox box with a cloud or relay project mounted in it. Your instabox key stays on this machine and
never goes to proj Cloud.

### proj sandbox key

Stores, removes or checks the instabox API key.

```sh
proj sandbox key set      # hidden prompt, or pipe the key on stdin
proj sandbox key status
```

| Command | Effect |
|---|---|
| `key set` | Checks and stores the key in a private file. A rejected key is not saved |
| `key rm` | Removes the stored key |
| `key status` | Shows where the key comes from, the account and the allowed sizes. Exits 6 with no key |

`INSTABOX_API_KEY` overrides the stored key.

### proj sandbox up

Creates a box that mounts a project, or sets up again a box proj made.

```sh
proj sandbox up web --cd
proj sandbox up web --template agent-browser --vcpus 2 --mem-mib 4096
proj sandbox up --name proj-web    # set up an existing box again
```

| Argument or flag | Default | Effect |
|---|---|---|
| `PROJECT` | the directory's linked project | Project id, name or `owner/name` |
| `--name NAME` | `proj-<project>` | Box name: lowercase letters, digits and `-`, at most 48 |
| `--mount PATH` | `~/<project>` | Mount point in the box |
| `--cd` | off | Start new shells in the mount point |
| `--vcpus N` | plan's default size | Virtual CPUs. Needs `--mem-mib` |
| `--mem-mib MIB` | plan's default size | Memory. Needs `--vcpus` |
| `--template TEMPLATE[@VERSION]` | `agent-browser`, latest | Built-in template to start from |
| `--snapshot SNAPSHOT` | none | One of your ready snapshots, by id or name. Not with `--template` |
| `--auto-suspend SECONDS` | none | Suspend after this long idle. Not on the free plan |
| `--max-run MINUTES` | none | Stop after this long. Not on the free plan |

`up` checks the size, template or snapshot before creating anything, and names the valid choices when it exits 2.
`--template` and `--snapshot` are refused for a box that exists.

It then installs this proj version, signs the box in with a single-use key limited to this project, and runs
`proj join --cloud` as the `proj-join` service.

- The box gets at most editor access.
- Machines that the box approves as editors can run commands in it without a prompt.
- For a relay project the box is approved by this machine when it is the host. Otherwise the host approves it, at once
  only with `relay.vouch = auto`.
- This machine must have joined a relay project once to verify its host.
- A LAN-only host of the project cannot take a box. On a terminal `up` offers `proj host --upgrade`; only `y` or `yes`
  accepts.
- A failed box is kept. Run `up --name` again, or delete it.

The service restarts after a failure, but not after a usage, access or missing-project error. Run `up --name` again
to bring a box made by an older proj up to date.

### proj sandbox options

Shows the sizes, templates and ready snapshots a new box can start from on your instabox plan.

```sh
proj sandbox options
```

It needs the stored key and changes nothing. The first size listed is the plan default.

### proj sandbox ls

Lists the boxes proj made, with state, project and proj version.

```sh
proj sandbox ls
```

It marks outdated boxes. Exits 6 when there are none (exit 0 with JSON output).

### proj sandbox down

Stops proj in a box, then deletes, pauses or keeps the box.

```sh
proj sandbox down proj-web --pause
```

| Flag | Default | Effect |
|---|---|---|
| `--delete` | off | Delete the box and revoke its machine |
| `--pause` | off | Suspend the box. It can reconnect for 24 hours |
| `--keep` | off | Leave it running |
| `-y`, `--yes` | off | Delete without typing the name. Required without a terminal |

`--delete`, `--pause` and `--keep` exclude each other. With none of them, a terminal asks and otherwise the box is kept.
Boxes proj did not make are refused.

### proj sandbox rm

Deletes a box and revokes its machine, so a copy of its token stops working.

```sh
proj sandbox rm proj-web
```

| Flag | Default | Effect |
|---|---|---|
| `-y`, `--yes` | off | Delete without typing the name. Required without a terminal |

If the machine cannot be revoked, proj prints the `proj machines revoke` command to run.

## Build cache

The build cache shares compiled outputs between machines through proj Cloud. It is off until you turn it on.

```sh
proj config set build_cache.enabled true    # every project
printf '[cache]\nenabled = true\n' > .proj  # one project
```

While it is off, `run` and `shell` run plainly and `env` prints nothing. It needs sign-in and the `cache` plan, else
commands run uncached after a notice. [`.proj` keys](configuration.md#the-proj-file) pick tools and the namespace.

Tools are detected from the current directory and wired through environment variables. No tracked file is edited.

| Marker | Tool wired in |
|---|---|
| `Cargo.toml` | sccache |
| `CMakeLists.txt`, `meson.build`, `configure.ac`, or a `Makefile` with C sources | sccache, else ccache |
| `go.mod` | proj's Go cache program (`GOCACHEPROG`), with `-trimpath` added to `GOFLAGS` |
| `build.gradle`, `settings.gradle` (and `.kts`) | Gradle HTTP build cache |
| `pom.xml` | Maven build cache. Needs the Maven build-cache extension |
| `WORKSPACE`, `MODULE.bazel`, `.bazelversion` | Bazel remote cache |
| `turbo.json` | Turborepo |
| `nx.json` | Nx |

The server keeps each distinct output once per account, and accounts never share content. Entries unread for 14 days, or
never downloaded within 7, are removed nightly. Over quota, the least useful entries go first.

### proj run

Runs a command with the build cache wired in when it is enabled.

```sh
proj run cargo build --release
proj run -- zsh             # a whole session, like proj shell
```

| Flag | Default | Effect |
|---|---|---|
| `--plain` | off | Never wrap the output, even on a terminal |

- On a terminal, known build tools get a progress view. In pipes the output is the tool's own.
- With frust installed (`fcargo` and `fclippy` on `PATH`), rust commands go through it. Set `FRUST_BYPASS` or
  `build.prefer_frust = false` to stop that.

### proj shell

Starts a shell with the build cache set for the whole session.

```sh
proj shell
```

- zsh, bash and fish get session-only functions that route installed build tools through `proj run`. Your rc files are
  read first and not modified.
- `command cargo` runs the real tool. So does `PROJ_WRAP=0`, or a pipe.
- Subcommands that run your own program, such as `cargo run` or `go run`, are not wrapped.
- `sh`, `dash` and shells started with arguments get the environment only.

### proj env

Prints the cache exports for the current directory, for direnv.

```sh
eval "$(proj env)"
proj env --shell fish | source
```

| Flag | Default | Effect |
|---|---|---|
| `--shell SHELL` | from `$SHELL` | `bash`, `zsh` or `fish` |

### proj cache token

Lists, creates or revokes build cache tokens.

```sh
proj cache token
proj cache token create ci
proj cache token revoke ci
```

| Command | Effect |
|---|---|
| `token` | Lists tokens |
| `token create NAME` | Creates a token and shows it once |
| `token revoke ID` | Revokes by id, id prefix or name. Exits 6 when none matches |

The enabled cache creates its own token on first use.

## Remote commands

Every machine running `proj host` or `proj join` can report its load and run commands for the project's other machines,
over end-to-end encrypted sessions. **Nothing runs unless the target's exec policy allows it; the default is off.**

These commands find the project from `--project`, else the running session holding the current directory. They need that
session on this machine. See [how it works](how-it-works.md#remote-commands-and-shared-files).

Both machines must run the same protocol versions. If they differ, run `proj update` on both.

### proj machines live and show

Shows the project's online machines and their load, or one machine's own report.

```sh
proj machines live
proj machines show build-box
```

| Command or flag | Default | Effect |
|---|---|---|
| `live` | | Id, name, OS, CPUs, memory, jobs and exec mode of each machine |
| `show M` | | Asks machine `M`: id, unique name, or a 4+ character id or fingerprint prefix |
| `--project PROJECT` | from the current directory | Project name or id, on either command |

### proj exec

Runs a command on another machine of the project and follows its output.

```sh
proj exec --on build-box -- cargo test
proj exec --on auto --os linux -d -- make release
```

| Flag | Default | Effect |
|---|---|---|
| `--on M\|auto` | required | Target machine, or `auto` to let proj choose |
| `--os OS` | any | With `auto`: `linux`, `macos` or `windows` |
| `--arch ARCH` | any | With `auto`: `x86_64` or `aarch64` |
| `--include-self` | off | With `auto`: this machine may take the job |
| `-d`, `--detach` | off | Print `MACHINE:JOB` and return. Not with `-i` |
| `-i`, `--interactive` | off | Send your stdin to the job |
| `--pty` | off | Run on a pseudo-terminal. Not on Windows targets |
| `--cwd REL` | your place in the project | Working directory relative to the project root |
| `--env K=V` | none | Set a variable the target's policy allows. Repeatable |
| `--label L` | none | Label shown in job lists |
| `--timeout D` | target's limit | Wall-clock limit such as `30m` |
| `--cpu D` | target's limit | CPU time limit such as `10m` |
| `--mem SIZE` | target's limit | Memory limit such as `2G`. Linux and Windows targets |
| `--shell STRING` | none | One shell line instead of an argv. Runs unprompted only if the policy lists it exactly |
| `--raw` | off | Keep escape sequences on a terminal |
| `--project PROJECT` | from the current directory | Project name or id |

Everything after `--` is the argv; no shell reads it. `--on auto` picks a machine you have approved, with exec on and a
free slot, preferring the most free CPU. A viewer can only use it with `--include-self`.

A job runs as the target's user with only the variables its policy passes or lets you set. Naming this machine in `--on`
runs the job here under the same policy, without a prompt.

| Exit code | Meaning |
|---|---|
| command's own | The command ran and exited |
| 128 + signal | A signal ended it |
| 127 | The program never started |
| 255 | proj failed, or the job ended without a code |

With `--json`, the output is one [event object](#json-output) per line.

### proj jobs

Lists jobs. A job belongs to the machine it runs on.

```sh
proj jobs
proj jobs --all
```

| Flag | Default | Effect |
|---|---|---|
| `--on M` | this machine's jobs | Jobs this machine started on `M` |
| `--all` | off | Jobs here, plus this machine's jobs on every approved machine online. Not with `--on` |
| `--project PROJECT` | from the current directory | Project name or id, also for the subcommands below |

- Interrupting `exec` or `attach` only detaches. A job ends when it exits, hits a limit, is killed, its caller is
  revoked or the target's proj quits.
- A target keeps at most 64 jobs, a finished one for an hour.
- Output is kept in a ring, 8 MiB by default and 64 MiB at most. A slow reader loses the oldest output.
- `--all` names the machines that did not answer.

A job reference is `MACHINE:HEX`, as `exec -d` prints it, or an unambiguous hex prefix.

### proj jobs logs and attach

Prints or follows a job's output.

```sh
proj jobs logs build-box:3fa1 -f --tail 4096
proj jobs attach build-box:3fa1
```

| Command or flag | Default | Effect |
|---|---|---|
| `logs JOB` | | Prints the output so far |
| `-f`, `--follow` | off | Follow until the job ends |
| `--from OFF` | oldest kept | Start at this byte offset |
| `--tail N` | off | Start at the last `N` bytes. Not with `--from` |
| `attach JOB` | | Follows from the oldest byte kept until the job ends |
| `--raw` | off | Keep escape sequences, on either command |

### proj jobs input, signal, kill, wait and forget

Steers a running or finished job.

```sh
echo yes | proj jobs input build-box:3fa1 --eof
proj jobs wait build-box:3fa1 --timeout 10m
```

| Command or flag | Effect |
|---|---|
| `input JOB` | Sends your stdin to a job started with `-i` |
| `input --eof` | Closes the job's input afterwards |
| `signal JOB SIG` | Sends `INT`, `TERM`, `KILL`, `HUP`, `QUIT`, `USR1` or `USR2` |
| `kill JOB` | Sends `TERM`, then `KILL` after a short grace |
| `wait JOB` | Exits with the job's code; 255 when proj failed |
| `wait --timeout D` | Exits 124 if the job is still running after `D` |
| `forget JOB` | Drops a finished job and its output from the target |

On Windows targets only `INT`, `TERM` and `KILL` work.

### proj exec policy

Shows and edits who may run what on this machine.

```sh
proj exec policy mode allow-list --caller laptop
proj exec policy allow laptop 'cargo test **'
proj exec policy test laptop -- cargo test -p web
```

A caller `C` is a key id, or the name or fingerprint prefix of an approved machine or a policy entry. Changes are local:
nothing sent over the network edits the policy. The file, pattern syntax and decision order are in [exec
policy](configuration.md#exec-policy).

| Command or flag | Effect |
|---|---|
| `show` | Prints the policy in force |
| `mode MODE` | Sets the default mode: `off`, `ask`, `allow-list` or `allow-all` |
| `mode --caller C` | Sets the mode for one caller instead |
| `allow C PATTERN` | Lets `C` run commands matching the pattern |
| `deny C PATTERN` | Refuses them. Deny patterns always win |
| `shell C STRING` | Lets `C` run one exact shell string |
| `rm C [PATTERN]` | Removes a pattern or string, or the whole entry. Exits 6 when nothing matched |
| `test C -- ARGV` | Says whether it would `run`, `ask` or `deny`. Exits 4 on deny |
| `init --sandbox` | Lets approved editors run anything unprompted. `sandbox up` runs it in a box |
| `init --creator KEYID` | Names the machine that created the box in that policy |
| `audit` | Prints the newest audit log entries |
| `audit --tail N` | How many entries (default 20) |

## Shared files

Shared files belong to a project but are not in the synced tree or the mount. **Every approved machine of the project
can read them, so do not share secrets.**

```sh
proj shared put build.tar --keep 7d
proj shared get build.tar --to ~/Downloads
```

`--project PROJECT` works on every command here (default: the session or link around the current directory).

Where a file lives depends on the project:

| Project | Storage | Lifetime |
|---|---|---|
| LAN or relay | On the machine that shared it, served while its session runs | As long as the project exists |
| Cloud | Encrypted on the sending machine, stored on the proj server | The owner's retention setting |

- **A relay project ends with its host's session, and its shared files go with it.**
- proj also [removes idle LAN and relay stores](configuration.md#what-proj-deletes-on-its-own).
- Cloud writes need the owner's active `cache` plan; reads last through its read-only grace period. A project holds at
  most 1,000 files, counted against the owner's cache allowance.
- Cloud projects work from a linked directory without a session, except for temporary paths. A machine without the
  project key waits for one that has it to approve it.
- The owner sets retention on the web dashboard: `keep`, `after-session:<n>h|d` (default `after-session:24h`) or
  `age:<n>h|d`, up to 3650 days.

See [shared files](how-it-works.md#remote-commands-and-shared-files).

### proj shared put

Shares a file of at most 4 GiB.

```sh
proj shared put report.pdf --name q4.pdf --keep 30d
```

| Flag | Default | Effect |
|---|---|---|
| `--name N` | the file's name | Shared name |
| `--tmp` | off | Temporary. LAN and relay: goes when your session ends. Cloud: per retention. Not with `--keep` |
| `--keep DUR` | none | Keep it this long, such as `7d`. Cloud retention limits it |

### proj shared get

Downloads a shared file and prints the path it wrote.

```sh
proj shared get q4.pdf --downloads
```

| Argument or flag | Default | Effect |
|---|---|---|
| `NAME\|ID` | required | Name, id or unique prefix |
| `--to PATH` | current directory | File or directory to write |
| `--force` | off | Replace an existing file. Needs `--to` |
| `--tmp` | off | Private path the running session deletes when it ends |
| `--downloads` | off | Downloads folder; a taken name gets a number |

`--to`, `--tmp` and `--downloads` exclude each other. proj never deletes a file written with `--to` or `--downloads`. On
LAN and relay, a file of 64 MiB or more resumes an interrupted download.

### proj shared ls

Lists the shared files.

```sh
proj shared ls
```

On LAN and relay projects it asks approved machines that are online and names those it skipped. A partial list exits 0.

### proj shared rm, tmp, usage and clean

Manages shared files and temporary paths.

```sh
proj shared tmp --name out.log
proj shared usage
```

| Command or flag | Effect |
|---|---|
| `rm NAME\|ID` | Removes a file. On LAN and relay only the machine sharing it can (else exit 4) |
| `tmp` | Prints a fresh temporary path the running session deletes when it ends |
| `tmp --name HINT` | File name for that path |
| `usage` | Objects and bytes shared; on cloud also retention and, for the owner, plan allowance used |
| `clean` | Removes the temporary files this machine shared |

### proj shared reset-epoch

A recovery step for after the server lost data: lowers this machine's shared key epoch mark to the server's.

```sh
proj shared reset-epoch web
```

| Argument or flag | Default | Effect |
|---|---|---|
| `PROJECT` | required | Cloud project, owner only. Do not also pass `--project` |
| `-y`, `--yes` | off | Do not ask. Required without a terminal |

**Run this only as a person, never from an agent or script.** The mark stops a server with an older epoch from making
this machine seal with a key that a removed machine may hold.

- Use it only when machines refuse to share or rotate after the server restored a backup. Run it on each one.
- It asks first, only lowers that project's mark, and logs to `state/audit/shared.jsonl`.
- **Files sealed in the lost epochs may no longer open on this machine.**

## Maintenance

Updating, checking and configuring proj on this machine.

### proj update

Installs the latest release over the running binary, after checking the release's signed manifest.

```sh
proj update --check
proj update --version 0.4.0
```

| Flag | Default | Effect |
|---|---|---|
| `--check` | off | Print current and latest versions, install nothing. Exits 10 when an update exists. Not with `--version` |
| `--version VERSION` | latest | Install this release. An older one is a deliberate downgrade |

- It downloads from `github.com/CoreTools-Org/proj` releases with the system `curl` and `tar`.
- A release without a valid Ed25519 and ML-DSA-65 signed manifest is not installed. See
  [SECURITY.md](../SECURITY.md#threat-model).
- When proj runs from `Proj.app`, the whole app is replaced.
- It never runs `sudo`. A binary in a read-only directory or owned by a package manager is left alone (exit 3).
- Running sessions keep the old version until restarted.

### proj doctor

Checks the environment and prints a fix for each problem.

```sh
proj doctor --mount ~/web
```

| Flag | Default | Effect |
|---|---|---|
| `--mount PATH` | none | Also check this mount point |
| `--allow-other` | off | Check the requirements of `join --allow-other` |

Exits 3 if any check fails. See [doctor checks](configuration.md#doctor-checks).

### proj config

Reads and changes the [config file](configuration.md#config-file). Precedence: flag, `.proj`, config, default.

```sh
proj config set build_cache.enabled true
proj config list
```

| Command | Effect |
|---|---|
| `path` | Prints the file's path |
| `get KEY` | Prints the file's value, or the default when unset |
| `set KEY VALUE` | Validates and stores it. A rewrite drops comments |
| `unset KEY` | Removes the key |
| `list` | Every key, its effective value and its source |
| `edit` | Opens `$VISUAL` or `$EDITOR` (else `vi`, or `notepad` on Windows), then validates |

An invalid value exits 2 and changes nothing. After `edit`, an invalid file is saved as you left it.

### proj skills

Installs the proj skill, a guide for AI coding agents that is built into the binary.

```sh
proj skills install
proj skills path
```

| Command | Effect |
|---|---|
| `install` | Writes the skill for each agent whose directory exists |
| `uninstall` | Removes it, from both locations by default |
| `path` | Shows each location and whether it is installed, outdated or modified |

These flags work on `install` and `uninstall`:

| Flag | Default | Effect |
|---|---|---|
| `--claude` | off | `~/.claude/skills/proj` |
| `--codex` | off | `~/.agents/skills/proj`, for Codex and other agents |
| `--all` | off | Both locations |
| `--force` | off | Also overwrite or remove files you edited |

Without `--force`, edited files are kept and the command exits 1. proj does not refresh an installed skill after an
update: run `install` again.

### proj link, unlink and links

Records which cloud project a directory belongs to, on this machine only.

```sh
proj link you@example.com/web ~/web
proj links
```

| Command | Effect |
|---|---|
| `link PROJECT [PATH]` | Links `PATH` (default: current directory). Needs `proj login` |
| `unlink [PATH]` | Removes the link on exactly `PATH`. Exits 6 when it has none |
| `links` | Lists links and marks missing directories. Exits 6 when empty (0 with JSON) |

A directory belongs to the link on its nearest ancestor. `cloud push`, `host --cloud` and `join --cloud` record links
themselves.

### proj completions

Prints a completion script for `bash`, `zsh`, `fish`, `powershell` or `elvish`.

```sh
proj completions zsh > "${fpath[1]}/_proj"
proj completions fish > ~/.config/fish/completions/proj.fish
```

`proj completions --help` shows where each shell expects the script.

### proj forget

Removes a paired peer from the trust file and drops its live session.

```sh
proj forget laptop
```

| Argument | Effect |
|---|---|
| `SELECTOR` | Peer name, fingerprint prefix (4 or more hex digits) or full key |

- On a guest, forgetting the host of a running join unmounts it.
- **On a relay host it also denies the key, and every machine it vouched for,** until `proj trust allow`. A machine
  never approved can be denied by its full key.
- Exits 6 when nothing matched.

### proj bench

Runs local micro-benchmarks. It is hidden from `--help`.

```sh
proj bench --quick
```

| Flag | Default | Effect |
|---|---|---|
| `--path PATH` | current directory | Tree to scan |
| `--quick` | off | Shorter runs |
