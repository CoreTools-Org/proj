# proj line protocol

`proj host` and `proj join` print records on stdout when stdin or stdout is not a terminal, or with `--no-tui`. Format: `kind key=value key=value`. Every value is percent-escaped: anything other than printable ASCII, plus `%`, `=` and the space, becomes `%XX`. Split on spaces, then decode each value.

## Records

| Kind | Fields |
|---|---|
| `lifetime` | `ends=command` and `text`: printed once, right after the first `session` record, by a session that ends with the command that started it (every one but a `host --detach`) |
| `session` | `role` (host or guest), `pid`, `version`, `detached` (`true` or `false`), `log` (the log of a detached host); `project`, `root`, `listen`, `host` (the label guests join by, only while it serves through proj Cloud) and `online` (`true` or `false`: whether it serves through proj Cloud, alone or beside its LAN front) on a host; `host` (address), `mount`, `mounted` on a guest; `backend` and `inval` once a guest mount is up; `room` once the session has a place at its project's peer node, and `serves` (server and project id) on a host while it serves through proj Cloud |
| `mounted`, `unmounted` | `path` |
| `peer` | `id`, `name`, `fpr`, `state`, then `sas` (pairing), `done` and `total` (syncing), `since_ms` and optional `reason` (disconnected). `peer id=N state=gone` when a peer leaves |
| `pairing` | `peer`, `name`, `sas` (absent when no code is compared), `expires_ms`, `reply` (`accept|reject` on a LAN host, `accept [viewer|editor]|reject|deny` on a relay host, `confirm yes|no` on a guest). A relay host adds `fpr`, `ask` (`approve`: a new machine, compare `sas`; `raise`: the roster grants more than the approved ceiling, with `from`; `vouch`: an editor guest vouched for it, with `by`) and `role` (what `accept` approves). `pairing state=closed` ends it. `ask=peer` is a different prompt: another machine of the project opened an end-to-end session and the two users compare the code. Its fields are `peer` (an id that starts at 2^40, so it never clashes with a sync peer), `name`, `sas`, `expires_ms`, `fpr`, `ask=peer`, `role` (what `accept` approves: `viewer` when the other machine opened the session, else `editor`), `dir` (`in` when the other machine opened it, `out` when this one did) and `reply` (`accept N [viewer\|editor]\|reject N\|confirm yes\|no`); it ends with `pairing peer=N ask=peer state=closed` |
| `exec_request` | another machine asks to run a command here and the policy leaves the decision to the user: `id`, `caller` (the name this machine stored for it), `fpr`, `role`, `argv` (a JSON array of the arguments when `shell=0`; the shell string itself when `shell=1`), `shell` (`0` or `1`), `cwd` (`the project root`, `project/REL`, an absolute path or `the home folder`), `pty` (`0` or `1`), `stdin` (`1` when the caller may send the job input while it runs, else `0`), `env` (comma-separated variable names), `truncated` (`1` when the session cut the command, its arguments, `cwd`, `limits` or the variable names on the way to this front end: the request can still be allowed, but `exec allow N remember` is refused for it, since what would be remembered is not what was asked; else `0`), `limits` (present only when the request sets any), `expires_ms` and `reply` (`exec allow N [remember]\|exec deny N [forever]`). `exec_request id=N state=closed` ends it, answered or not |
| `remote` | what this machine does for other machines: `jobs` (their jobs running here), `incoming` and `outgoing` (end-to-end sessions opened to or by this machine). Printed when a count changes |
| `found` | a host seen during discovery: `index`, `label`, `addr`, `fpr`, `paired` |
| `notice` | `ts` (Unix ms), `kind`, and `path` (or `holder` for a git claim notice) |
| `stats` | `files`, `cached_bytes`, `cache_cap`, `fetches`, `commits`, `merged`, `refused`, `tx`, `rx`, `inject_backlog`, `skew_ms` |
| `gitclaim` | `state` (`free`, `held`, `busy`, `off`), `holder` when busy; guests only, and only when the host has a git claim |
| `hint` | `text`; a host prints one when it refuses a guest that runs a proj older than protocol 3, saying to run `proj update` on the guest. A relay host also reports failures that need attention as `hint` records (for example a revoke that could not be saved, or the vouched machines a revoke took down with it), each once |
| `signal` | `number`, `action` (`quit` or `exit`) |
| `error` | `text`, for a command that could not be parsed or delivered |
| `help` | `text` |

Peer `state` values: `waiting`, `discovering`, `handshaking`, `pairing`, `syncing`, `live`, `disconnected`.

