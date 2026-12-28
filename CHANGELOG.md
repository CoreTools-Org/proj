# Changelog

## Unreleased

### Fixed

* Git on a guest no longer loses a branch, `HEAD` or an object for a moment while the host commits, packs refs or runs
  `git gc`. A name in `.git` is no longer kept by the guest's kernel after the host removed it, the host tells of a
  packed ref, a pack or a new object before anything that depends on it, and a pack the host repacked away fails to open
  instead of failing to read. A macOS guest shows a new name in `.git` at once and lets the system catch up before it
  removes what the name replaced.
* A macOS host notices when a file that was ever hard-linked is deleted, which macOS does not report. Git links every
  pack and object it writes, so guests kept each pack that `git gc` had deleted. The same check finds new, renamed and
  replaced files within seconds when macOS reports them late, as it does on a very busy machine.
* The host keeps a new pack readable for its guests after the next `git gc` has deleted it. Git looks for another pack
  only once, so a command on a slow or busy guest could stop with `unable to read tree`.
* A file is no longer read cut off at the length of the version before it when the host replaced it just after the
  guest's system had dropped it from memory. Git could stop with `unterminated line in .git/packed-refs`.
* "Relaunch" in Proj.app quits and reopens the app after an update. macOS drops a quit while a sheet is open, and the
  button is in one, so nothing happened until the app was quit by hand. "Quit Proj" in the menu bar had the same fault.
* A file whose time moved but whose content did not, after `touch` or when git would write an object it already has, is
  served at once. A guest opening it just then could wait up to five seconds or fail.
* A macOS guest no longer locks up when a file it is editing changes on the host. Every program that touched the file
  then hung until the Mac was restarted. The host's version of a file is now a new file under the same name, as when an
  editor saves it, and never a change to one that is being read.
* Several programs on a macOS guest can open a file at once right after it was saved, cut short or touched there or on
  the host. macOS could hang them for good, until the Mac was restarted, when the date or length of a file was not the
  one it was last closed with. A save took a new date from the host each time, and one the host refused or merged took
  the host's length as well. Three programs that watched one file could hang within a second. A program that writes to a
  file now waits a moment for those that are just opening it. In rare cases, with several programs writing and reading
  one file without a pause, macOS may still hang.
* On a macOS guest, a program that opens a file to read it in the instant another one there replaces it gets the old or
  the new one. It could fail with `Stale NFS file handle` or `No such file or directory`.
* On a macOS guest, a file the host saves again before macOS was shown the last save no longer gets stuck. Programs went
  on finding an older version, a rename over it or a `chmod` failed with `No such file or directory`, and other changes
  from the host could wait behind it until that file changed once more.
* A file cut short by its name has its new length at once. A macOS guest waited up to a second for it each time and
  could then fail with `No such file or directory`.
* `chmod` of a file the host saves in the same moment sets the mode on what was saved. It failed with
  `Operation canceled`.
* On a Linux guest, a program that opens a file in an ignored folder in the instant another one there replaces it gets
  the old or the new one. It could fail with `Stale file handle`, and closing such a file with `Input/output error`.
* On a macOS guest, a program that reads a file while the host replaces it gets one whole version of it, from the first
  moment after mounting. It could fail with `Bad file descriptor`, read a mix of two versions or crash.
* A guest on macOS 27.0 no longer shows an old file for good. That system keeps names and lengths it is told to forget,
  so proj now looks at each changed name again and puts it right. macOS 27.2 does not have the fault, and `proj doctor`
  suggests the update.
* File watchers on a macOS guest hear of every change on the host. Most changes to a file that was already open or
  known went unnoticed, so a dev server did not reload.
* On a macOS guest, a file that one program opens to read in the instant another starts to save it is saved whole. The
  host could get it half written first, and the reader a mix of the old text and the new.
* On a macOS guest with macFUSE, a host change shown to programs can no longer land in another file when a folder is
  renamed in that instant.
* A Linux guest reads a file at its right length while the host replaces it. Under constant reading, a new version could
  be cut off or padded at the length of the one before, and stay so for as long as somebody kept the old one open.
* A file made or changed on the host and saved on a guest in the same instant keeps what the guest saved. The guest
  could go on showing a wrong length, lose the end of the save, or show the older version until the next change.
* A folder made on a guest and renamed at once, as cargo does with `target`, keeps what is in it. The host's word of the
  first name could arrive late and take files with it, or have the next change in the folder refused.
* A file the host has only just made can be deleted, renamed, replaced or given another mode on a guest right away. About
  one in two thousand such changes failed with `No such file or directory` or `Operation canceled`.
* A file that is opened or saved in the first moments after a host starts no longer fails with "not found". The host was
  clearing out what a crash may have left behind, and took files it was only just writing for such leftovers when they
  carried an old date. Cloud projects, whose files are fetched when they are first opened, met it after a restart.
* A very large file the host has only just made can be read on a guest right away. The host reads all of it once before it
  hands it out, and a guest gave up with `Input/output error` when that took more than five seconds.
* A new build of a program that is still running on a Linux guest is read at its own length, not at the old one's.
* A `touch` on the host reaches a Linux guest that was not mounted by root. The guest went on showing the old time, so
  `make` there did not rebuild.
* The file system extension of Proj.app no longer grows for as long as a project is mounted. Every folder listing left a
  few kilobytes behind until the project was unmounted.
* Deleting a file you just made never takes somebody else's file of the same name. When both made one while the guest was
  offline, a delete in the moment the host answered could remove theirs before the guest had shown it.
* A guest shows what the host has when somebody renames a folder while something in it is being made, saved or deleted
  on the guest. A deleted file could stay on the host unseen, and a new one be missing until the next mount.
* What somebody saved in a file you are editing stays in view when your edit is then renamed.
* A save on a guest stays in view when a file was renamed onto that name on the host in the same instant. The host had
  the save, and the guest went on showing the older text until the file changed again.
* A file saved on a guest while the link is coming back does not go back to its older text when the link drops again
  right after. The next save of it there was then refused.
* A file saved in a folder that is renamed in the same moment arrives in the renamed folder. After a dropped link it
  could be refused, or show the text before. When somebody at once made another folder by the old name and what the guest
  made went into that, the guest shows it there.
* Renaming a file over one whose last save is still on its way is no longer refused, which lost what was renamed.
* A file is no longer lost when it is renamed onto a name that holds what an earlier rename left there. When a dropped link
  made that earlier rename look failed, the later one was refused as a conflict and took its own file with it. It now
  fails and the file stays, and the guest shows what the host has at that name. When the file that was to be replaced is
  gone from the host by then, by such a rename or by somebody else, the rename goes through.
* Moving, replacing or deleting a link never takes a file somebody else put at its name while the connection was down. A
  link has no content to tell it by, so a guest now asks the host what is there first. It does the same for a new file
  whose first save failed.
* When a rename is refused, a file somebody else made under the old name shows again. It stayed out of view until the
  next mount.
* A file or link made in a folder that turns out to be a file on the host is told of when the host cannot keep it.
* Renaming a folder onto an empty one in the moment the link drops is no longer reported as failed when the host did it.
  What was then saved in the folder was refused.
* A folder's mode set twice in a row on a bad link shows as it was set last, and a folder whose mode was on its way as
  the host removed it no longer stays in view.
* A mode set on a file after a rename onto it seemed to fail on a dropped link is no longer refused because the rename
  had reached the host after all.
* A file saved, renamed or deleted again after its last save got lost on a dropped link is no longer refused because the
  host had that save after all. The guest took its own older text for somebody else's.
* A mode or date set on a new file that somebody renames in the same moment goes to the file under its new name.
* A file, folder or link made in a folder in the instant the host deletes that folder is no longer lost without a word. Its
  program now hears that the folder is gone, or a notice follows.
* A file somebody makes on the host in the instant after a guest deleted the one by that name shows on the guest. It could
  stay out of view until it changed again.
* What a program writes to a file while an earlier save of it is being merged with a change on the host is saved as well.
  It was lost without a word.
* Deleting or replacing a file in the moment somebody else's version of it arrives never takes that one, which nobody on
  the guest had seen yet. A rename is merged or refused like a save. A delete, or a rename onto another file that came to
  the name just then, fails with `Operation canceled` and changes nothing.
* Deleting a folder on a guest just as somebody puts a file in it fails with `Directory not empty`. The folder went, the
  host refused, and it came back with a notice.
