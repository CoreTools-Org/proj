# proj line protocol

`proj host` and `proj join` print records on stdout when stdin or stdout is not a terminal, or with `--no-tui`. Format: `kind key=value key=value`. Every value is percent-escaped: anything other than printable ASCII, plus `%`, `=` and the space, becomes `%XX`. Split on spaces, then decode each value.

## Records

| Kind | Fields |
|---|---|
| `session` | `role` (host or guest), `pid`; `project`, `root` and `listen` on a host; `host` (address), `mount`, `mounted` on a guest; `backend` and `inval` once a guest mount is up |
| `mounted`, `unmounted` | `path` |
| `peer` | `id`, `name`, `fpr`, `state`, then `sas` (pairing), `done` and `total` (syncing), `since_ms` and optional `reason` (disconnected). `peer id=N state=gone` when a peer leaves |
| `pairing` | `peer`, `name`, `sas`, `expires_ms`, `reply` (`accept|reject` on a host, `confirm yes|no` on a guest). `pairing state=closed` ends it |
| `found` | a host seen during discovery: `index`, `label`, `addr`, `fpr`, `paired` |
| `notice` | `ts` (Unix ms), `kind`, and `path` (or `holder` for a git claim notice) |
| `stats` | `files`, `cached_bytes`, `cache_cap`, `fetches`, `commits`, `merged`, `refused`, `tx`, `rx`, `inject_backlog`, `skew_ms` |
| `gitclaim` | `state` (`free`, `held`, `busy`, `off`), `holder` when busy; guests only, and only when the host has a git claim |
| `hint` | `text` |
| `signal` | `number`, `action` (`quit` or `exit`) |
| `error` | `text`, for a command that could not be parsed or delivered |
| `help` | `text` |

Peer `state` values: `waiting`, `discovering`, `handshaking`, `pairing`, `syncing`, `live`, `disconnected`.

Notice `kind` values: `refused`, `merged`, `promoted`, `discarded`, `resynced`, `rules`, `git busy`, `git held`, `git free`, `git claim`, `git release` (the spaces arrive as `%20`).

## Commands on stdin

| Command | Effect |
|---|---|
| `accept [ID]` | host: accept the pending pairing, or the one from peer ID |
| `reject [ID]` | host: reject it |
| `confirm yes|no` (also `yes`, `no`) | guest: confirm or decline the pairing code |
| `join N` | guest: join the host listed as `found index=N` |
| `revoke ID` | host: revoke the guest with peer id ID |
| `release` | guest: give up the git claim this session holds |
| `status` | print a full report: `session`, `peer`s, `pairing`, `host`s, `stats`, `guest` (hits, misses, inflight, prefetch and RAM cache counters), `gitclaim`, the last 20 `notice`s, every `hint` |
| `help` | print the command list |
| `quit`, `exit` | shut down cleanly |

A command that cannot run prints an `error` record. EOF on stdin does not stop the session; send `quit` or a signal. SIGINT, SIGTERM and SIGHUP ask for a clean shutdown; a second signal exits at once (exit code 130).

## Outside a session

`proj status` asks every running session on this machine for its report; `proj status --json` turns each report into one object (`session`, `stats`, `guest`, `pairing` as objects; `peers`, `hosts`, `notices`, `hints` as arrays). Exit code 5 means no session is running.
