# How proj works

What happens to a file in proj, how it can fail, and what to know before you rely on it.

## Overview

One machine, the host, holds the project on its own disk. Other machines, the guests, mount it as a directory and read
and write it as if it were local. When both sides change one file, the later write is merged or refused.

<p align="center"><img src="https://raw.githubusercontent.com/CoreTools-Org/proj/main/.github/assets/flow.svg" alt="The host has the real files and the guest shows them as a mounted folder. They connect over TCP on the same network, over direct QUIC between networks, or through a relay that sees only ciphertext" width="880"></p>

### The two roles

| | Host (`proj host`) | Guest (`proj join`) |
|---|---|---|
| Platforms | macOS, Linux, Windows | Linux (FUSE), Windows (WinFsp), macOS (experimental) |
| Holds | The real files | A tree in memory and a cache that last one session |
| Watches | The project root | Changes pushed by the host |
| Writes | Applies each guest write only if its base still matches | Merges or refuses its own write when it does not |
| Ignored paths | Never sent | Kept in a private local directory |

The sync is a star. Guests talk to the host and never to each other for file sync.

### What the host runs

- A watcher: FSEvents on macOS, inotify on Linux, `ReadDirectoryChangesExW` on Windows.
- An index of every synced path: stat key, sequence number and, once known, the BLAKE3 hash of the content.
- A journal of up to 262,144 changes, so a guest that reconnects gets only what it missed.
- One committer thread that applies every guest write in order.

The index is saved every 60 seconds when it changed, and on exit. The journal is not saved.

### The three guest platforms

| | Linux | Windows | macOS (experimental) |
|---|---|---|---|
| Mount | FUSE | WinFsp native API | proj's FSKit module, or macFUSE 5.5 or later |
| Host edit seen by | Kernel invalidation and inotify | Change notifications | Operations replayed through the mount |
| Ignored files | Overlay directory | Overlay directory | `overlay.noindex`, skipped by Spotlight |
| Status | Supported | Supported | Only the native module is verified on real mounts |

On Windows a plain `proj join` mounts a base volume and shows the project as a folder inside it. A later `proj join`
into the same base attaches to the terminal that owns it, and quitting the owner ends every project in the base.

## Reading a file

Names, sizes and directory listings are answered from the guest's memory, with no round trip. File contents are fetched
when first needed and cached on disk by hash.

### On join

1. The guest connects and names the last index it saw, if any.
2. The host sends the whole tree, or only the journal entries since that point when a running session reconnects.
3. The guest fetches ignore files first, then mounts.
4. A background prefetcher warms manifests and `.git` metadata, then files up to 1 MiB, until the cache is 90% full.
   It yields while a write is waiting on the host.

The host does not hash files before serving them. A file starts as "pending" and two low-priority threads hash pending
files in the background, directories a guest asked about first. A hash is kept only if the file did not change while it
was read.

### On open and read

1. `open` finds the file in the guest's tree.
2. If the content is cached, it is served from the cache, and the kernel keeps those pages until the content changes.
3. If the hash is not known yet, the guest asks the host to resolve it. Files up to 48 KiB arrive in the same answer.
4. Otherwise the first `read` fetches the content by hash. Readers of the same content share one fetch.
5. Every blob is checked against its hash before it enters the cache.

| Case | How it is fetched |
|---|---|
| 64 MiB or larger, or 8 MiB or larger with no older version cached | In 4 MiB ranges into a sparse file |
| 1 to 32 MiB, with the previous version cached | As a delta against that version |
| Small file in a directory not yet read | Its small neighbours come in the same request |

The host serves only synced and `.git` files whose stat key still matches the index. If a file changed underneath, the
guest gets "gone" and serves the replacement when that change arrives.

### The cache

The cache belongs to one session and is deleted when the session ends. It evicts least recently used blobs above its
cap, never blobs of open files. Several sessions with the same host share one cap and reuse each other's downloads.

`proj join --ram[=SIZE]` adds a tier in RAM, a quarter of available memory by default. It shrinks when the machine runs
short of memory.

## Writing a file