* A folder renamed on a guest as the link drops no longer stays in view under its old name as well once the link is back.
  A file saved in it there was refused. What is being written or deleted in the folder goes along, and so do its ignored
  files.
* Ignored files stay with their folder when somebody renames it on the host while the guest is connected. The guest still
  listed `target` or `node_modules` in it, but opening anything there failed with `No such file or directory`.
* Renaming a file whose last save the host had refused no longer leaves its older version on the host under the old name.
* Saving a file that somebody has deleted or moved away on the host meanwhile makes it anew, if its folder is still
  there. The save was refused and what was written was lost, which could happen without anybody else after a rename that
  seemed to fail on a slow or dropped link.
* A guest shows how a rename ended that took the host too long to answer, with all that is in a folder. It showed the old
  name until the next connection.
* When a save that waited for the link is failed by the host, for example with a full disk, the guest shows what the host
  has. It could go on showing the content that was never saved.
* On Windows, a command that asks a running session for something gets the whole answer, also when it sent input that
  the session had no more use for. The connection could be reset before the answer was read, or its end go unnoticed.
* Connecting to a machine that is not paired yet, just after a request to it in the background was turned down, no longer
  fails now and then. The code compare was refused because the one before it had not quite ended.
* On macOS, `proj exec -i` ends as soon as its command does while input still pours in, when another session of the
  project on the same Mac runs it. It hung for a minute.
* Starting a command with `proj exec` just as another one ends no longer fails now and then with `output buffers are
  full` when that one had the last of the space.

### Changed

* On a Linux guest run as root, synced files are no longer handed to the kernel to read and write directly, which is
  what let wrong lengths through. Ignored folders keep the shortcut, so builds are as fast as before. Writing 50,000
  single lines to a synced file takes 1.2 seconds instead of 0.02.

## 0.5.0

### Added

* `proj sandbox ls` shows the proj version each box was set up with and names the command that updates an older one.
  `--json` adds `proj_version` and `outdated`.
* `proj sandbox rm` and `proj sandbox down` revoke the box's machine once the box is deleted, so a token copied from it
  stops working at once. A revocation that fails is reported with the command to run by hand.
* `proj host --detach` (with or without `--cloud`) keeps hosting after the command returns, so a tool that kills its
  commands after a time limit no longer ends the session. The host runs in a process of its own and writes to a log. A
  signal or a shutdown releases its relay project, which hosting again within 24 hours takes back with its shares.
* `proj stop [PROJECT]` ends a host from another command, detached or not. `--keep` releases its relay project instead
  of deleting it.
* `proj logs [PROJECT] [-f]` prints a detached host's log.
* `proj pending`, `proj accept ID` and `proj reject ID` list and answer the pairing and approval requests of running
  hosts from another command.
* `proj status` and the `session` record show the version of a session, whether it is detached and where its log is.
* `proj host` and `proj join` without a terminal print a `lifetime` record saying that the session ends with the command.
* With `--json`, a command that fails prints one object, `{"error":{"code","message","retryable"}}`, and keeps its exit
  code. A command line that is refused does the same.
* `--json` for `proj cloud push`, `proj share`, `proj accept`, `proj reject`, `proj stop` and the sandbox commands that
  change something (`up`, `down`, `rm`, `key set`, `key rm`).
* `proj login --json` prints the link and code as soon as they exist, without opening a browser, then how the sign-in
  ended.
* `proj sync [PROJECT] [--timeout SECONDS]` returns once every edit made on this machine so far has reached the host.
* `proj completions SHELL` prints a completion script for bash, zsh, fish, PowerShell or elvish.
* Quitting a joined session warns when the files kept only on this machine, which go with it, are over 50 MB or 1,000
  files: the console asks first, the line protocol prints a `notice`.
* `proj status` says when a running session is older than the installed proj and needs a restart.
* The same project can be joined more than once on one device, each time into another folder, and so can several projects
  of one host. The sessions share one cache limit, and a file one of them has is not downloaded again by another. Up to 16
  sessions with one host run at a time.
* A project can be joined on the machine that hosts it, on the LAN, with `--no-pair` and through the relay. The machine
  recognises its own keys, so there is no code to compare and nothing is added to the trust or approval files. A viewer
  stays a viewer, also one approved as such. Through the relay this takes a running host session of that project on this
  device. A host that still runs an older proj asks for the code as before.
* A mount point inside, at or above the folder the project is hosted from on this device is refused, and so is hosting a
  project from inside its own mount.
* Sessions of one project on one device share one peer node, so `proj exec`, `jobs`, `shared` and `machines live` work from
  each of them, and another session takes the node over when the one that ran it ends. The project's host runs the node
  whenever it runs on that device; when it comes back, jobs that ran in a mount meanwhile end with `node-quit` and the
  mount names them.
* `proj sync NAME` waits for every joined session of that name.

### Changed

* With a server that has the change too, a relay project is kept for 24 hours without a host instead of 15 minutes, and
  a paused or disconnected sandbox keeps its access for 24 hours instead of two minutes, so both come back by themselves.
* A lookup or a file open no longer waits behind bulk data on cloud projects and on direct connections: what is in
  flight is held to what the connection is seen to deliver. The window no longer collapses after a pause.
* Direct connections are no longer held to about 1.25 MB per round trip.
* The choice between the relay and a direct connection is judged over several seconds, with a loaded connection's own
  queue taken into account, so a busy path no longer makes the session switch back and forth.
* A dropped relay connection is reopened at once, then with the same backoff as before.
* Deleting files on a mounted project no longer waits a round trip for each one, so `rm -rf` of many synced files is
  limited by the connection and not by its latency. A delete the host refuses comes back in the mount with a notice.
* A large file of a cloud project can be read from the middle before all of it has arrived.
* Git on a mounted cloud project no longer waits for its own lock file: `git add` took 5 seconds and `git commit` 15,
  whatever the size of the change, and now take a fraction of a second.
* `proj cloud push` hands the git claim back when it is done, so git works on every machine at once. It used to answer
  "busy" for half a minute.

### Security

* Guests can no longer write the git state files that make git run a command later: `exec` lines in a rebase todo, the
  merge strategy of an interrupted rebase or cherry-pick, old-style remotes that point at a local path, and object
  alternates outside a git tree. While a rebase with `exec` lines is under way, its todo file reads as missing on guests.
* A branch's `remote` and `pushRemote` and `remote.pushDefault` in a shared `.git/config` may only name a server address
  or a remote with an address in the same file. Git takes any other name for a folder, and a guest could make a folder
  whose hook ran on the next plain `git push`, on the host or on another guest.
* Only the `core` settings git and Git for Windows are known to write are accepted in a shared `.git/config`, and
  `core.protectHFS` and `core.protectNTFS` cannot be switched off.
* `proj cloud push`, `proj host` and `proj doctor` warn when a git remote's address holds a password or token, which
  everyone with the project can read.

### Fixes

* `proj pending` no longer lists a request that was accepted and waits for the other side, and accepting it again says so.
* A session stopped with Ctrl-Z delays other commands by at most a second; it used to be 5 seconds for each look at it.
* A join the server refuses with `too_many_sessions` ends with a message that says so. It used to retry without a word.
* A file, folder or link made on a mounted project while the connection was down for more than about 30 seconds was lost,
  although the program that made it had been told it was saved. It now stays on the guest and is sent when the
  connection is back, and so do deletes. Quitting before that says how many edits never reached the host.
* A relay project that hosting took back is let go of, not deleted, when that hosting fails.
* Two hosts started at once for one directory can no longer both take over a stale control socket, and a host that is
  quitting no longer removes the socket of the one started after it.
* A second `proj host --cloud` of a directory that is already hosted no longer deletes the first host's relay project.
* A host whose output was closed keeps running and still ends on a signal. It used to hang and ignore every signal.
* A session whose control socket was removed while it ran, as a cleaner of temporary files does, no longer hangs when it
  quits.
* A relay host whose machine slept for longer than the server keeps its project no longer quits on wake with "the project
  was deleted". It registers the project again, as it already did after a long absence while awake.
* A control connection that has gone silent is noticed after 45 seconds and replaced. After a network change the host
  could look online for minutes while no guest reached it.
* A sandbox box that boots before its network is up keeps trying. `proj join --cloud` without a console waits up to two
  minutes for the server, and the box's service restarts after an environment error. Boxes made earlier get the service
  change when `proj sandbox up --name NAME` is run again.
