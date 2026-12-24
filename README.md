<div align="center">

<img src="https://raw.githubusercontent.com/CoreTools-Org/proj/main/.github/assets/hero.webp" alt="The proj logo, and the headline: two machines, one working tree" width="880">

**One working tree on every machine.**

[![CI](https://img.shields.io/github/actions/workflow/status/CoreTools-Org/proj/ci.yml?branch=main&style=flat-square&labelColor=08090a&label=CI)](https://github.com/CoreTools-Org/proj/actions/workflows/ci.yml)
[![License: MIT](https://img.shields.io/badge/license-MIT-ff6b2c?style=flat-square&labelColor=08090a)](https://github.com/CoreTools-Org/proj/blob/main/LICENSE)
[![Rust 1.89+](https://img.shields.io/badge/rust-1.89%2B-ff6b2c?style=flat-square&labelColor=08090a)](https://www.rust-lang.org)
![Host](https://img.shields.io/badge/host-macOS%20%7C%20Linux%20%7C%20Windows-8a8a90?style=flat-square&labelColor=08090a)
![Guest](https://img.shields.io/badge/guest-Linux%20(FUSE)%20%7C%20macOS%20(experimental)%20%7C%20Windows%20(WinFsp)-8a8a90?style=flat-square&labelColor=08090a)

[Install](#install) · [Use](#use) · [Cloud](#proj-cloud) · [Sandboxes](#sandboxes) · [Console](#the-console) · [Builds](#builds) · [Conflicts](#conflicts) · [Speed](#speed) · [Limits](#limits) · [How it works](#how-it-works) · [Security](#security) · [Docs](#docs)

</div>

proj lets two coding agents, or you and an agent, work on one project at the same time from different machines. One
machine (the host) holds the real files and the others (guests) mount them as a normal directory, so there is no copy to
drift. Edits show up on the other side within milliseconds, including inotify events, so file watchers keep working.

## Install

```sh
curl -fsSL https://proj.sh | sh          # macOS and Linux
```

```powershell
irm https://proj.sh/install.ps1 | iex    # Windows 10 and 11
```

| Machine | To mount a project (`proj join`) you also need |
|---|---|
| Linux | `fuse3`, for example `sudo apt install fuse3` |
| Windows | [WinFsp](https://winfsp.dev): `winget install WinFsp.WinFsp` |
| macOS (experimental) | On macOS 27 or later, enable "proj" under File System Extensions (below) |

A machine that only runs `proj host` needs none of these. Run `proj doctor` on each machine; it prints a fix for
anything missing.

### Install details

- Binaries cover macOS (Apple silicon, Intel), Linux (x86_64, arm64, static) and Windows (x86_64, arm64). They install
  to `~/.local/bin`; `PROJ_INSTALL_DIR` changes that and `PROJ_VERSION` pins a release.
- The scripts check the release's `.sha256` file and, for the macOS app, its Developer ID signature. Only
  `proj update` verifies the [release signature](SECURITY.md#the-update-channel).
- From source (Rust 1.89 or newer): `cargo install --git https://github.com/CoreTools-Org/proj`.
- On macOS 27 or later the script installs `Proj.app` in `~/Applications` (`PROJ_NO_APP=1` installs only the binary).
  Enable "proj" once in System Settings > General > Login Items & Extensions > File System Extensions.
- Without the app a macOS guest can use [macFUSE](https://macfuse.github.io) 5.5 or later (macOS 15.4 or later), which
  has not been verified against a real mount. Only proj's own FSKit module has (macOS 27.2).

### Update

```sh
proj update            # install the latest release
proj update --check    # only report; exit code 10 means an update is available
```

Restart running `host` and `join` sessions afterwards. Machines on different protocol versions refuse each other, so
update every machine of a project.

## Use

On the machine that has the project:

```sh
proj host
```

On the machine that should mount it:

```sh
proj join
```

1. The guest lists the hosts it finds on the network (mDNS). Pick one and press Enter.
2. Both screens show the same short code. Check that they match.
3. Press `a` on the host and `y` on the guest.
4. The project is mounted at `./<project>`.

The code is asked for once. After that the two machines recognise each other by key and `proj join` mounts straight
away.

Anything gitignored stays on the machine that made it, so `target/` on a Linux guest is a Linux build. On a guest those
files are deleted when you quit, so copy out what you want to keep first.

On Windows, a plain `proj join` mounts a base at `.\<project>` and shows the project as the folder
`.\<project>\<project>` inside it; see [joining](docs/commands.md#joining).

### Other ways to connect

- Across a VPN, or with mDNS blocked: `proj host --no-mdns`, then `proj join --connect HOST:47474`.
- For CI, without a code: `proj key show --export` and `proj trust add`.
- One device can mount a project several times, the host included: give each `proj join` a folder outside the hosted one.
- `proj sync` returns once every edit made on a joined project has reached the host.

### Agents and scripts

Without a terminal, or with `--no-tui`, `host` and `join` print one record per line and take commands on stdin.
`--json` makes most commands print JSON. A host normally ends with the command that started it; detach it to keep it
running.

```sh
proj host --detach     # returns once the host is up
proj logs -f
proj pending           # requests waiting; answer with proj accept ID or proj reject ID
proj stop              # on a relay host this deletes the project and its shares (--keep holds on)
proj skills install    # teach Claude Code and Codex to drive proj
```

See the [line protocol](docs/configuration.md#line-protocol), [output and scripting](docs/commands.md#output-and-scripting)
and [exit codes](docs/configuration.md#exit-codes).

### Run commands and share files

While `proj host` or `proj join` runs, the project's machines can run commands for each other and share files.

```sh
proj machines live                              # machines online, with free CPU and memory
proj exec --on build-box -- cargo test          # the command follows `--`
proj exec --on auto --os linux -d -- make -j8   # proj picks the machine; -d prints the job
proj jobs logs -f build-box:1f3a
proj shared put ./report.pdf
proj shared get report.pdf --to ~/Downloads
```

Running commands is off by default, and the target machine decides through its own approval and
[exec policy](docs/commands.md#remote-commands). [Shared files](docs/commands.md#shared-files) are not part of the mount.

## proj Cloud

proj Cloud is for machines that are not on one network, or when no machine of yours should have to stay awake. It needs
a paid plan. LAN `proj host` and `proj join` are free, and what they sync never goes through proj Cloud.

```sh
proj login                              # prints a code and a link, registers this machine
proj cloud push orbit                   # create a cloud project and upload the tree, honouring .gitignore
proj join --cloud orbit ./orbit         # mount it from any machine
proj share orbit EMAIL --role editor    # or viewer, which is read-only
```

| Kind | Where the files live | Who can read them |
|---|---|---|
| Cloud project (`cloud push`) | On proj Cloud | proj Cloud and the members |
| Relay project (`host --cloud`) | On your machine | Only the host and approved guests; proj Cloud relays ciphertext |

- An invitation starts membership only when accepted, and expires after 7 days.
- A relay project lasts while it is hosted: quitting the host, or 24 hours away, deletes it and its shares.
- The host approves each new relay guest by comparing a code, as on a LAN.
- `proj host --upgrade` puts a running LAN host online; `proj host --offline` takes it back.

All commands: [cloud](docs/commands.md#cloud). The model: [how it works](docs/how-it-works.md#cloud).

## Sandboxes

`proj sandbox` creates an [instabox](https://instabox.sh) cloud VM and joins it to a cloud or relay project, so an agent
or a second shell can work on the project there. The instabox API key is yours: it is stored on this machine and never
sent to proj Cloud.

```sh
proj sandbox key set           # paste the instabox API key (ibk_...)
proj sandbox up orbit          # new box, proj installed, project mounted at ~/orbit
proj sandbox options           # sizes, templates and snapshots your instabox plan offers
proj sandbox ls                # boxes proj made
proj sandbox down box-name     # disconnect, then delete, pause or keep the box
```

- Join a relay project once from this machine first, so it has verified the host.
- The box is limited to that one project, at editor role or lower, and runs commands for approved editors without a
  prompt.
- It runs your server's install script, so create sandboxes only with a server you trust.

Options such as `--template`, `--snapshot` and `--mount` are in [sandboxes](docs/commands.md#sandboxes).

## The console

Run `proj` in a project, or anywhere for the home screen. `proj host` and `proj join` open the same console on the Sync
view. Keys `1` to `8` switch views, `?` shows the keys of the current view and `q` quits.

| View | What it does |
|---|---|
| Overview | Sync, git, builds and cloud state on one page |
| Sync | Peers, counters and a ledger of every change; Enter shows a diff |
| Git | Stage hunks or lines, commit, pull, push, branches, stash, log, GitHub pull requests and issues |
| Builds | Runs the project's Cargo, npm, make, Gradle, Go and Bazel tasks with history and a live log |
| Machines, Jobs | Machines online, exec policy and remote jobs |
| Account | Projects, machines, invites, cache tokens and plan |
| Help | Keys for every view and the config settings |

<p align="center"><img src="https://raw.githubusercontent.com/CoreTools-Org/proj/main/.github/assets/tui-sync.svg" alt="The Sync view of a host with one live guest, counters and a ledger that includes a merged and a refused edit" width="720"></p>

<p align="center"><img src="https://raw.githubusercontent.com/CoreTools-Org/proj/main/.github/assets/tui-git.svg" alt="The Git workbench with staged, unstaged and untracked files and the diff of the selected file" width="720"></p>

More in [terminal interface](docs/configuration.md#terminal-interface).

## Builds

The build cache of proj Cloud is off by default. Turn it on for every project, or set `enabled = true` under `[cache]`
in a project's [`.proj` file](docs/configuration.md#the-proj-file).

```sh
proj config set build_cache.enabled true
proj run cargo build     # one command with the cache wired in
proj shell               # a shell where the build tools use it
eval "$(proj env)"       # the same for direnv
```

Nothing tracked is edited. Only tools whose marker files are in the current directory are set up:

| Marker | Cache |
|---|---|
| `Cargo.toml` | sccache |
| `CMakeLists.txt`, `meson.build`, `configure.ac`, or a `Makefile` with C-family sources | sccache or ccache |
| `go.mod` | Go `GOCACHEPROG` through `proj gocache` |
| `build.gradle(.kts)`, `settings.gradle(.kts)` | Gradle HTTP build cache |
| `pom.xml` | Maven build cache (needs the Maven build-cache extension) |
| `WORKSPACE`, `MODULE.bazel`, `.bazelversion` | Bazel remote cache |
| `turbo.json`, `nx.json` | Turborepo, Nx |

It needs the `cache` plan; signed out or without it, the command runs plainly after one notice. If `fcargo` is on your
`PATH`, `proj run` and Builds use it and `fclippy` instead of cargo and clippy (`FRUST_BYPASS=1` or
`build.prefer_frust = false` turns that off). See [build cache](docs/commands.md#build-cache).

## Conflicts

<p align="center"><img src="https://raw.githubusercontent.com/CoreTools-Org/proj/main/.github/assets/merge.svg" alt="Edits to different lines are both kept; of two edits to the same line the first save is kept and the later one is refused" width="880"></p>

Every write is checked against the version the writer started from. If the file has changed since, proj runs a
three-way merge:

- Edits that do not overlap both land.
- Overlapping edits refuse the later one: the writing program gets `ECANCELED` and the guest shows the host's content.
- No `.orig`, `.bak` or conflict-marker files are written.

Saving through a temporary file and a rename is handled the same way. Merge limits are in
[limitations](docs/how-it-works.md#limitations).

## Speed

<p align="center"><img src="https://raw.githubusercontent.com/CoreTools-Org/proj/main/.github/assets/speed.svg" alt="git status, rg and find over 15,959 files: on the host 70, 116 and 55 ms, repeated through the mount 114, 225 and 754 ms, first run 196, 881 and 1,598 ms" width="880"></p>

| Through the mount | Median |
|---|---|
| Host edit to a guest's inotify event | 1.4 ms, 90% within 3.2 ms |
| Write and close a file on the guest | 1.2 ms |
| Save through a temporary file and a rename | 2.3 ms |
| `proj join` to a usable mount | 129 ms |
| 3,000 files changed on the host, all seen by the guest | 138 ms |
| 2,000 small files written on the guest, all on the host | 491 ms |
| First read of a 512 MiB file | 531 ms, 964 MiB/s |
| Write of a 512 MiB file to the host | 10 s, 51 MiB/s |
| Idle | 0 CPU, 0 wakeups a second |

The figures come from the `bench` workflow (`scripts/bench-e2e.sh`): a real host and a real FUSE guest in one container
on a GitHub-hosted runner, over loopback, on a checkout of 15,959 files (the source of proj's own dependencies). They
are medians of three runs.

- Every join starts with an empty cache, so "first run" is what a new session sees and "repeat" is a repeat in the same
  session.
- The runner is small and shared, so first runs vary: the first `find` took between 1,189 and 1,733 ms.

Real networks add their round-trip time to the first read of uncached files.

## Limits

- Writes need the host. If the link drops, cached files stay readable and new files wait for it, but a save over an
  existing file fails and its content is lost. See [failures](docs/how-it-works.md#failures).
- Nothing is kept between guest sessions: quitting deletes the cache and ignored files (build outputs, `node_modules`,
  virtual environments). A guest that was killed is cleaned up at its next join of that host.
- A guest cannot write `.git` on a LAN host. On cloud projects one editor session at a time can.
- In the synced tree a hard link becomes an independent copy, there are no extended attributes, `flock` and `fcntl`
  locks are not shared with the host, and FIFOs and sockets work only in ignored directories.
- Paths deeper than 128 directories, and symlinks pointing outside the project root, are refused.
- A Windows guest keeps but does not show permission bits other than owner write, and refuses `RENAME_EXCHANGE`.
  Symlinks need Developer Mode on a Windows host.
- One project per `proj host`. One device can have 16 sessions with one host, or 4 with one cloud project.
- Cloud and relay hosting need a paid plan. Build cache and cloud shared files need the `cache` plan.

The full list is in [limitations](docs/how-it-works.md#limitations).

## How it works

The host watches the project and sends guests an index of it, so listing and `git status` are answered from memory on
the guest. File contents are fetched on first read, checked against their hash and cached, and a change on the host
invalidates them. [How it works](docs/how-it-works.md#overview) has the detail.

## Security

Traffic runs over the Noise protocol with ML-KEM-768 mixed in, first contact is confirmed by comparing a code, and keys
are pinned after that. A guest can touch only the synced project, gitignored files are never served, and no machine runs
another's commands unless its own user allows it. The [threat model](SECURITY.md#threat-model) says what each party can
and cannot do; report problems privately as described in [SECURITY.md](SECURITY.md#reporting-a-vulnerability).

## Docs

| Document | What is in it |
|---|---|
| [Commands](docs/commands.md) | Every command by task, including shell completions |
| [Configuration](docs/configuration.md) | Config file, `.proj`, variables, exit codes, line protocol, network |
| [How it works](docs/how-it-works.md) | Reads, writes, ignore rules, pairing and limitations |
| [Security](SECURITY.md) | Reporting and threat model |
| [Contributing](CONTRIBUTING.md) | Build, test, release |
| [Changelog](CHANGELOG.md) | What changed |

<br>

<p align="center"><sub>MIT licensed &middot; &copy; 2026 Zak Noble-Clarke &middot; <a href="https://proj.sh">proj.sh</a> &middot; <a href="https://www.buymeacoffee.com/seggy116">Buy me a coffee</a></sub></p>