A guest writes to a local staging copy and sends it when the file is closed or synced. The host applies it only if the
file there is still the version the guest started from.

<p align="center"><img src="https://raw.githubusercontent.com/CoreTools-Org/proj/main/.github/assets/merge.svg" alt="Edits to different lines are both kept; of two edits to the same line the first save is kept and the later one is refused" width="880"></p>

### Saving an existing file

1. `open` for writing copies the cached content to a staging file and remembers its version as the base.
2. Writes go to the staging file.
3. On `close` or `fsync`, a changed file is hashed and committed with the base version. It is sent inline up to 48 KiB,
   as a delta from 1 to 32 MiB when the base is cached, and in chunks otherwise.
4. The host writes a `.proj~` temporary file, checks that the destination still matches the base, and swaps the two
   atomically. If the old file was modified during the swap, it swaps back and reports a conflict.
5. `close` waits for the answer, so a refused save fails the `close` itself.

A replaced host file keeps its extended attributes and ACL, such as Finder tags and quarantine flags.

### When the host has changed the file

1. The host answers with a conflict and the current version.
2. The guest runs a three-way merge of the base, its own content and the host's content.
3. A clean merge is committed again against the host's version, at most three times.
4. When the file is gone from the host by then and its folder is not, the save makes it anew.
5. Anything else is refused.

Only UTF-8 text without NUL bytes, at most 8 MiB per side, is merged. Edits on neighbouring lines conflict, as in
`git merge`.

A refused save means:

- the guest's staging copy is replaced with the host's content, or emptied if that is not available, except on proj's own
  macOS volume (see below);
- the call that triggered the commit fails with `ECANCELED`;
- a `refused` notice appears on both sides;
- no backup, conflict copy or marker file is written. **The refused content is gone.**

On proj's own macOS volume, what the host has after a refused, merged or failed save is a new file under the same name. A
program that still has the old one open goes on reading what was written there, without the host's part of a merge.

### New files, directories and symlinks

Creations do not wait for the host, except a new file of 1 MiB or more: while the host is reachable, its `close` waits
as for a save. Everything a guest sends goes through one ordered stream, so a file made inside a new directory reaches
the host after the directory.

1. `mkdir`, `symlink` and the close of a new file check what the guest can check itself, then return.
2. Later `chmod` and `utimes` calls on the entry are queued behind its creation.
3. `fsync` waits for the host's answer. Because the stream is ordered, one `fsync` of the last file also covers
   everything created before it.

If the host later refuses a creation, the guest removes the entry and everything below it and posts one notice. A file
handle still open there fails once on its next `flush`, `fsync` or `write`.

### Atomic saves and deletes

Editors often write a temporary file and rename it over the original. The temporary file is sent like any new file, and
the `rename` carries the version of the destination that was last opened. On a conflict the guest merges as above, and if
it cannot, `rename` fails with `ECANCELED` and the temporary file is removed on both sides. If the original is gone from
the host by then, the rename goes through.

Deletes also return before the host answers. At most 64 can be unanswered, and a delete the host refuses reappears in
the mount with a notice.

A rename or delete often waits a moment for an earlier save of the file. If somebody else's version of it arrives
meanwhile, that was never seen on the guest and is not taken: the rename is merged or refused as above, and the delete
fails with `ECANCELED`. When it is another file altogether, the rename fails with `ECANCELED` too and both files stay.

Renames, and `chmod` or time changes of files the host already has, wait for the host. Moving, replacing or deleting a
symlink, and moving or replacing a new file whose first save failed, takes one more round trip: the guest first asks
what the host has at that name.

### Kinds of write refusal