* One 429 or 502 to 504 answer from instabox no longer ends `proj sandbox up`. The box is named as soon as it exists, and
  a rerun waits for a box that is still starting.
* A file in a cloud project whose content the server has lost can be saved over, removed or replaced by a rename. Every
  change to it used to fail. A lost `.gitignore` holds up other changes to the project until it is saved again or removed.
  An edit of a large file that the host cannot apply as a difference is sent again whole.
* The default cache cap counts what the cache already holds, so on a nearly full disk each join no longer shrinks the
  cache and downloads the same files again. `proj doctor` reports the same cap.

## 0.4.4

### Security

* A relay guest node, a sandbox box included, accepts the relay host it has pinned (`proj trust pin-host`) without a code
  compare, and only on a resumed handshake that proves both static keys: the offering key must equal the pinned host's
  public keys exactly, the session must not ask for a code, and a denied key is never admitted. Names, machine ids and
  the ephemeral or sandbox flags of the server roster grant nothing, and no other guest gains any trust. The host gets
  `editor` when the box's exec policy names it with `allow-all` (as `proj sandbox up` writes for the creating host),
  otherwise `viewer`, and never more than its roster role. The pin and the policy entry are read again at every
  decision, so `proj trust reset-cloud` or lowering the entry takes effect at once and ends the host's sessions
  without restarting the box.

### Changed

* The automatic keeper no longer uses up the hourly compare budget of the user: each machine has its own six an hour,
  the node 60, the keeper is refused at 48, and a machine whose compare the user declined is not asked again by the
  keeper until the user connects to it or its approval changes.
* A code compare no longer hangs around: the card is withdrawn as soon as the session ends, a machine has at most one
  compare open in each direction, and this machine starts at most six compares an hour. The machine being asked shows
  its card up to two seconds later, after the caller's first step, so a caller that declines raises none.
* The compare card says who is asking: the machine name and whether the server reported it, its platform, whether it is
  a sandbox box, the project, how this machine approved it before and what Editor and Viewer allow. The line record
  carries `machine`, `os`, `arch`, `ephemeral`, `sandbox`, `project`, `unverified` and `via`, and a `UiSnapshot` from an
  older proj no longer parses.
* Proj.app: Shared lists every project with a session on this Mac in its own section, refreshed every 15 seconds in
  the foreground and not again while a refresh is still running, with a Refresh button. A project that fails or has
  machines it could not ask shows that on its own, and a relay project without a session shows what it needs.
* `proj shared ls --json` prints `{"files": [...], "skipped": [...]}` instead of a plain array, and `proj jobs --json`
  prints `{"jobs": [...], "skipped": [...]}`. Each skipped machine is `{"machine", "name", "code", "message"}` with a
  `code` of `unpaired`, `offline`, `timeout`, `denied` or `error`. A partial list still exits 0.
* `proj jobs --all` asks every approved machine online, not only those this machine started a job on.

### Fixes

* Listing shared files or jobs on other machines no longer starts a code compare, and no longer waits on one machine
  after another: the machines are asked together, each gets at most 8 seconds and is then reported as skipped with the
  code `timeout`, and a machine whose previous ask is still running is not asked again by the next listing. A machine
  that is not approved, or has not approved this one, is reported as `unpaired`.
* A LAN session that one side closes while it is still comparing codes now ends the other side's stream too, so a
  machine that declined a compare no longer keeps the other one's compare slot for a minute and makes its next
  connect time out.
* A sandbox box that this host approved no longer makes the host's code compare card appear and stack: the box
  answered every dial with a compare nobody could see. A box made by an older proj still does that until it is set up
  again with `proj sandbox up --name NAME`, but its asks are declined without a card on this machine.

## 0.4.3

### Fixes

* `proj login` on a machine that an older proj registered no longer stops at the server's 426 `upgrade_required`
  answer to its sign-in check: it signs in again, which is what that answer tells you to do.

## 0.4.2

### Added

* `proj sandbox options [--json]` lists what the instabox plan behind the stored key can start a box from: the allowed
  sizes, the built-in templates proj can run and the account's ready snapshots, each with the size it starts at and
  whether that size is fixed.
* `proj sandbox up --template TEMPLATE[@VERSION]` and `--snapshot SNAPSHOT` (an id or a name) start a box from another
  built-in template or from a personal snapshot instead of always `agent-browser`. The template, snapshot and size are
  checked against the plan before anything is created, and a snapshot's size lock and workspace are honoured.
* Proj.app: the New Sandbox sheet has a Start from picker (templates and your snapshots) and a Size picker limited to
  the sizes the plan allows, in place of free vCPU and memory steppers.

### Fixes

* Proj.app: the New Sandbox project list is refreshed whenever the sheet opens and when the Sandboxes screen appears, so
  a relay project hosted after the app started is listed.
* An instabox `template_not_allowed` error no longer names `agent-browser` whatever the box was started from, and
  `template_job_only` is explained.

## 0.4.1

### Breaking changes

* Peer protocol 2: the peer hello carries a per-run instance id, so a machine on 0.4.0 and one on this release refuse
  each other's peer sessions ("update proj on both"). Update every machine of a project together.
* Releases are signed. `proj update` downloads `SHA256SUMS` and `SHA256SUMS.sig` and accepts an archive only when both
  the Ed25519 and the ML-DSA-65 signature over the tag and the manifest verify against the keys built into the
  binary (`release-keys.txt`); a release without a valid signature is refused, so `proj update --version` can no longer
  install 0.4.0 or older. `install.sh` and `install.ps1` still
  check only the per-asset `.sha256` file, because ML-DSA cannot be verified in shell; the 0.4.0 and older updaters
  do the same, so the update to this release is the last one that trusts the checksum alone.

### Security

* The release signing key lives only in the `macos-signing` environment and reaches a single workflow step; the
  signer is built in a job that never sees the key, and the signature is verified against the keys built into the
  signer before a release is published.
* A deny or a forget of a machine now ends its detached jobs even when its peer session has closed; before, only a
  caller with an open session was swept.
* `proj exec --on auto` only places a job on a machine that approved this one, and a viewer is refused.
* A machine that crashed no longer leaves its remote jobs running unseen: a job record with the process start time is
  kept per running job, and the next node start ends every job whose node died and logs a `node-crash` exit. A spawn
  retried across a restart of the target is refused instead of running twice.
* After a deploy, a 0.3.x client that asks for a sign-in challenge is told to run `proj update`, and a new sign-in
  retires the account's machines that were registered before the post-quantum keys.

### Performance

* Range and fill writes of the guest cache land on the cache's lander thread instead of the connection reader, so a
  large cold read no longer stalls other replies; a foreground read and the startup verifier share one hash of a
  blob instead of both hashing it, and the verifier reads at idle I/O priority.
* LAN peer sessions use the TCP socket directly: the socketpair and its two copy threads are gone.
* A peer session starts one request worker and grows to four only while all are busy; the FUSE worker pool is sized
  to the machine (2 per core, 8 to 32); the fleet view is rebuilt when something changes instead of every second.
* The second-terminal mirror skips the snapshot clone when nothing changed.
* The server draws shared-storage part memory from a 2 GiB pool (`SHARED_PART_MEMORY`, at most 8 GiB) in which every
  account and every client address is owed a floor, a body that sends nothing for 15 seconds or stays under 64 KiB/s
  is cut, and one account alone can still use the whole pool.

### Added

* `proj shared reset-epoch PROJECT [--yes]` lets a project's owner recover a machine whose shared key epoch mark is
  above the server's after the server restored a backup that lost its newest epochs: it asks the server for the latest
  epoch, shows what changes, confirms (a terminal prompt, or `--yes`), lowers only that project's mark to the server's
  epoch and appends a line to `state/audit/shared.jsonl`. It is a human recovery step, never run automatically, and
  has to be run on every machine that remembers the higher epoch.

### Fixes

* A full cache disk evicts the coldest cache blobs and retries the write once, names the volume in an alert and fails
  the read with ENOSPC instead of EIO.
* A shared upload that is cut off keeps its object and resumes for up to 15 minutes without progress instead of being
  deleted; a key rotation after a deny is retried until it succeeds, and two denials within ten minutes both rotate.
* A relay host that was away for minutes registers its project again under the same name when the server removed it,
  and the server keeps a relay project for 15 minutes after its host leaves. Going online never adopts or deletes a
  relay project of the same name, and a host the server replaced never deletes the project.
