# proj remote machines, jobs and shared files

Every machine that runs `proj host` or `proj join` for a project is a node. A node answers the project's other machines: it reports what it has free, runs their commands under its own exec policy and serves shared files. A node needs `proj host` or `proj join` running for the project on this machine to use any of this. Boxes made by `proj sandbox up` run `proj join` as a service, so they are nodes. Machines of a project talk to each other with a peer protocol version of their own (2); two machines on different versions refuse each other with `update proj on both`. Tell the user which machine is older; do not update it yourself unless asked.

The project comes from `--project NAME`, else from the running session whose project folder or mount holds the current directory, else (cloud shared files only) from the directory's cloud link (`proj link`). No project found exits 6 and no running session exits 5, except that `proj exec` exits 255 for both and `proj jobs wait` exits 255 for the second.

Add `--json` to every command here for machine-readable output. Run `proj <command> --help` for the authoritative flags.

## Machines

```sh
proj machines live [--json]       # project machines online now, with load
proj machines show M [--json]     # what one machine reports about itself
```

`proj machines` alone is the account's machine list and is a different command; `live` and `show` read the running session. `M` is a machine id, a key id, a unique name, or a prefix of an id or fingerprint of 4 or more characters.

`live --json` prints `{"project": {id, name, mode}, "nodes": [...]}`. Node fields: `machine_id`, `name`, `fpr`, `self`, `role`, `os`, `arch`, `cpus`, `load1`, `cpu_free` (cores), `mem_total`, `mem_avail`, `jobs_running`, `jobs_max`, `exec` (`mode`: the machine's own mode from its beacon; `you`: advisory, whether it takes requests from this machine), `pty`, `ephemeral`, `sandbox`, `via`, `seen_ms_ago`, `stale`. The load figures come from beacons sent about every 15 seconds. A machine whose beacon is 45 seconds old is `stale`. Beacons are advisory: the target decides again when a job arrives.

`show --json` asks the machine over an end-to-end session and prints `machine_id`, `name`, `fpr`, `os`, `arch`, `caps` (`exec`, `pty`, `shared`, `mem_limit`), `cpus`, `load1`, `cpu_free`, `mem_total`, `mem_avail`, `jobs_running`, `jobs_max`, `exec_mode` and `version`.

## Exec

```sh
proj exec --on M -- cargo test --workspace
proj exec --on auto --os linux --arch x86_64 -d --label build -- make -j8
proj exec --on M --shell 'make clean && make'
```

- `--on M|auto` is required. Everything after `--` is the command, one argument per word; no shell runs it. `--shell 'STRING'` sends one shell line instead; in `allow-list` mode the target runs it without a prompt only when its policy lists that exact string.
- `--on auto` picks among machines this machine has approved that have a fresh beacon, exec not `off`, a free job slot and a matching `--os` (`linux`, `macos`, `windows`) and `--arch` (`x86_64`, `aarch64`): the most free CPU, then the most available memory. This machine is skipped unless `--include-self`, and needs no approval. A machine that is online but not approved is never picked and never starts a code compare. When this machine is a viewer of the project, `--on auto` refuses unless `--include-self` is given, and then only this machine is considered. When no machine qualifies, the error names the nearest unmet requirement: none approved, none with a fresh beacon, exec off, job slots full, or no match for `--os` and `--arch`. `--os`, `--arch` and `--include-self` need `--on auto`.
- The working directory is this directory's place in the project, resolved inside the target's project folder. `--cwd REL` picks another relative path.
- `-d` starts the job and prints `MACHINE:JOB` instead of attaching. `-i` sends this command's stdin to the job; `-d` and `-i` cannot be combined. `--pty` runs it on a pseudo-terminal (not on Windows targets). `--label L` names it in job lists.
- Limits: `--timeout 30m` (wall clock), `--cpu 10m`, `--mem 2G` (Linux and Windows targets). The target's policy caps them; durations take `s`, `m`, `h` or `d`, sizes `K`, `M` or `G`.
- `--env K=V` sets a variable only if the target's policy lists that name for callers. Some names are never passed whatever the policy says, among them `PROJ_*`, `GIT_*`, `LD_*`, `DYLD_*`, `AWS_*`, `GITHUB_*` and anything containing `TOKEN`, `SECRET` or `PASSWORD`.
- On a terminal the target's escape sequences are stripped; `--raw` keeps them. Output of `--json` is one JSON object per line: `job` (`machine`, `job`, `state` `pending` or `running`), `out` (`stream` `out`, `err` or `pty`, `off`, `text` or `b64`), `dropped` (`bytes`), `exit` (`code`, `signal`, `reason`, `elapsed_ms`) and `error` (`code`, `message`). The `code` is one of `denied`, `viewer`, `plan`, `offline`, `approval`, `not_found`, `ambiguous`, `usage`, `unsupported`, `limit`, `protocol` or `io`.
- Exit code: the command's own, 128 plus the signal when it was killed by one, 127 when the program never started. 255 means proj failed, the job ended with no code and no signal (as with `node-quit`), or the command itself exited 255; with `--json` the last line says which (`error` or `exit`).

A target runs a command only for a machine it approved as an editor, under its own policy (`exec-policy.toml`, off by default). The target's user may be asked first: the job shows as `pending` while that prompt is open (120 seconds by default), and the request is refused when nobody can answer. A viewer never runs commands. A refusal ends `proj exec` with 255 and an `error` event whose message says whether the user rejected it, nobody answered, the policy refused it or the target is at its job limits. Report it to the user and stop: do not retry with another flag, another machine or `--shell`, and do not change the policy or approvals. `--on` this machine's own name runs the job here under the same policy, without a prompt.

## Jobs

A job belongs to the machine it runs on. Interrupting `proj exec` or `proj jobs attach` only detaches; the job keeps running until it ends, is killed, hits its limit, its caller is revoked, or the target's `proj host` or `proj join` quits (reason `node-quit`). A job in a mount also ends so when the project's host starts again on that same device, which then runs the jobs: run it again. Use `-d` for anything long, then:

```sh
proj jobs [--on M | --all]          # jobs run on this machine; --on M: jobs this machine started on M
proj jobs logs JOB [-f] [--from OFF | --tail N]
proj jobs attach JOB                # follow from the oldest kept byte until it ends
proj jobs wait JOB [--timeout D]    # exits with the job's exit code; 124 when the timeout passes first
proj jobs input JOB [--eof]         # stdin to a job started with -i
proj jobs signal JOB SIG            # INT, TERM, KILL, HUP, QUIT, USR1 or USR2
proj jobs kill JOB                  # TERM, then KILL after a short grace
proj jobs forget JOB                # drop a finished job and its output
```

`jobs --json` prints `{"jobs": [...], "skipped": [...]}`; with `--all`, `skipped` names each machine that was not asked or gave no answer, as `{"machine", "name", "code", "message"}` with `code` one of `unpaired`, `offline`, `timeout`, `denied` or `error`, and the exit code stays 0 for a partial list.

`JOB` is `MACHINE:HEX` as `exec -d` prints it, or an unambiguous hex prefix. Job states are `pending`, `running` and `exited`; an exited job has `code`, `signal` and a `reason`: `normal`, `killed`, `wall`, `cpu`, `mem`, `node-quit`, `spawn-failed` or `caller-revoked`. A node keeps at most 64 jobs and keeps a finished job's output for an hour or until `forget`. Output is a ring (8 MiB by default); when a reader falls behind, the oldest output is dropped and `dropped` events say how much.

## Exec policy

`proj exec policy show`, `test C -- ARGV` and `audit [--tail N]` only read. `mode`, `allow`, `deny`, `shell`, `rm` and `init` change this machine's policy. They are the user's decisions: do not run them, and do not edit `exec-policy.toml`. Modes: `off` (default), `ask` (always prompt), `allow-list` (listed commands run, others prompt) and `allow-all`. Deny rules win in every mode. A box made by `proj sandbox up` starts in `allow-all` for approved editors, so its creator runs commands there without a prompt.

When a prompt reaches a line client (`--no-tui`), it is an `exec_request` record, and a first contact with another machine is a `pairing ... ask=peer` record. See `line-protocol.md`. Both are the user's to answer.

## Shared files

Shared files are not part of the synced tree and do not appear in the mount. Every approved machine of the project can read them, so do not put secrets in them.

```sh
proj shared put FILE [--name N] [--tmp | --keep 7d]
proj shared get NAME|ID [--to PATH [--force] | --tmp | --downloads]   # prints the path it wrote
proj shared ls [--json]
proj shared rm NAME|ID
proj shared tmp [--name HINT]       # a fresh temporary path; prints it
proj shared usage                   # size, retention, plan allowance
proj shared clean                   # remove the temporary files this machine shared
```

- A file is at most 4 GiB. `--name` defaults to the file's name. On relay and LAN projects the name must be a file name every OS accepts (none of `\ < > : " | ? *`, no trailing dot or space, no Windows device names).
- On relay and LAN projects the file stays on the machine that shared it and is served while that machine's session runs. It is kept for as long as the project exists: a relay project ends with its host's session, so its files go with it. A `--tmp` file goes when that session ends. `--keep DUR` sets an expiry. Only the machine that shared a file can remove it: `shared rm` for another machine's file stops with exit code 4 and "only the machine that shares a file can remove it (run it on MACHINE)"; do not retry it from here.
- On a cloud project the file is encrypted on this machine, names included, and stored on the proj server. It needs the project owner's `cache` plan, at most 1000 objects per project, and counts against the owner's cache allowance in a counter of its own. The build cache is not involved and is not used. A machine without the project key waits for the owner to approve it in the console or Proj.app, and `put` and `get` exit 5 until then; no command fixes that.
- `proj shared reset-epoch` exists as a recovery step for the project owner after the server lost data; it is for a person to run in their own terminal and agents must never run it, even when shared storage reports a rolled-back key epoch.
- Retention is a project setting the owner changes in the web dashboard: `keep` (until deleted), `after-session:<n>h|d` (default `after-session:24h`: `--tmp` files go that long after the project's last session closes; other files stay) or `age:<n>h|d` (all files go that long after they were shared). `--keep DUR` sets one file's expiry within that retention.
- `get` writes into the current directory by default. `--to PATH` is a file or a directory; an existing file is replaced only with `--force`, which needs `--to` and is for the user to ask for. `--downloads` uses the downloads folder and numbers a name already taken. `--tmp` writes under a private path that the running session deletes when it ends (`shared tmp` prints one without downloading). Paths from `--to` and `--downloads` are never cleaned up by proj: remove what you pulled when you are done.

`ls --json` prints `{"files": [...], "skipped": [...]}`. A file has `id`, `name` (null when this machine cannot open it), `size`, `blake3`, `scope` (`temp` or `project`), `publisher`, `created`, `expires` and `online`. `skipped` names every machine that gave no files, as `{"machine", "name", "code", "message"}`; `code` is `unpaired` (not approved here, or it has not approved this machine, so a code compare would be needed and `ls` never starts one), `offline`, `timeout` (no answer within 8 seconds), `denied` or `error`. A list with `skipped` entries is partial and still exits 0: say which machines are missing instead of treating the list as complete. `usage --json` prints `store` (`cloud` or `node`), `objects`, `bytes`, `temp_objects`, `retention`, `object_max`, `objects_max`, `writable`, `account_used` and `account_quota`.