| What was refused | What the program sees | What happens to the data |
|---|---|---|
| Save that cannot merge | `close` or `fsync` fails with `ECANCELED` | Host's version replaces the guest's edit |
| Rename that cannot merge | `rename` fails with `ECANCELED` | Temporary file removed on both sides |
| New file, directory or symlink | Already returned; open handles fail once | Removed from the guest, with a notice |
| Delete | Already returned | The entry comes back, with a notice |
| Delete of a file or link somebody else changed as it began | `unlink` fails with `ECANCELED` | Nothing changes |
| Rename onto a file or link somebody else made as it began | `rename` fails with `ECANCELED` | Nothing changes |
| Rename onto a file that an earlier rename, reported as failed, did bring there | `rename` fails with `ECANCELED` or `EIO` | Nothing changes; both files stay |
| Host disk full or over quota | `EFBIG` at `close` or `fsync` | Host keeps the previous version; the new content is lost |
| Write into `.git` | `EROFS`, or `EBUSY` if another machine holds the claim | Nothing changes |
| Symlink that leaves the project | `EPERM` | Nothing changes |

### Other rules

- Moving a file between synced and ignored paths commits it to the host or copies it into the overlay. Moving a
  directory across that line works up to 4,096 entries or 1 GiB, and otherwise fails with `EXDEV`.
- On a case-insensitive host, creating a name that differs only in case fails with `EEXIST`. On macOS the same applies
  to names that differ only in Unicode normalisation.
- Renaming an entry to another spelling of its own name (`mv readme.md README.md`) works.

## File events

A change on the host appears in the guest's mount, and on Linux and macOS it is also replayed so that file watchers
such as dev servers notice it.

### From host disk to guest mount

1. The watcher reports a path. A lone change is applied at once, and a burst is gathered for up to 50 ms.
2. The host stats each path, hashes files whose stat key changed and sends the differences as upserts, removes and
   renames.
3. The guest applies each batch to its tree, acknowledges it and drops the kernel's cached entries.
4. The change is handed to the injector.

A very large burst or a watcher overflow makes the host rescan the whole tree instead.

### Why events are replayed

The kernel raises inotify events only for operations that go through the mount. A dedicated thread therefore performs a
matching operation on the mount, which proj applies locally and does not send back to the host.

| Host change | What watchers on the guest see (Linux) |
|---|---|
| New file, directory or symlink | `IN_CREATE`, then `IN_MODIFY` and `IN_CLOSE_WRITE` for a file with content |
| Modified file | `IN_MODIFY`, `IN_CLOSE_WRITE` |
| Mode or mtime change | `IN_ATTRIB` |
| Delete | `IN_DELETE`, `IN_DELETE_SELF` |
| Rename | `IN_MOVED_FROM` and `IN_MOVED_TO` with one cookie |

### What watchers do not see

- Host reads: there is no `IN_ACCESS` or `IN_OPEN` for them.
- Intermediate steps: a quick series of host operations on one path shows as its final state.
- A symlink whose target changed, or a path that changed kind in one step, such as file to symlink.
- A modified file without an owner write bit raises only `IN_ATTRIB`.

Watchers do see the opens and closes that proj makes to replay an event. A large burst waits in a queue of 4,096 events;
only if replay stalls for a second are events skipped.

### macOS guests

The native module applies invalidations for host changes. Where the kernel does not honour them, proj replays the
change through the mount, and `proj status` shows which is in use as `inval=native`, `injected` or `off`.

With `off`, host changes are still served but watchers may miss them. FSKit rejects cache changes on the volume's top
directory, so new and deleted top-level names are replayed ahead of the queue.

## Ignored files

Your `.gitignore` rules decide what is shared. Ignored paths such as `target/`, `node_modules/` and `.env` never cross
the link, and each machine keeps its own.

### The four classes

| Class | Paths | Treatment |
|---|---|---|
| Synced | Everything not listed below | Read and written both ways |
| `.git` | Inside any `.git` directory, or a `.git` link file | Synced to guests, read-only |
| Ignored | Matched by ignore rules | Never sent; guest copies live in the overlay |
| Internal | Names starting with `.proj~` | proj's temporary files; never synced, cannot be created |

### Rules

- `.gitignore` files apply at every level, then `info/exclude`, then your global excludes file. Submodules and nested
  repositories start their own stack.
- A negation cannot re-include a path below an ignored directory.
- A file git tracks stays synced even if a rule matches it. Without git on the host, there are no such exceptions.
- A project that is not a git repository still honours `.gitignore` and global excludes.
- On a case-insensitive host, patterns match without regard to case.
- macOS clutter is always ignored unless tracked, including `.DS_Store`, `._*`, `.Trashes`, `.Spotlight-V100`,
  `.fseventsd` and `.*.icloud`. The full list is `OS_JUNK` in `src/ignore/rules.rs`.