* A slow first-contact prompt or dial no longer freezes the peer dispatcher.
* A failed temp pull leaves no partial file behind, the temp pull tree is swept after a day or above 8 GiB, and a
  shared publish names its copy only after its record is written.
* The agent skill refresh notice is not printed by commands that pass another program's output through.
* The host console's help sheet lists the `d` and `o` keys.
* Each LAN project of a machine has its own shared-files store (`lan-<host>-<project>`) instead of one store per host,
  so two `proj host` folders on one machine no longer share files or offers. A node that starts beside a running one
  in the same store no longer deletes the other's unfinished shared copies.
* A node that starts removes the shared-file stores of other relay projects that no node has used for two days and of
  LAN projects unused for 30 days, which a relay project's deleted-and-recreated id left on disk forever; it never
  touches a store a running node holds or a cloud project's. The old one-store-per-host LAN stores are removed the same way. `proj shared put --help`, the README, the docs and the
  skill now say that files are kept for as long as the project exists, that a relay project's go with its session and
  that `--tmp` files go when the session ends.
* `proj update` and the first command of a new release say once to run `proj skills install` when an installed agent
  skill is behind; nothing refreshes it on its own.
* The messages an agent can read (`proj env` on stderr, the `build cache` line of `proj doctor`, the agent skill) no
  longer carry the command that turns the build cache on; they say the cache is off and that only the user turns it on,
  in their own terminal.
* `proj doctor` gains an `account key` check when signed in: it compares the key the server holds for this machine as
  host of your relay projects with this machine's identity and says "run `proj login` again" when a login predates the
  identity migration (skipped when the server cannot be reached). A key mismatch or unusable host key on connect now
  says to run `proj login` again on the host.
* `proj shared rm` on another machine's file of a relay or LAN project stops before sending and says that only the
  machine that shares a file can remove it, and on which machine to run it.
* `proj share PROJECT EMAIL` for an address that already is a member says that the role changed at once (or that it is
  unchanged) instead of that access starts when they accept.

## 0.4.0

### Breaking changes

* Protocol version 3 is a hard cut with no classical fallback and no mixed-version sessions. A host and a guest on
  different sides of it refuse each other, and the older side is told to run `proj update`; update every machine of a
  project together.
* Identity files are version 3: an X25519 key plus an ML-KEM-768 key, with a new fingerprint. The first proj command
  after the update sets the old `identity` and `peers` aside as `identity.v2` and `peers.v2`, creates a new identity
  and prints a notice. Run `proj login` again, pair LAN peers again, and expect the first join of each relay host to
  compare a code again.
* `proj key show --export` prints a `proj-pub3:` line with both public keys, and `proj trust add` refuses the bare
  32-byte key of an older proj with exit code 2.
* The build cache is opt-in and off by default everywhere: `proj run`, `proj shell`, `proj env` and the Builds view run
  plainly until `build_cache.enabled` or a project's `enabled = true` turns it on.
* Membership of a cloud project is by invitation only: `proj share` invites an address, and membership starts when the
  invitee accepts. Nothing is shared with an address before that.
* Sandbox machines are limited to one project and to the editor role at most, and a relay host approves each guest
  machine itself: a guest attaches only with the host's approval of its key.

### Windows