Notice `kind` values: `refused`, `merged`, `promoted`, `discarded`, `resynced`, `rules`, `git busy`, `git held`, `git free`, `git claim`, `git release` (the spaces arrive as `%20`), and `local_outputs`: printed once when a joined session is told to quit and the files it keeps only on this machine (`target/`, `node_modules/`), which are deleted with it, are over 50 MB or 1,000 files. That record adds `text` with the count and size; `path` is the mount. The session quits as before.

## Commands on stdin

| Command | Effect |
|---|---|
| `accept [ID] [viewer\|editor]` | host: accept the pending pairing, or the one from peer ID; on a relay host a role sets the ceiling the machine is approved at (default: the `role` of the record). A LAN pairing takes no role. Without an ID it answers the pending pairing, else the oldest `ask=peer` prompt, and with an `ask=peer` ID it approves that machine at the given role (default: the `role` of the record) |
| `reject [ID]` | host: reject it; a machine rejected repeatedly is kept out for longer each time and denied after the third reject. Also rejects an `ask=peer` prompt |
| `deny [ID]` | relay host: deny the machine of the pending prompt (or peer ID) for good; `proj trust allow` lifts it |
| `confirm yes|no` (also `yes`, `no`) | guest: confirm or decline the pairing code. With no code of this session's own pending, it answers the oldest `ask=peer` prompt |
| `exec allow N [remember]` | allow the `exec_request` with id N once; `remember` also keeps that exact command for the caller, so it stops asking |
| `exec deny N [forever]` | refuse it; `forever` also denies the caller's key |
| `join N` | guest: join the host listed as `found index=N` |
| `revoke ID` | host: revoke the guest with peer id ID |
| `release` | guest: give up the git claim this session holds |
| `online`, `offline` | host: take the relay front up (needs `proj login`; a failure prints a `hint` record) or end only it; LAN guests stay connected |
| `status` | print a full report: `session`, `peer`s, `pairing`, `host`s, `stats`, `guest` (hits, misses, inflight, prefetch and RAM cache counters), `gitclaim`, every open `exec_request`, every open `ask=peer` prompt as a `verify` record (the `pairing ... ask=peer` fields), `remote` when any count is not zero, the last 20 `notice`s, every `hint` |
| `help` | print the command list |
| `quit`, `exit` | shut down cleanly |

A command that cannot run prints an `error` record, for example `exec allow 7` when no request 7 is waiting. EOF on stdin does not stop the session; send `quit` or a signal. A session whose stdout is closed stops printing and keeps running, and a signal still ends it. While no console is attached and stdin is closed, a request that the exec policy would put to the user is refused instead of waiting.

Prompts expire: `expires_ms` of an `exec_request` is the Unix time in milliseconds at which it is refused if nobody answered (the policy's `prompt_timeout`, 120 seconds by default). Answering a prompt is the user's decision; an agent that reads these records reports them and does not reply. SIGINT, SIGTERM and SIGHUP ask for a clean shutdown; a second signal exits at once (exit code 130).

## Outside a session

`proj status` asks every running session on this machine for its report; `proj status --json` turns each report into one object (`session`, `stats`, `guest`, `pairing` as objects; `peers`, `hosts`, `notices`, `hints` as arrays). Exit code 5 means no session is running. A session older than the installed proj adds `outdated` (true) and `installed` to its `session` object; the text form says so on stderr.

`proj sync [PROJECT] [--timeout SECONDS]` (default 60, 0 checks once) asks a joined session to deliver every edit made so far and waits: exit 0 when the host has them, 1 when some still wait or were refused, 5 when no session runs. `--json` prints `{"synced":true,"project","role"}` or the error object.

`proj pending` prints one `pending` record for each open request of every host on this machine (`--json`: an array of objects): `id`, `kind` (`pairing`, `peer` for an `ask=peer` code compare, or `exec`), the fields of the matching `pairing` or `exec_request` record, `project`, `root` and `reply`. `proj accept ID [viewer|editor]`, `proj accept ID --remember` (exec only), `proj reject ID` and `proj reject ID --forever` (a relay pairing or an exec request) answer it. An `id` stays the same while its request is open and is never reused; one that is gone exits 6. A guest's own `confirm yes|no` is answered on its stdin only.

`proj host --detach` prints the `session` record of the host it started and exits. That host prints the records above to its log (`proj logs [PROJECT] [-f]`), which keeps its first `session` record and the newest output once it is large. A request the exec policy puts to the user waits in a detached host for `proj accept`. `proj stop [PROJECT] [--keep]` ends a host. A host started by an older proj answers these with an error saying to restart it.