### When rules change

| Change | Effect |
|---|---|
| A path becomes ignored (host edit) | Removed from guests; the host's file is left alone |
| A path becomes synced | Scanned and sent |
| A guest's ignored file becomes synced | Committed to the host; if the host has that path, **the guest copy is discarded** |
| A guest's own edit ignores visible files | They move into its overlay, keeping content and times |
| A folder with ignored files gets another name, on the host or a guest | Each connected guest's ignored files stay in it. A guest that was offline then sees a new folder, and its ignored files stay out of view under the old name until it stops |

A guest can only narrow what is synced. Until the host changes a rule file itself, it also applies the rules it last
trusted, so a guest cannot expose `.env` by deleting a `.gitignore`.

Tools that write a `*` `.gitignore` into their own directory, such as `python -m venv` and pytest, keep working. Copies
the host received before the rule existed stay there as ignored files. If removing the directory on the guest fails with
`ENOTEMPTY`, delete those files on the host.

## Git

On a LAN host, `.git` is read-only on guests. `git log`, `diff` and `status` work, and commits are made on the host.

### Commands that write

`git add`, `commit`, `checkout`, `stash` and `fetch` stop with git's own error, for example `Unable to create
'.git/index.lock': Read-only file system` (`Permission denied` for non-root users). Nothing is left behind.

To keep a private history on a guest, point `GIT_DIR` or `--git-dir` at a directory on its own disk.

### Why `git status` is fast

The mount's inode numbers and owner differ from those in the host's index. proj serves `.git/index` with those fields
rewritten for every file whose size and times still match, so git does not rehash the tree. The index of a linked
worktree and the shared index of a split index are served unchanged.

### Staying consistent with host commits

- The kernel does not cache lookups or attributes below `.git`, so new refs and packs appear as soon as they arrive.
- A replaced `.git` file gets a new inode. A process holding the old one keeps reading consistent bytes.
- The host keeps recently served pack files open, so a guest can finish reading a pack that `git gc` deleted.

Objects that a partial clone has not downloaded cannot be fetched from a guest.

### The git claim on cloud projects

A cloud project can let guests write `.git`, one session at a time.

1. The first editor session to change `.git` takes the claim.
2. Other sessions' `.git` writes are refused until the holder releases it (`g`), disconnects or has been idle for 30
   seconds.
3. Viewers never get the claim.

Even the holder cannot write anything under `hooks`, config keys outside an allowlist, or other state that makes git run
a command later. See the [threat model](../SECURITY.md#threat-model).

## Pairing and keys

On a LAN, you compare a short code once. After that, each side knows the other's keys and connects without asking.

Each machine has an identity made of an X25519 key and an ML-KEM-768 key, created on first use. Sessions use Noise with
ChaCha20-Poly1305 and BLAKE2s, with ML-KEM-768 mixed in. What this protects against is in the
[threat model](../SECURITY.md#threat-model).

### First pairing

1. The guest connects (`Noise_XXpsk3`). Its first message commits to its keys and a random nonce it reveals later.
2. Both sides show an 8-character code (`XXXX-XXXX`) derived from the handshake and both nonces.
3. The host user accepts and the guest user confirms, both within 120 seconds. One pairing can be pending at a time.
4. Each side stores the other's keys.

### Later connections

1. The guest connects (`Noise_IKpsk2`) using the pinned host keys, and each side must prove it holds its private keys.
2. A third message confirms the guest. The host creates no session before it verifies.
3. A changed host key stops the join with an error. Only `proj join --repair` pairs again.

A guest on the host's own machine needs no code, because proj recognises its own keys.

### Managing trust

| Task | How |
|---|---|
| Trust a machine without a code (CI, scripts) | `proj key show --export` there, `proj trust add` here |
| Refuse new pairings | `proj host --no-pair` |
| Revoke a key | `proj forget`, `x` in the Sync view, or `revoke` on the line protocol |

Revoking on the host closes that guest's session at once. Forgetting the host on a guest unmounts its running session,
which exits with code 4. See [trust and keys](commands.md#trust-and-keys) and
[trust files](configuration.md#trust-files).

### Rate limits

Per client address (IPv6 per /64), the host allows 20 handshakes a minute, 4 in progress and 5 pairing attempts an hour.
In total it allows 16 in progress and 20 pairings an hour. A client has 3 seconds to send its first byte and 10 to finish.

A refusal sent before the handshake completes is not authenticated. A first connect reports it as an "unverified
response from host" and exits; a reconnect keeps retrying.

## Wire protocol

One connection per guest carries everything: requests from the guest, answers and pushed changes from the host. The
format is the same over LAN, relay and direct paths.

### Layers

| Layer | What it does | Code |
|---|---|---|
| Handshake | Noise patterns, roles, version | `src/proto/hs.rs`, `src/crypto/` |
| Framing | Segments, compression, file chunks | `src/proto/frame.rs` |
| Messages | Requests, replies, pushes and limits | `src/proto/mod.rs` |
| Paths | Validated relative paths and names | `src/proto/path.rs` |
| Links | Queues, keepalive, rate limits | `src/net/conn.rs` |
| Request matching | Requests to replies, cancellation | `src/net/rpc.rs` |
| Discovery | mDNS service `_proj._tcp` | `src/net/discover.rs` |
| Peer sessions | Messages between a project's machines | `src/proto/peer.rs` |

### Design

- Messages are postcard-encoded and may span several Noise segments, up to 4 MiB.
- File data travels in chunks of up to 64,000 bytes that interleave with messages, and control traffic goes first.
- Payloads are lz4-compressed when that saves at least an eighth.
- Every decoded length is bounded before use, and a message over a limit closes the connection.
- The guest asks: fetch, resolve, hashes, commit, create, remove, rename and set attributes. The host never sends
  requests.
- The host pushes the snapshot, change batches, notices and background hashes. Change batches are acknowledged.
- At most 256 requests may be in flight, and at most 64 change batches unacknowledged. A guest further behind is
  caught up from the journal or a fresh snapshot.

Each side pings every 30 seconds. A side that hears nothing for 90 seconds closes the link, and a guest then reconnects.

### Versions

The protocol version is 3, with no fallback to older versions. Host and guest must run compatible releases; an older
peer is told to run `proj update`.

## Cloud

proj cloud either hosts the files itself or connects your own host to guests that are not on your network. Commands are
in [cloud](commands.md#cloud).

| | Cloud project | Relay project |
|---|---|---|
| Files live | On the server | On your host machine |
| Who runs the host engine | The server | Your host |
| Can the server read the files | Yes | No, it carries ciphertext |
| Who admits a guest | The server's membership | Your host machine |
| `.git` writes by guests | With the git claim | Read-only |

Merge, compare-and-set and ignore rules are the same as on a LAN, except that a cloud project reads no global excludes
file. Only the transport under Noise differs.

### Transport

A guest connects to the server over a WebSocket. The session above it survives a dropped socket or a change of path,
and ends if every path is down for 30 seconds, after which the guest redials.

For relay projects the two machines also try a direct QUIC path, found through STUN and local addresses (IPv4 only). It
is used while it is about as fast as the relay or better, and the session falls back to the relay if it fails.

### Who can attach to a relay project

The server can remove or downgrade a machine but cannot add one. A guest attaches only if all of these hold:

- the host has approved its key for this project;
- the host has not denied that key;
- the server lists it on the project's roster.

Its role is the lower of the roster role and the ceiling the host approved. Viewers are read-only.

### First contact through the relay

1. The host holds the new machine's session and shows its name, fingerprint, role and an 8-character code.
2. The host user approves at that role (`a`), as viewer (`v`) or rejects (`r`), and the guest user confirms the code.
3. The host stores the approval, and the guest pins the host machine.

A guest refuses a host key that differs from its pin. `proj trust reset-cloud` clears a pin. Cloud projects instead pin
the server's key for the project on first connect.

A [sandbox](commands.md#sandboxes) box made by the host is approved without a prompt. One made by a guest is vouched for
by that guest, and the host is asked by default. An approval lasts 24 hours and is renewed while the box is attached.

### Project lifetime

A relay project is deleted when the host quits, or after 24 hours without a host. A host that finds its project gone
registers it again under the same name. If the host loses the server, every guest session is cut after 60 seconds.

The shared build cache is separate from sync and off by default; see [build cache](commands.md#build-cache).

## Remote commands and shared files

The machines of a project can run commands on each other and pass files around. This uses separate end-to-end sessions
between two machines, beside the file sync.

### How two machines talk

`proj host`, `proj join` and console sessions run a node while they are up. The node answers other machines and stops
with the session, killing their jobs.

- Each pair of machines has its own Noise session with the same keys as sync. The host or the proj server only forwards
  ciphertext, and a direct path takes over when the network allows.
- A first contact, or a session that cannot prove a pinned key, needs a code comparison on both sides.
- A machine counts as a caller only if the target itself approved its key for this project.
- The peer protocol is version 2. Machines on different versions both need `proj update`.

Presence beacons report CPU and memory load for `--on auto`. A machine silent for 45 seconds is marked stale.

### Running a command

1. The caller sends argv, working directory and environment requests.
2. The target checks them against its own `exec-policy.toml`, which is off until its user turns it on.
3. The program is resolved on the target's `PATH`. The working directory stays inside the project unless the policy
   allows elsewhere.
4. It starts with a clean environment plus what the policy passes.
5. Output goes to a ring buffer (8 MiB by default), so a slow reader loses old output, not the job.
6. Both ends log the decision and exit to `state/audit/exec.jsonl`.

A node holds at most 64 jobs. Finished output is kept for an hour, less if that table fills. A retried request after a
dropped link returns the job already started. See [remote commands](commands.md#remote-commands) and
[exec policy](configuration.md#exec-policy).

### Shared files

| | LAN and relay projects | Cloud projects |
|---|---|---|
| Where the file lives | On the machine that shared it | On the server, encrypted |
| Server sees | Nothing | Sizes, times, scope and sharing machine, not names |
| Available | While that machine's session runs | Until retention removes it |
| Limits | | 4 GiB per file, 1,000 files per project, `cache` plan |

A pulled file is checked against its BLAKE3 hash before it is renamed into place. On LAN and relay projects, an
interrupted pull of a file of 64 MiB or more resumes.

For cloud projects each file is sealed on the sender with its own key, wrapped under a project key that only approved
machines receive. See [shared files](commands.md#shared-files).

## Failures

Start with what happens to your data. `proj sync` returns once every edit made on a guest so far has reached the host;
see [syncing and status](commands.md#syncing-and-status).

### Writes while the link is down

| Operation on a guest | What you see | Is the change kept? |
|---|---|---|
| Save over a file the host has | `close` or `fsync` fails with `EIO` after about 10 s, longer if large | **No** |
| Atomic save (rename over a host file) | `rename` fails with `EIO` | Original stays; the temporary file is queued |
| New file, directory or symlink | Succeeds | Queued in memory, sent on reconnect |
| Delete | Succeeds, up to 64; more fail with `EIO` once the oldest is 90 s old | Queued, sent on reconnect |
| Other rename, `chmod` or time change | `EIO` | No, except renames of unsent new files and links, and `chmod` or times of queued entries |
| `fsync` of a new file | `EIO` | Queued |

A save over a host file is discarded once the file is closed with the link still down, and a `refused` notice appears.
A write already on the wire when the link dropped may still have reached the host.

Up to 2,048 queued creations can wait, fewer with a low open-file limit; past that they fail with `EIO`. **Queued
changes are lost if the guest quits, crashes or loses power.** A guest that quits tries for 10 seconds and reports how
many never arrived.

### Other ways to lose data

| Situation | What happens |
|---|---|
| Both sides edit the same lines | The guest's save is refused and its content discarded |
| Guest session ends | Overlay is deleted: build outputs, `node_modules`, virtual environments, guest-only files |
| Host program saves a copy it read before a guest commit | It overwrites the guest's write; proj cannot detect this |
| Host process keeps writing to a file a guest then replaced | Those writes go to the old inode and are lost |
| Shell redirect or child process closes a duplicate descriptor | The write is committed at that moment, possibly partial |

Before you quit a guest, copy anything you want out of ignored directories. proj warns first if they hold more than
50 MB or 1,000 files.

### Connection and process failures

| What breaks | What you see | State afterwards |
|---|---|---|
| Link drops | Host shown as disconnected; guest redials | Cached files and overlay keep working |
| Uncached read while down | Waits a few seconds, up to 30, longer if large, then `EIO` | Nothing lost |
| Link returns in the same session | Queued changes sent, missed changes received | Cache kept |
| Host restarts cleanly | Guests reconnect and get what changed | Cache kept |
| Host crashes | Guests receive a full snapshot | Cache reused by content |
| Guest killed or powers off | On Linux a killed guest's mount answers `ENOTCONN` | Next `proj join` clears the mount and leftover state |
| Project root moved or replaced | Commits refused; host exits and asks to be restarted | Guest saves fail as above |
| Host disk full | `EFBIG` on the guest | Previous version kept; the guest's save is lost |
| Machine revoked | Its session ends | Its unsent changes are lost |
| Relay host loses the server | All guest sessions cut after 60 s | Guests redial |
| Windows base owner quits | Other terminals exit with code 5 | As for any session end |

The guest redials after 100 ms, backing off to 5 s, and more slowly if sessions keep ending within 30 seconds.

### What a session leaves behind

A guest session that ends unmounts, then deletes its overlay, its state for that host and its blob cache. Every join
starts clean, so a file deleted on the host cannot be brought back by an old copy.

Identity, trust and pinned host keys are kept, so no pairing is needed again. If the mount cannot be released, or
another process still uses the cache, proj keeps the state, says so and cleans up on the next join. A join refuses to
start if it cannot clear what an earlier session left.

## Limitations

Read this before you adopt proj. Items are grouped by the machine they apply to.

### All platforms

- Nothing is kept between guest sessions: every join downloads again and rebuilds ignored directories.
- Writing needs the host to be reachable; see [failures](#failures) for what is queued.
- A guest can change or delete any synced file, and trusts what the host sends. Pair only machines you control.
- One `proj host` serves one directory. Run several with different `--listen` ports.
- Up to 16 guest sessions with one host per device (4 with one cloud project), and 16 guests per host.
- Paths over 128 components or 4,096 bytes, names over 255 bytes, and files over 64 GiB are not synced.
- Names created on a guest must be valid UTF-8 (`EINVAL`). Hard links on the host show as separate files.
- Renaming a synced directory fails with `EACCES` if it holds files the host ignores, or a symlink that would then point
  outside the project.
- Only UTF-8 text up to 8 MiB is merged.
- Merge base is the version last opened on the guest by any process. If a search or build reads a newer host version
  between your read and save, the save can be refused even though the edits do not overlap.
- Locks (`flock`, `fcntl`) are not shared with the host or other guests.
- Timestamps come from the host's clock. `proj doctor` warns at 1 second of skew.
- On a LAN, mDNS announces the project name, machine name and key fingerprint in clear. `--no-mdns` stops it.
- Direct cloud paths use IPv4 only.

### Linux guests

- Needs `/dev/fuse` and `fusermount3` from fuse3.
- Extended attributes fail with `EOPNOTSUPP`. `cp -a`, `tar` and `rsync -a` carry on; `rsync -X` exits with code 23.
- In synced directories a hard link becomes an independent copy. Real hard links work only in ignored directories.
- FIFOs and sockets work only in ignored directories. Device nodes are refused.
- Symlinks in synced directories cannot be absolute or point outside the project (`EPERM`). Ignored ones can.
- Synced files show the proj process's uid and gid, and `chown` changes nothing. Setuid, setgid and sticky bits are
  dropped.
- `O_TMPFILE` fails with `EOPNOTSUPP`, `ioctl` with `ENOTTY`, `cp --reflink=always` fails, and `RENAME_EXCHANGE` works
  only between ignored files.
- Kernel passthrough needs Linux 6.9 or later, `CAP_SYS_ADMIN` and a suitable cache file system. It applies only to
  ignored files. Synced files go through proj, so as root a program that writes a synced file in very many tiny pieces
  is slower than it is in an ignored folder.
- A process that opened an uncached file just before the host replaced it can get `EIO`. Opening it again works; files
  up to 48 KiB are not affected.
- Whoever opens a synced file the host has just changed waits for a program that opened it shortly before and still has
  it open: for 0.3 seconds at most, or a second if the file is over 1 MiB.
- On a mount not made by root, a file changed on the host has the moment the change arrived as its modification time,
  usually a few milliseconds later than on the host. A `touch` on the host gives it the same time on both.
- Opening a file to write in it can fail with `ESTALE` if the host changes its length, or another program on the guest
  replaces it, more often than one round trip takes. Opening it again works.

### macOS guests (experimental)

- Needs macOS 27 or later with proj's module enabled under System Settings > General > Login Items & Extensions > File
  System Extensions, or macFUSE 5.5 or later with its FSKit extension.
- Use macOS 27.2 or later. macOS 27.0 keeps names and lengths it is told to forget. proj looks at each changed name again
  and puts it right, usually within a second, but until then a program can find an old file or one that is gone. While
  the host commits and packs without a pause, git on such a guest can report an old branch or a missing object.
- `tail -f` on a guest does not follow a file the host writes to: each version is a new file under the same name. Use
  `tail -F`.
- A program that reads a file through `mmap` crashes with `SIGBUS` when another program on the same guest cuts that file
  short, as an editor that saves in place does. macOS does the same on ExFAT and MS-DOS drives and does not ask proj for
  the old content. Saves that replace the file, and changes on the host, are not affected.
- On a very busy Mac, opening a file to save it can fail with `ESTALE` (`Stale NFS file handle`) when it is replaced in
  that instant. Opening it again works.
- A file saved on a guest keeps the date macOS gave it there until the host changes it, so its modification time can be
  a moment off from the one other machines show. macOS can hang when a closed file is given another date or length.
- Opening a file to write in it, or changing its length or date, waits for a few hundredths of a second when a program
  opened it in the same moment. macOS can hang when a file changes while it is still being opened. That was seen once
  before this wait was added, under a stress test, and it is not proven to rule it out: programs stuck on one file then
  need a restart of the Mac.
- The macFUSE paths have run only in CI, not on real mounts. Cache coherence with files open during host edits, and
  whether watchers see replayed events, are unmeasured there.
- No passthrough, writeback cache or `readdirplus`, so it is slower than Linux.
- Setting an extended attribute fails with `EPERM`, and AppleDouble `._` files are refused.
- Lookups are case-sensitive: `cat README.md` does not find `readme.md`.

### Windows guests

- Needs WinFsp.
- Of the permission bits, only the owner's write bit is shown (as the read-only attribute). Files are owned by the
  mounting user.
- `RENAME_EXCHANGE` is refused.
- Host changes arrive as change notifications, not inotify events.

### macOS hosts

- Volumes mounted inside the project are not synced, and a project on a network volume is not supported.
- iCloud Drive placeholders are not downloaded; they are left out until they are on the Mac.
- Files the host user cannot change (`chflags uchg`, a deny-delete ACL, a read-only directory) refuse guest edits.
- A guest edit replaces the file, so an ACL that denies only writing does not stop it.
- Extended attribute changes reach guests only as a ctime change.
- On case-insensitive volumes, names differing only in case or normalisation cannot coexist.

### Windows hosts

- Creating symlinks needs Developer Mode; without it guest symlinks are refused.
- Without long paths enabled, git and build tools may fail beyond 260 characters.
- A network volume is not supported for watching.
- On case-insensitive volumes, names differing only in case cannot coexist.

### Linux hosts

- Large trees can exceed the inotify watch limit. `proj doctor` checks `fs.inotify.max_user_watches`.