* On Windows, `proj join` no longer makes the project the mount point, because tools such as Claude refuse to run when
  their working directory is a mount point. A plain `proj join` mounts a base volume at `.\<project>` and shows the
  project as the folder `.\<project>\<project>` inside it; `proj join --into DIR` (also with `--cloud`, and a drive such
  as `--into X:`) picks the base. A second `proj join` into a base that is already mounted attaches its project to the
  terminal that owns the base over the control socket and shows it in the same full console, with the owner running the
  session and mirroring its screen (diffs open only in the owner's terminal); quitting the owner unmounts the base and
  ends every project in it, and the other terminals then exit with a message (exit code 5, also when the owner is
  killed). `proj join PATH` keeps mounting the project at `PATH`. `proj doctor` gains a `base mounts` check that lists
  the running bases and their projects, and `--mount` recognises a base. Terminals of one base must run the same proj
  version.

### Going online from a LAN host

* A running LAN host can go online without restarting: `proj host --upgrade [NAME]`, the `o` key in the host console,
  the `online` stdin command, the Go online button in Proj.app and the control socket's `go_online` all register the
  folder as a relay project and add that front beside the LAN one, so cloud-only machines such as a sandbox can join it
  while LAN guests stay connected and nothing re-pairs (it needs `proj login`). `proj host --offline [NAME]`, `o` again,
  `offline` and `go_offline` end only the relay front and delete its project; going online works again afterwards. A
  relay project is still a session: quitting the host ends it. `proj sandbox up` offers the upgrade for a LAN-only host,
  or prints the command when it has no terminal. The host's `session` record gains `online`, and `revoke` and `forget`
  now act on the LAN trust store and the relay approvals together.

### Build cache

* The build cache is now opt-in and off by default. `proj run`, `proj shell`, `proj env` and the Builds view run plainly
  (no cache token, no network call) until you enable it with `proj config set build_cache.enabled true` or
  `enabled = true` under `[cache]` in a project's `.proj`; a `.proj` that sets only `tools` or `namespace` stays off.
  `proj env` prints nothing on stdout and one line on stderr while it is off, and `proj doctor` reports it as off
  (opt-in). The installed agent skill now tells agents never to use the cache unless the user asks for it, so run
  `proj skills install` again to update the agent guide.

### Post-quantum transport and identity

* Post-quantum transport, protocol version 3. A host answers a guest from before version 3 with the new reject code
  `Outdated`, and the guest tells the user to run `proj update`. The handshake is Noise `XXpsk3` for pairing and `IKpsk2` plus a
  confirm message for resume, with ML-KEM-768 mixed in through the Noise pre-shared key slot, so session keys stay
  secret if either X25519 or ML-KEM-768 holds and recorded traffic cannot be decrypted later by a quantum computer.
  Handshake messages are now up to 8,192 bytes, and the mDNS `v` field is 3.
* A machine identity is now an X25519 key plus an ML-KEM-768 key (an identity file of 104 bytes). The key id is a hash
  over both public keys and the fingerprint is its first 8 bytes, still 16 hex digits. The first proj command after the
  update keeps the old identity and trust file as `identity.v2` and `peers.v2`, creates a new identity and prints a
  notice: run `proj login` again and pair LAN peers again. The `peers` file now stores each peer's key id and both
  public keys.
* `proj key show` prints the fingerprint; `proj key show --export` prints the `proj-pub3:` line with both public keys.
  `proj trust add` takes that line and refuses a bare 32-byte key with a usage error. `--fingerprint` is kept as an
  option that changes nothing.
* The 8-character pairing code can no longer be ground offline by a man in the middle: the guest commits to its keys,
  hello and nonce in its first message, so an attacker gets one guess per attempt.
* A replayed resume message no longer occupies a guest slot: a session exists only after the final confirm message
  verifies.

### Relay trust root

* A relay host is now the trust root for its guests. A guest attaches only when its key is approved on the host machine,
  not denied, and on the server's roster, at the lower of its roster role and the ceiling the host set; the server can
  remove or downgrade a key but never add one or raise a role. Approvals live in `approved` and `denied` beside `peers`
  (both 0600, checked by `proj doctor`). An approval holds in one place only: a relay project by its server, its
  owner (the hosting account on the host, the verified host machine on a guest) and its name, which outlive the
  session's id; a cloud project by its server and id; or the LAN. Hosting refuses a server that creates the project
  under another name than the one asked for. The server therefore cannot list a machine
  approved for one project on another's roster and have it attach, call or get a key there without a fresh approval.
  A deny holds everywhere. Approvals written by earlier builds of this release have no scope: they count only for LAN
  peer sessions, so relay guests and cloud machines approved with them compare the code once more. Writers of the
  approvals hold `approvals.lock`, so a running host and `proj trust` or `proj forget` never drop each other's change.
* First contact on a relay project uses the pairing code in both directions. The host shows the machine's name,
  fingerprint, roster role and code; `a` approves at the role shown, `v` approves as a viewer, `r` rejects and `d`
  rejects and denies the machine until `proj trust allow` (line protocol: `accept [ID] [viewer|editor]`, `reject [ID]`,
  `deny [ID]`). The guest shows the same code and confirms it with `y` or `confirm yes`. Only one approval is open at a
  time; another new machine is turned away with "the host is approving another machine" and retries. A rejected machine
  is not prompted for again for 10 minutes, doubling with each reject up to 24 hours, and the third reject denies it; a
  prompt that times out or that the machine drops keeps it out for a minute, so no machine can hold the only prompt. A
  roster role above the stored ceiling asks the host, without a code, whether to raise it.
* Guests pin a relay host per account and host machine (`cloud-pins/v3/<account>/<machine>`) instead of per relay
  session, so a new session id keeps the pin. A guest with no pin asks the host to show the code and pins the host only
  after both sides confirmed it; a changed host key is refused and the pin kept. The guest also records which host
  machine each relay project was verified with (`cloud-pins/v3/.hosts/<project>`) and refuses a later answer from the
  server that calls the project cloud-hosted or names another host machine, so the server cannot swap the host without
  a code. A reconnect is accepted only from the host keys the user verified; a reconnect that would need the code
  compared again ends the guest with a hint to run `proj join` again. `proj trust reset-cloud PROJECT` clears a relay
  pin and that record too. The account part of the pin path is now a domain-separated hash over the length-prefixed server
  URL and user id; pins written under the earlier tag are not found, so the first join after the update compares the code again.
* Revoking a relay guest (`x` in the host view, or `proj forget` while the host runs) removes its approval, denies its
  key and drops its sessions, and does the same for every machine approved through its vouches, directly or through
  another vouched machine; the host view and the line protocol name the machines removed with it. A machine name with
  control characters is stored with spaces in their place, so a revoke never fails on the name, and a revoke that
  cannot be saved still drops the sessions and says so. `proj forget` on a relay host also denies a machine it never
  approved, by fingerprint while the host runs or by full key id. `proj trust allow SELECTOR` lifts a deny; the machine
  then needs a fresh approval. `proj trust list` shows approved and denied relay machines with how each was approved.
* A relay host keeps at most 256 approved machines, at most 32 approved through one guest's vouches, and takes at most 4
  vouches a minute from one guest, so a flood of vouches cannot grow the approvals file past what proj reads back.
* A relay host that loses its control channel to the server for 60 s cuts every guest session, on the relay and on a
  direct QUIC path, and admits nobody until the first roster after it reconnects.

### Membership and sandboxes

* Sharing a cloud project is by invitation only. `proj share PROJECT EMAIL` and the dashboard invite any address that is
  not a member yet; the invitation expires after 7 days and membership starts when the invitee signs in with that
  address, verifies it and accepts the invite in the console, the web dashboard or Proj.app. The server answers every
  address the same way, so an invitation does not reveal whether an account exists, and an address that already is a
  member changes role at once.
* A sandbox machine is scoped to the project its enrollment key was made for and holds at most the editor role there,
  never more than the machine that enrolled it. Every other project looks missing to it, and an ephemeral machine
  cannot enroll others. `proj sandbox up` asks for the editor role.
* `proj sandbox up` approves the box before it joins a relay project: the setup now runs in two phases, prints the
  box's `proj-pub3:` key after sign-in, and pins the relay host in the box with the new `proj trust pin-host ACCOUNT
  MACHINE KEY` before `login`. When this machine is the host it approves the box over the control socket (`approve`
  request); when it is a guest it vouches for the box over its own session, which the host takes from an editor or
  owner up to its own ceiling. The new config key `relay.vouch` (`ask` or `auto`, default `ask`) decides whether a
  guest's vouch is shown on the host as a prompt for a sandbox that guest is creating, or approved at once; a box this
  machine creates as the host is approved over the control socket and never asks. The creating machine must have
  joined the project once to verify the host, and refuses to set up a box when the server no longer names the host it
  verified. A vouch prompt checks its voucher again when it is accepted and ends when the voucher is denied, and the
  approvals refuse a vouch from a denied voucher. A box's approval, made over the control socket or through a vouch,
  holds for that relay project only and
  lapses 24 hours after it was made, renewed every 10 minutes while the box is attached.

### Remote machines: exec, jobs and machines

* `proj host`, `proj join` (also with `--cloud`) and the sessions the console starts now run a peer node once the
  session is up. It answers other machines of the project (inventory, remote jobs, shared files) under this machine's
  approvals and exec policy, and stops before the session ends: its remote jobs are killed and temporary offers and
  pulls are removed. Relay and cloud projects signal through the proj server.
* LAN projects signal through the host, over the existing sync sessions: guests announce their node, the host fans out
  presence and beacons, sets sessions up (at most 20 opens a minute per guest, 8 sessions per machine and 2 per pair)
  and splices the session's encrypted segments between two guests under a 2 MiB credit window per session, until a
  direct QUIC path over the local interfaces takes over. A guest reaches the host's own node at the host's listener,
  which takes only guests paired with it. The sync sessions of relay and cloud projects still refuse peer signalling,
  and peer messages stay refused on every sync session.
* Another machine's exec request that the policy leaves to the user shows a card with the caller, its fingerprint and
  role, the command escaped (the start and the end of one too long for the card, with how many bytes are hidden
  between them), its folder, environment names, pty, whether the job takes input, and limits: `a` allows once, `A`
  allows and remembers the exact command and is off while any of it is hidden, `r` rejects, `d` rejects and denies the
  machine. Proj.app's approval card shows the command the same way, never in a scroll view, and keeps Allow and
  Remember off while any of it is hidden. A first session with a machine shows
  the pairing card with both codes: `a` approves (as viewer when the other machine opened the session, which then
  needs `e` to approve it as editor), `v` approves as viewer, `r` rejects. A session that did not resume against a
  pinned key always shows the code, even for an approved machine: only a resume proves the caller holds both its
  X25519 and its ML-KEM-768 key. A card answers only the key pressed for the card already on screen, and an exec,
  code compare or pairing card takes no answer for 750 ms after it comes up or takes another's place, in the console
  and in Proj.app. On the line protocol these are
  `exec_request id=N caller=.. fpr=.. role=.. argv=.. shell=0|1 cwd=.. pty=0|1 stdin=0|1 env=.. truncated=0|1`
  (`truncated=1` when the session cut the request on its way, which may then be allowed but not remembered) answered
  with `exec allow N
  [remember]` or `exec deny N [forever]`, and `pairing ... ask=peer` answered with `accept N [viewer|editor]`, `reject
  N` or `confirm yes|no`; `remote jobs=.. incoming=.. outgoing=..` reports the node's work. With no console attached
  and the line input closed, a request the policy would ask about is refused.
* New commands for the machines of a project, found from the current directory (`--project` to pick another):
  `proj machines live` and `proj machines show M`, `proj exec --on M|auto [...] -- ARGV` (or `--shell 'STRING'`),
  `proj jobs` with `logs`, `attach`, `input`, `signal`, `kill`, `wait` and `forget`, and `proj shared put|get|ls|rm|tmp|
  usage|clean`. `exec` and `jobs wait` exit with the remote exit code (128 + a signal) and 255 when proj itself failed;
  `--json` prints one JSON object per line for streams. `proj machines` and its `--json` output are unchanged.
* Exec is opt-in per machine: `exec-policy.toml` starts in mode `off`, and a machine runs another's command only for a
  key it approved itself as an editor. Modes are `off`, `ask` (always prompt), `allow-list` and `allow-all`, as the
  default or per caller, with allow and deny patterns and exact shell strings. A sandbox box starts in `allow-all` for
  approved editors, so its creator runs commands there without a prompt. Jobs belong to the machine they run on and end
  when its `proj host` or `proj join` quits (reason `node-quit`); revoking or denying a caller kills its running jobs
  (`caller-revoked`). A node keeps at most 64 jobs and a finished job's output for an hour, and logs every decision and
  exit to `state/audit/exec.jsonl`. `--on auto` places a job on the machine with the most free CPU that takes exec and
  matches `--os` and `--arch`; `-d` detaches and `proj jobs` follows the job.
* `proj exec policy show|mode|allow|deny|shell|rm|test|init|audit` edits and explains this machine's local
  `exec-policy.toml`; it is never changed over the network. A sandbox box runs `proj exec policy init --sandbox` with
  its creator's key id before its join service starts, so the creator runs commands there without a prompt.
* Exec hardening: a bare pattern (`git **`) matches only a bare argv[0] found through the node's `PATH`; a program named
  by a path needs a pattern that spells out its canonical path, a program inside the project needs `./path`, and an
  argv[0] with `..` or one that does not resolve to an absolute file is refused as invalid. `A` remembers a program
  named by a path by that path. The canonical file runs. Deny rules now also apply inside `env -S`, `nice`, `timeout`,
  `sudo`, `sh -c` and other wrappers, to shell strings in every mode, and fold case on macOS and Windows; new built-in
  denies cover git `-C`, `--git-dir`, `--work-tree`, `--upload-pack`, `--receive-pack`, `--exec`, `--output`,
  `fetch -u`, `grep -O`, `rebase -x`, `bisect run`, `submodule foreach` and `filter-branch`, cargo `-Z` and a
  `--manifest-path` outside the working directory, `ssh`/`scp`/`sftp` `-S -o -F`, `vim -c +cmd`, `emacs --eval`,
  `less +cmd` and `man -P`, `git config --edit`, a `git config --global|--system|--file` write of any key but
  `user.name`, `user.email`, `init.defaultBranch` and `color.ui`, and a repository `git config` write of a key that
  runs a program or loads config (`core.fsmonitor`, `core.pager`, `core.editor`, `core.sshCommand`, `core.hooksPath`,
  `alias.*`, `url.*`, `protocol.*`, `diff.external`, `credential.helper`, `filter.*`, `include.path`,
  `submodule.*.update` and the like); `awk` and `watch` are wrappers. Shell substitutions
  nested more than 8 deep are refused instead of followed. A project program reached through a `PATH` entry inside
  the project counts as inside it even when it links out. A caller may no longer set code-loading variables such as
  `MAKEFLAGS`, `NPM_CONFIG_*`, `RUSTFLAGS`, `CARGO_TARGET_*_RUNNER`, `PYTHONPATH`, `PERL5OPT`, `JAVA_TOOL_OPTIONS`,
  `HOME`, `EDITOR`, `BASH_FUNC_*` or the proxy and certificate variables, and an `[env] caller` glob that could reach
  one, such as `*`, is a policy error. On Windows the default pass list adds `SystemRoot`, `PATHEXT`, `TEMP`, `TMP`,
  `USERPROFILE`, `COMSPEC`, `ProgramData`, `APPDATA` and `LOCALAPPDATA`. A prompt left unanswered holds its caller off
  for a minute and counts toward the hour's ban with rejections. A job that runs git gets proj's hardened git config and
  `GIT_CEILING_DIRECTORIES`, so git no longer reads a local or `ext` remote there, plus `core.sshCommand=ssh`, no
  credential helper and `core.pager=cat`; every job gets `LESSSECURE=1`. The home folder as a working directory needs
  `cwd_any`, and `limits.wall` is at most 30 days. Processes a job started are killed with it even after `setsid`: a
  kill, wall limit or revocation looks for them again at once and shortly after, and the final kill stops what it
  finds before killing it. On Linux jobs die with the node. A kill nobody asked for is reported as
  `killed`, not `cpu`. The audit log keeps ten 8 MiB files, logs at most 20 refusals a minute per key with the command
  capped and digested, and is rotated under a lock. At most 4 code compares opened by other machines are shown at once
  and 6 an hour; a card names the machine as this one stored it, or marks the server's name as unverified.
* The control socket of a session also takes JSON requests, one per line, answered by event lines that end with
  `{"t":"end"}`; a quiet stream gets a keepalive every 10 seconds and is cut after 60 seconds without a line.
* The console has two new views, Machines (key `5`) and Jobs (key `6`); Account and Help move to `7` and `8`. Machines
  lists the project's online machines with their load and edits this machine's exec policy rules (`m` mode, `n`
  pattern, `S` shell string, `x` remove), and exec requests from other machines are answered there. Jobs follows the
  output of a job and signals, kills or forgets it; a quiet job's output is asked for less often, down to every 4.8
  seconds. While a console is open, only machines this one started jobs on are asked for them, never one this machine
  has not approved, and a machine that does not answer is asked less often each time, up to every 5 minutes.
  `proj jobs --all` asks a machine this one started no job on only over a session already open to it and otherwise
  names it as not asked, so a listing never starts a code compare; `proj jobs --on M` still asks it. A session op
  judges which machines are approved by the approvals of its own project, as the node admits them.
* `proj doctor` checks `approvals.lock` and `shared-epochs` in the trust directory as it checks `approved` and
  `denied`: a regular file of this user, mode 0600.
* A second terminal of a base hears only the feed rows that changed since the last frame, and a command it answers
  from an exec request it was shown cut is allowed but never remembered.
* The agent skill gains a section on remote machines and shared files and a reference, `references/remote.md`, and the
  line protocol reference now covers `exec_request`, `exec allow|deny`, `ask=peer` and `remote`. It tells agents to put
  `--` before the remote command, to use `--json`, to leave exec policy and approval prompts to the user, never to
  target a machine the user did not name and to prefer detached jobs for long work. Run `proj skills install` again to
  update it.

### Shared files

* `proj shared put|get|ls|rm|tmp|usage|clean` shares files between the machines of a project. They are not part of the
  synced tree and do not appear in the mount. A file is at most 4 GiB.
* On relay and LAN projects a file stays on the machine that shared it, under its state directory, and is served while
  that machine's session runs. `--tmp` files go when the session ends; `--keep DUR` gives one an expiry. A pull goes to
  a `.proj~pull-...part` file beside its destination and is renamed into place only when its BLAKE3 hash matches.
* On a cloud project a file is sealed on the sending machine before it is uploaded: XChaCha20-Poly1305 in 1 MiB chunks
  under a random per-file key, with the name, size and hash in a separate sealed record, so the proj server holds
  ciphertext and no names. The file key is wrapped under a project key, which is wrapped for each machine with an
  X25519 plus ML-KEM-768 hybrid wrap; a machine opens a wrap only from itself or from a key it approved for that
  project, and wraps the key only for those. When a member or machine loses access the key rotates to a new epoch and
  file keys are wrapped again without re-encrypting content. A node also starts a new epoch when a machine that may
  hold the current key is denied on it, where the server allows one.
* A machine keeps the highest key epoch it held for each project in `shared-epochs` beside its identity (0600) and
  refuses to seal a file or start an epoch when the server names an older one, so a server cannot roll a project back
  to a key a removed machine still holds. A machine handed the key by another stores its own wrap of it, at most every
  30 minutes per epoch, so the key does not go with the machine that handed it over.
* Cloud shared files need the project owner's `cache` plan as an entitlement only: the build cache stays opt-in and
  these commands never use it. The limits are 1000 files per project and the owner's cache allowance, in a counter of
  its own beside the build cache's. The project owner sets the retention in the web dashboard: `keep` (until deleted),
  `after-session:<n>h|d` (the default is `after-session:24h`: temporary files go that long after the project's last
  session closed, other files stay) or `age:<n>h|d` (files go that long after they were shared). The dashboard lists
  each file's id, size, scope, age, expiry and publisher machine and can delete files; names are encrypted, so only
  the CLI and Proj.app show them.
* The node keeps the shared storage key without a command: at start, when the roster or the machines online change, on
  a rotation notice and every 5 minutes. It hands the key to machines it has approved; a machine it has not approved
  gets the code compare when both are online, and a machine without the key waits for it, with `put` and `get` exiting
  5 meanwhile. What the keeper did or could not do shows as a hint line.
* A downloaded shared file keeps its shared name only when this machine can create it as one plain entry, by the same
  rule peer offers use; on Windows that refuses every device name, `CONIN$` and `COM¹` included, and names ending in a
  dot or a space.
* Pulls go to the current directory or `--to PATH` (never cleaned up by proj), the downloads folder with `--downloads`,
  or with `--tmp` a private path under the state directory that the running session deletes when it ends.
* `proj shared put` of a file on a cloud project no longer writes an encrypted copy to the state directory first: it
  hashes the file, then seals it 8 chunks at a time on all cores and sends each part as it fills. A chunk that no
  longer matches the hash taken for the sealed record stops the upload before it is sealed, and the upload is removed;
  an interrupted upload seals the same bytes again and sends only the parts the server is missing. Downloads fetch up
  to 3 ranges at once, open 8 chunks at a time on all cores and still verify both hashes before the file is renamed
  into place. Pulls of large files from another machine keep up to 3 ranges in flight.

## 0.3.2

* On Windows, proj no longer needs `HOME`: from PowerShell or cmd, where it is unset, every command failed with "cannot
  locate the proj directories". The config file lives in `%APPDATA%\proj` and state and cache in
  `%LOCALAPPDATA%\proj`, taken from the shell's known folders, so PowerShell, cmd and Git Bash share one identity.
* On Windows, `proj config edit` no longer needs `sh`: it opens `VISUAL` or `EDITOR` through cmd, default Notepad, and
  `proj shell` without `SHELL` starts PowerShell 7, else Windows PowerShell, else `%ComSpec%`.

## 0.3.1

* Windows support, native and without WSL. `proj host` runs on Windows 10 and 11: the engine opens every path beneath
  the project root through NT handle-relative opens that refuse reparse points, replaces files with POSIX-semantics
  renames guarded against a concurrent writer, keeps POSIX modes in the WSL-compatible `$LXMOD` attribute and watches
  the tree with `ReadDirectoryChangesExW`, pairing a delete and create of the same file id into a rename.
* `proj join` mounts on Windows through WinFsp's native file system API (not its FUSE layer), loaded from the
  installed WinFsp at run time. The mount point is a directory that does not exist yet or a free drive letter such as
  `P:`; host changes reach Explorer and editors as change notifications, and symlinks are real NTFS symlinks.
* Private files, sockets and processes use Windows primitives: owner-only protected DACLs, AF_UNIX control sockets
  that check the peer's user SID, job objects for build tasks (Ctrl-Break, then termination) and a console control
  handler for Ctrl-C.
* Releases ship `proj-x86_64-pc-windows-msvc.zip` and `proj-aarch64-pc-windows-msvc.zip` with a static C runtime.
  `irm https://proj.sh/install.ps1 | iex` installs `proj.exe` to `~\.local\bin` with the same SHA-256 and archive
  checks as `install.sh` and adds it to the user `PATH`, and `proj update` replaces a running `proj.exe` by moving it
  aside first. Copies managed by Scoop, winget or Chocolatey are left to their package manager.
* `proj doctor` on Windows checks WinFsp, symlink creation (Developer Mode) and long path support.
* Relay projects are sessions. proj Cloud deletes a relay project, with its members and invites, when its host quits
  (`proj host --cloud` deletes it on the way out) or has been disconnected for two minutes, so a project hosted from a
  laptop no longer lingers in `proj projects` and the dashboard. `proj host --cloud NAME` creates it again next time.
* `proj sandbox` provisions instabox sandboxes from this machine with your own instabox API key, which stays local
  (`proj sandbox key set`, or `INSTABOX_API_KEY`). `proj sandbox up PROJECT` creates a box, installs proj, signs it in
  with a single-use enrollment key from proj Cloud and runs `proj join` as a systemd service with the project at
  `~/<project>` (`--mount`, `--cd`, `--name`, `--vcpus`/`--mem-mib`). `ls`, `down` (delete, pause or keep the box) and
  `rm` manage them.
* `proj login --enroll-stdin` (or `PROJ_ENROLL_TOKEN`) signs a machine in with an enrollment key instead of the device
  flow. Such a machine is ephemeral: proj Cloud deletes it two minutes after its last connection ends.
* A guest `utimes` with nanoseconds now rides in the first commit on file systems that store coarser timestamps,
  instead of being dropped when the stored time differs from the requested one.
* Proj.app has a Sandboxes screen: it stores or removes the instabox key through `proj sandbox key` (the key goes to the CLI on stdin
  and lives in the CLI's private config file, shared with the command line), lists boxes, creates them with a project
  picker and size options, and stops, pauses or deletes them. Project cards gain a Sandbox button and say that a relay
  project is removed when its host stops, and the project list refreshes when a hosting session ends.

## 0.3.0

* Proj.app, a native macOS app, ships with each release as `Proj-macos.zip` (universal, Developer ID signed, notarized;
  macOS 27 or later) with the command line tool inside at `Contents/Helpers/proj`. On macOS 27 and later `install.sh`
  installs it to `~/Applications/Proj.app` and links `proj` to the bundled tool (`PROJ_NO_APP=1` installs the bare
  binary), and `proj update` run from the app replaces the whole app with the same checks plus the signature. The app
  drives updates through `proj update --json`. A bare binary keeps updating itself, and `proj update --check` mentions
  the app.
* `proj update --json` prints one object: `{"current", "latest", "available", "target", "path"}` with `--check` (exit
  code 10 still means an update is available) and `{"updated", "from", "to", "target", "path"}` otherwise.
* A native FSKit backend for `proj join` on macOS: `mount.macos_backend = "native"` selects it, and `auto` uses
  it alone whenever `Proj.app` is installed, never loading macFUSE then; macFUSE is optional.
* On a macOS guest, a burst of host creates is replayed in parallel, so a 3000-file burst lists in full in about 1.1 s
  instead of 3.7 s, and a new file in the project's top directory shows in about 0.05 s even during such a burst.
* The first `proj join` right after installing or updating Proj.app waits for macOS to register the file system module
  instead of failing with "File system named proj not found".
* Kernel extension support is removed: macOS mounts only through FSKit, either proj's own module or macFUSE's FSKit
  backend (libfuse is always asked for `backend=fskit`). `mount.macos_backend` takes `auto`, `native` or `fskit`; a
  config that still says `kext` is read as `auto` with a one-time warning, and `proj doctor` no longer has a kernel
  extension check.
* An animated start-up screen, and a closing screen that shows cleanup while a session shuts down.
* The console is redesigned: every page is built from titled boxes that tile the whole terminal, with a compact layout
  under 110 columns, two columns up to 160, and a full layout above that. The header shows key and value status on the
  right and the footer names the layout in use. Home gives Machines and Invites a real share of the screen, Builds shows
  the selected task's details and log beside the task list, and Sync shows peers and transfers.
* Each launch opens on a randomly chosen look of the wordmark for the terminal's size: four orientations of the large
  3D art, and several styles for the smaller sizes; the closing screen uses the same launch's look.

## 0.2.1

* Repositories with submodules work in cloud projects. The git guard accepts `submodule.active` and the
  `submodule.<name>` keys `url` (https, ssh or scp-style only), `active`, `branch`, `shallow`, `ignore`,
  `fetchRecurseSubmodules` and `update` (`checkout`, `rebase`, `merge` or `none`; `!command` is still refused), and a
  submodule's own `.git/modules/<name>/config` may set `core.worktree` when it leads to a folder inside the project and
  outside every `.git` tree. Before, the host refused such a `.git/config` and git on the guest failed with an I/O error.

## 0.2.0

* `PROJ_BUILD_HOME` bakes a default `PROJ_HOME` into a build, so a development binary such as `proj-dev` keeps its own
  identity, login, config and cache apart from an installed proj; `proj update` refuses to replace such a build.
* proj Cloud. `proj login` signs in with a device code and registers the machine; `proj cloud push NAME` uploads a tree
  and `proj join --cloud NAME` mounts it, with file contents fetched on first read. `proj cloud create NAME --relay`
  and `proj host --cloud NAME` host a project from your own machine through a relay that only passes Noise
  ciphertext, and the pair upgrades to a direct QUIC path pinned to a P-384 certificate when the network allows.
  `proj share`, `unshare`, `machines`, `projects`, `logout`, `whoami` and `cache token` manage access. Free LAN
  `host` and `join` never contact proj Cloud.
* Git claim and guard for cloud projects: one editor session at a time may write `.git`, and hooks, config keys off an
  allowlist and gitlinks that point outside a `.git` tree are refused. Without the claim `.git` stays read-only to
  guests.
* A full-screen console replaces the host and guest screens. `proj` opens it in a project or on Home, and `proj host`,
  `proj join` and `proj dash` open it too. It has Home or Overview, Sync (counters, peers with their path, a ledger and
  diffs), Git (a workbench with GitHub pull requests, issues, runs, releases and review threads), Builds, Account and
  a Help view with a keycap sheet per view. `--no-tui` and the line protocol are unchanged.
* `proj run`, `proj shell` and `proj env` wire the build cache into sccache, ccache, Go (`proj gocache`), Gradle, Maven,
  Bazel, Turborepo, Nx and plain make through environment variables, with per-project overrides in `.proj`. Session
  shells (`proj run -- zsh`) route cargo, go, npm and other build tools through it without touching rc files. When
  frust is installed, rust tools run through `fcargo` and its siblings.
* `proj join --ram[=SIZE]` adds a RAM tier in front of the disk blob cache.
* `proj config` edits the central file `~/.config/proj/config.toml`; `proj skills install` installs the proj skill for
  Claude Code and Codex; `proj link`, `proj unlink` and `proj links` manage directory links; `--json` is supported by
  `whoami`, `machines`, `projects`, `cache token`, `config list`, `links`, `doctor`, `status` and `bench`.
* The repository is now github.com/CoreTools-Org/proj, and `install.sh` downloads releases from there.
* csync is now proj (proj.sh). The binary and crate are `proj`, the environment variables start with `PROJ_`, the
  configuration, state and cache directories are named `proj`, the mDNS service is `_proj._tcp.local.`, the
  handshake and reserved temporary files (`.proj~...`) use the new name, and release archives are `proj-<target>.tar.gz`.
  There is no migration: install proj, pair again, and remove the old `csync` binary and its directories.
* Git on a guest no longer reports a corrupt index, commit-graph or missing objects while the host commits and repacks.
  A `.git` file the host replaces now appears as a new file to everything that opens it afterwards, so a process that
  still has the old version open keeps reading consistent bytes, a directory removed and made again no longer brings
  back its old entries, and `.git` directory listings and renames show up at once.
* A guest that creates a directory and then a file larger than 48 KiB inside it no longer sometimes fails `fsync` with
  ENOENT: the host opened the file's parent when the request arrived instead of when its turn came, so it could look
  for a directory an earlier request in the same ordered stream had not made yet.
* The terminal UI now shows what it had no data for: each guest's bytes in and out and its queued fetch requests on
  the host, how many files are still waiting for a hash, and why a guest's link dropped while it reconnects.
* The terminal UI shows an Activity list of the last 256 changes (added, modified, changed, removed, renamed, merged,
  notices) and who made them. Select a row with the arrow keys, `j` and `k` (`Tab` moves focus to the list on the
  host) or the mouse, then press `Enter` or click it again to open a diff. A guest diffs the blob cache against the
  new version, fetching it from the host when it is 1 MiB or less. The host has no history, so it shows the working
  tree against `git HEAD` and says so. A diff that cannot be made says why. Nothing is added to the protocol, and the
  line output is unchanged. Mouse capture is on only where the list can be clicked, and shift-drag still selects text.
* A cold open of a file up to 48 KiB now fetches its directory's small siblings in the same round trip (up to 1 MiB
  and 512 files, pending ones by version), and the prefetcher continues with the rest of the directory. Pushed hashes
  of files nobody has opened are left to the running walk or queued as background work once it is idle, and warming
  `.git` objects no longer uses the wide scan window. In same-session comparisons a cold `rg` over a 17,000-file tree was about 15 percent faster.
* Small requests (version resolution, hash lookups, batches of small files, small files and ranges) get their own two
  host threads, so a large transfer no longer makes a guest wait to open a file. Hashing a large pending file for a
  guest uses all cores.
* A host or guest that hears nothing from its peer for 90 s closes the link instead of trusting it for about 15
  minutes, and a guest whose sessions keep dying right after connecting backs off (up to 30 s) instead of redialling
  in a loop.
* The host saves its index without holding the tree lock, the guest no longer takes its tree write lock for every
  kernel forget (`rm -rf node_modules`), and cache eviction unlinks files outside the cache lock.
* The terminal UI keeps errors visible when the activity panel is full, ignores pasted text and key repeats on the
  accept, confirm, revoke and quit keys, keeps redrawing (and rings the bell for a pairing request) while the pane is
  unfocused, keeps the most important status rows on short terminals, shows the filename of long paths, and uses fixed
  accent colours on 16-colour terminals.
* `proj join` can run on macOS (experimental, not yet verified against a real macFUSE mount). It needs macFUSE 5.5
  or later and mounts with the FSKit backend first, falling back to the kernel extension. There is no kernel
  passthrough, writeback cache or `readdirplus` on macOS, and ignored paths live in a directory named
  `overlay.noindex` so that Spotlight skips it.
* On the macOS guest, host changes now reach the FSKit mount quickly: the injector waits for the volume to appear before
  it opens its root (it used to open the directory under the mount and replay nothing), recognises its own requests by
  an exact armed window since FSKit sends pid 0, and a rewound directory read lists again. The session line reports
  `backend=` and `inval=`.
* proj loads macFUSE's `libfuse3` at run time through its own binding, so the binary needs nothing installed to build
  or to run `proj host`.
* `proj join` on macOS removes a `.DS_Store` that is the only entry of the mount point instead of refusing it.
* `proj doctor` checks the macFUSE install and version, `libfuse3`, the FSKit extension, the kernel extension, the
  macOS version, stale mounts and clonefile support on a Mac.
* The host indexes a project without reading file contents. The scan is a parallel metadata walk that records stat
  keys only; a non-empty file is indexed as pending, and two low-priority host threads fill in the hashes in the
  background and push them to guests. On one 198,640-entry tree on an M4 Mac under heavy load a cold start to an
  indexed tree took about 0.6 to 1.5 s, against about 6 to 7 s when every file was hashed during the scan. A guest
  that opens a file whose hash is not known yet asks the host to resolve it, with the bytes inline up to 48 KiB, and
  writes to such a file are checked against the entry's version. The protocol version is now 2: a host and guest from
  0.1.0 cannot talk to this release (the handshake fails without naming the version), so run `proj update` on both
  machines.
* `proj update` installs the latest release over the running binary, with the install script's checks (HTTPS from
  the GitHub release, SHA-256 of the archive, exact archive contents). `--check` reports the latest version and exits
  with 10 when an update is available; `--version X` installs a specific release.
