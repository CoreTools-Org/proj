# Changelog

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
