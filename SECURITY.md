# Security policy

## Reporting a vulnerability

Report vulnerabilities privately through GitHub's
[private vulnerability reporting](https://github.com/CoreTools-Org/proj/security/advisories/new), not in a public issue.
Include the version, both platforms (host and guest) and a reproduction if you have one. Expect an acknowledgement
within a few days. Fixes ship in a new release, and the advisory credits you unless you prefer otherwise.

Of particular interest:

- a guest that escapes the project root, reads ignored files, or writes `.git` without the claim or past its guard;
- an unpaired peer that gets past the handshake, or a relay guest that attaches without the host's approval;
- the install scripts.

Out of scope: other local users beyond file permissions, and a malicious host attacking its guest beyond the mount's own
confinement.

## Supported versions

Only the latest release receives fixes.

## Threat model

Each part covers one party you trust: what it can and cannot do, and what risk is left.

### The network

An attacker on the LAN or VPN can read, inject and replay traffic and spoof mDNS.

Protections:

- Every connection is a Noise handshake (X25519, ChaCha20-Poly1305, BLAKE2s) with ML-KEM-768 mixed in: `XXpsk3` for
  first pairing, `IKpsk2` plus a confirm message afterwards. Recorded traffic stays secret while either X25519 or
  ML-KEM-768 holds, also against a later quantum computer. There is no classical fallback and older protocol versions
  are refused.
- Pairing needs the host to accept and the guest to confirm after both users compare an 8-character code. The guest
  commits to its keys, hello and a random nonce in its first message, so a man in the middle gets one guess per attempt
  and cannot search offline for a matching code. One pairing is pending at a time and it expires after 120 s.
  `proj host --no-pair` refuses new pairings.
- A replayed resume creates no session, because the confirm message never verifies.
- An identity is an X25519 and an ML-KEM-768 key. A changed host key is rejected, never silently re-paired.
- Peer data is length-bounded before decoding, decoders are fuzzed, and handshakes and pairings are rate limited.

Residual risk:

- mDNS announces the project name, machine name and host key fingerprint in clear. Use `--no-mdns`.
- Rate limits slow an attacker down, but one with several addresses can still occupy handshake slots up to the limits.
- A pinned peer is authenticated by both key types. A pairing handshake proves only the caller's X25519 key, so the
  code you compare is the authentication and a target never skips it on one, even for a key it approved.
- Identity hiding and the confidentiality of the first two handshake messages are classical only. They carry public keys
  and machine names.
- The ML-KEM-768 known-answer test is pinned to the output of the `ml-kem` crate in use and has not been checked against
  a FIPS 203 test vector.

### A guest you paired

Can:

- read, modify and delete any synced file. Pair only machines you control.

Cannot:

- leave the project root: paths are validated and opened beneath it without following symlinks, `..` is rejected, and a
  symlink it creates must resolve inside the root;
- read ignored files such as `.env`, or widen what is synced by editing an ignore file;
- write `.git` on a LAN host, or create the reserved names starting `.proj~`;
- use another spelling, such as `.GIT/...`, to reach ignored files on a case-insensitive volume;
- move a directory that would carry ignored entries, or symlinks that would then leave the root.

Residual risk:

- A host process that keeps a file open and writes to it after a guest's commit replaced it writes into the old,
  unlinked file. Those writes are lost.

### The host

A guest trusts the content its host sends. The host is also the trust root for relay projects, described below.

### This machine

- Identity and peer files must belong to you and not be accessible to other users, or proj refuses to load them.
- The local control socket accepts only connections from the same user.
- Peer-supplied names are stripped of control characters before they reach the terminal or status output.

Other local users are kept out only by file permissions.

### proj Cloud

What it can read depends on the project:

| Project | What the server sees |
|---|---|
| Cloud project | It runs the host engine, so it can read the project's files |
| Relay project | File data only as ciphertext: the Noise session runs end to end between host and guests |
| Shared files of a cloud project | Ciphertext, sizes, timestamps, scope and which machine shared each file |

Protections:

- Cloud projects pin a per-project server key on first connect.
- A direct QUIC path uses a fresh P-384 certificate whose SHA-256 the peer pinned over the signalling channel, and a
  first message authenticated with a session secret.
- The server cannot start a job on your machines, and a key it adds to an account or roster is unknown to every target.
- A guest binds each relay project to the host machine it verified and refuses an answer calling it cloud-hosted or
  naming another machine. Every join and reconnect must prove the verified host keys, or the guest ends.
- The pin is per account and host machine, so a new session id does not reset it and a changed key is refused. A relay
  host refuses a server that answers a new project under another name.
- Sharing is an invitation: membership starts when a verified account accepts it, and the answer is the same for every
  address, so it does not reveal which addresses have accounts.

Residual risk:

- On cloud projects the server can change file content, so an allowed build or git command on any machine runs
  server-chosen content.
- It can delete, hide or delay shared files.
- A malicious server can list fake keys named like your machines and ask you to compare a code. First contact is offered
  as viewer (`a`); editor needs `e`. Server-supplied names are marked unverified; at most 4 such prompts are open and 6
  shown an hour.

### A relay guest

The host machine, not the server, decides who attaches.

- A guest attaches only when its key is not denied, was approved on the host itself and is on the server's roster. Its
  role is the lower of the roster role and the ceiling the host set (viewer or editor). The server can remove or
  downgrade a key but never add one or raise a role.
- First contact is the code comparison: the host's user approves (optionally as viewer), the guest's user confirms the
  same code, and only then is the approval stored and the host pinned.
- Revoking a guest denies its key and removes every machine approved through its vouches, directly or transitively.
  `proj trust allow` lifts one deny at a time, after which a fresh approval is needed.
- A rejected machine is not prompted for again for 10 minutes, doubling per reject up to 24 hours; the third reject
  denies it. These counts are forgotten when the host stops, or a day after a cooldown ends.
- If the host loses its control channel for 60 s, every guest session is cut until a fresh roster arrives.

### Approvals

- Each approval holds in one place: one relay project, one cloud project, or the LAN. A project B approval seen on
  project A's roster leads to a new code comparison, not access. A deny holds everywhere.
- Approvals stored by earlier builds carry no scope, count only for LAN peer sessions and must be given again for relay
  or cloud.
- A host keeps at most 256 approvals, 32 per voucher, and takes 4 vouches a minute per guest.
- Approvals and denies are written under a file lock.

On a cloud project, one editor session at a time holds the git claim and may write `.git`. Even it cannot write under a
`hooks` directory, set config keys outside an allowlist, or create a gitlink or `commondir` file pointing outside a
`.git` tree, because git would run these on every member's machine.

### A sandbox

- It enrolls with a single-use key (valid 30 minutes, at most 10 unused per account), is limited to one project, holds at
  most the editor role there and never more than the machine that enrolled it, and cannot enroll others.
- A sandbox the host machine creates is approved locally without a prompt. One an editor guest creates is vouched for by
  that guest, capped at the guest's rights. With `relay.vouch = ask` (default) the host is prompted; accepting checks the
  voucher again, and denying the voucher ends its open prompt.
- Its approval lapses 24 hours after it was made unless the box is attached, which renews it. A box that stays
  disconnected for 24 hours is deleted from the account.

Residual risk:

- With `relay.vouch = auto`, a compromised editor machine can add machines up to its own ceiling until revoked.
- The box runs your server's install script and the creating machine pre-approves the key the box prints. A malicious
  server can get editor access to that one project this way until the approval lapses. Create sandboxes only with servers
  you trust.

### Machines of the project

Machines talk over their own end-to-end Noise session with the same hybrid handshake and pinned keys as sync.

- The forwarder (the LAN host, or proj Cloud) can drop or delay sessions and sees who talks to whom, when and how much.
  It cannot read them or start anything.
- A first contact, and every session that did not resume against a pinned key, needs a code comparison shown to the
  target's user.
- A machine takes part in at most 8 such sessions, 2 with any one machine, and a LAN guest may ask its host to open at
  most 20 a minute. Peers on different peer protocol versions (currently 2) refuse each other.

### Remote commands

A machine runs another's command only for a key it approved itself as an editor, under its own `exec-policy.toml`, which
is off by default and never changed over the network. A viewer never runs anything.

Protections:

- Programs resolve on the node's own absolute `PATH` entries, `..` in a program path is refused, and the canonical file
  the policy matched is what runs. An allow pattern that is a bare name such as `git` matches only a bare name; a path
  needs a pattern that spells it, from the project root for programs inside the project.
- Deny rules apply in every mode, including inside wrappers proj recognises (`env`, `nice`, `timeout`, `sudo`, `sh -c`
  and others) and simple commands found in a shell string. Nesting too deep to check is refused.
- `git config --edit` is refused. Outside the repository `git config` may write only `user.name`, `user.email`,
  `init.defaultBranch` and `color.ui`; inside it, none of the keys proj lists as running a program or loading more
  config. A command proj sees running git gets a hardened config (no hooks, fsmonitor or `file`/`ext` transports, no
  credential helper).
- Callers cannot set variables that carry secrets, locate proj or make programs load code or config (`PATH`, `HOME`,
  `LD_*`, `GIT_*`, `RUSTFLAGS`, `PYTHONPATH` and more). An `[env] caller` glob that could match a listed name is an
  error, and a name that looks like a secret is dropped when a caller sends it.
- An unanswered prompt holds its caller off for a minute, and three rejected or unanswered prompts in ten minutes for an
  hour.
- Refusals are logged, at most 20 a minute per key, in ten files of 8 MiB. Revoking a key ends its jobs.

Residual risk:

- An allowed command has your user's rights and can read anything you can, including proj's identity and `cloud.json`.
- Allowing a tool that reads project files or config (`cargo`, `npm`, `pip`, `make`, `python`, `node`, `git` with the
  project's repository config) equals `allow-all` for anyone who can edit the project.
- In `allow-all`, deny rules are a speed bump, not a boundary: variables, `eval`, aliases, functions, scripts and unknown
  wrappers get past them.

What a job may leave behind:

- A job is its process group plus descendants proj finds by looking every second; they are killed when the job ends, is
  revoked or the node quits, even after `setsid`. On macOS and Linux a process that detaches and loses its parent between
  two looks outlives the job.
- If the node dies uncleanly, Linux kills the job's first process but not its children, macOS leaves jobs running with no
  wall-clock limit, and Windows ends the whole tree. The next node to start ends what it still finds in the job's session
  and logs it. It misses processes that left the session, and signals nothing after a reboot or when the job's process id
  now names another process.
- CPU and memory limits are per process on Linux and per job on Windows. macOS limits CPU per process and has no memory
  limit. There is no process-count limit.

### Shared files

Relay and LAN project files stay on the sharing machine and are served over a peer session. Cloud project files are
encrypted before upload, names included:

- Content is encrypted in 1 MiB chunks with XChaCha20-Poly1305 under a random per-file key, each chunk bound to its
  object, position and last-chunk flag. The name, size and hash are sealed under a key derived from the file key.
- The file key is wrapped under a project key, which is wrapped to each machine with X25519 and ML-KEM-768. A machine
  accepts a wrap only from itself or a key it approved for that project, and hands the key only to such keys. The server
  cannot plant a project key of its own.
- Each machine records the highest key epoch it held and refuses to seal or start an epoch below it, so the server cannot
  roll a project back to a removed machine's key.
- A pulled file is checked against its BLAKE3 hash and renamed into place without writing through a link.

Residual risk:

- Every approved machine of a project can read its shared files, and an approved machine can start a new project key.
- Removing access makes a new key for later files. Older files are not re-encrypted, so a removed machine keeps what it
  already had.
- Wrap authentication rests on the sender's static X25519 key alone. A quantum computer could forge a wrap in the name of
  an approved machine whose X25519 key it broke.
- After a server restore that lost epochs, the owner runs `proj shared reset-epoch PROJECT` on each machine. It asks for
  confirmation (`--yes` skips it), only lowers that project's mark and logs it. Nothing runs it automatically and agents
  must never run it.

### The update channel

- Each release has `SHA256SUMS` and `SHA256SUMS.sig`, an Ed25519 and an ML-DSA-65 signature over the release tag and the
  manifest. `proj update` installs only when both verify against the keys compiled into the binary (`release-keys.txt`)
  and the archive matches its line. A forged release needs both private keys.
- Updating `Proj.app` also checks its Developer ID signature, team and bundle identifier.

Residual risk:

- `install.sh` and `install.ps1` check only the `.sha256` file beside each archive (and on macOS the app's Developer ID
  signature). Whoever can replace a release's assets can replace both.
- Releases published before signing have no `SHA256SUMS.sig`, and `proj update --version` refuses them; use the install
  script.

To verify a release by hand, build `tools/release-sign` from a checkout you trust, then run:

```sh
release-sign verify TAG SHA256SUMS SHA256SUMS.sig
sha256sum -c SHA256SUMS
```