* A guest keeps nothing between sessions. When `proj join` ends it unmounts and then deletes everything it stored for
  that host: the blob cache, the ignored-path overlay (build outputs, `node_modules`, virtual environments) and the
  session marker. The tree is no longer saved as `tree.rkyv`. Every join starts from a fresh host snapshot, so a file the host
  deleted on purpose can no longer be restored or sent back. If the mount cannot be released nothing is deleted and
  the status line says so. A guest that was killed or lost power is cleaned up by the next join to that host before it
  loads anything, and refuses to start if it cannot. The identity, trust file and host key are kept, so no join pairs
  again. Dropping and restoring the link inside one session still resumes by sequence number.
* Closing a new file no longer waits for the host: the commit is queued in order and finished in the background. A
  refusal after the close shows as a notice and as an error at the next flush, fsync or write of a handle still open
  on the file. Edits to existing files still wait at close, and `fsync` always waits for the host.
* Creating a directory or a symlink, and the chmod and utimes that tar, `cp -p` and rsync make right after writing a
  file, no longer wait for the host when this guest made the entry and the host has not answered for it yet: the
  guest replies at once and the host applies everything in the order it was made. A new file's mode and mtime ride in
  its commit when it has not gone out (a commit waits up to 1 ms for that), and are queued behind it otherwise. If the
  host then refuses the entry, the guest removes it with everything below it and posts one `refused` notice, and the
  error shows at the next flush, fsync or write of a handle still open on it; a path the host ignores is moved to
  the guest-only overlay instead. Renames, unlinks and changes to entries the host already has still wait.

## 0.1.0

First release.

* `csync host` serves a project directory; `csync join` mounts it on a Linux guest over FUSE, with two-way sync,
  three-way merge of concurrent edits, and inotify events on the guest for host-side changes.
* Peers authenticate with Noise (`XX` to pair, `IK` afterwards). First pairing is confirmed by comparing an
  8-character code; `csync key show` and `csync trust add` pre-share keys for unattended setups, and `csync forget`
  revokes a peer.
* The guest is confined to the project root: ignored files are never served and `.git` is read-only.
* Hosts are found over Bonjour. The host and guest TUIs animate only while something changes; `--no-tui` prints one
  status line per event and reads commands from stdin.
* Gitignore is followed exactly, including nested ignore files, `.git/info/exclude`, global excludes and submodules.
  Ignored paths live in a plain directory on the guest and are never synced. `git status`, `log`, `diff` and `blame`
  work on the guest at close to native speed.
* `csync doctor` checks the FUSE, kernel and trust-file setup; `csync status` shows the running session.
* Static musl binaries for Linux (arm64, x86_64) and binaries for macOS (arm64, x86_64), installable with
  `install.sh`.
