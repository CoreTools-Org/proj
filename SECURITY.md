# Security policy

## Reporting a vulnerability

Report vulnerabilities privately through GitHub's
[private vulnerability reporting](https://github.com/CoreTools-Org/proj/security/advisories/new),
not in a public issue. Include the version, both platforms (host and guest), and a reproduction if you have one.

You can expect an acknowledgement within a few days. Fixes ship in a new release, and the advisory credits the
reporter unless they prefer otherwise.

## Supported versions

Only the latest release receives fixes.

## Threat model in brief

proj assumes an attacker on the LAN or VPN can read, inject and replay traffic and spoof mDNS.

* **Authenticated peers.** Every connection is a Noise handshake over X25519, ChaCha20-Poly1305 and BLAKE2s with
  ML-KEM-768 mixed in through the Noise pre-shared key slot: `XXpsk3` for first pairing, `IKpsk2` plus a confirm
  message for every later connection. Session keys stay secret if either X25519 or ML-KEM-768 holds, so recorded
  traffic cannot be decrypted later by a quantum computer. Protocol version 3 has no classical fallback, and older
  versions are refused. A machine identity is an X25519 key and an ML-KEM-768 key. proj refuses to load identity and
  peer files that other users can access. A host whose key changes is rejected; there is no silent re-pairing.
* **Pairing code.** First pairing needs the host to accept and the guest to confirm, after both users compare an
  8-character code derived from the handshake. The guest commits to its keys, hello and a random nonce in its first
  message, before the code can be known, so a man in the middle gets one guess per attempt and cannot search offline
  for a matching code. Only one pairing is pending at a time, and it expires after 120 s. `proj host --no-pair`
  refuses new pairings.
* **Replay.** A resume handshake ends with a confirm message under the session keys. The host creates no session, and
  takes no guest slot, until that message verifies, so a replayed first message does nothing.
* **Project-root confinement.** A paired guest can read and write the synced project and nothing else. Every path
  is validated and opened beneath the project root without following symlinks; `..` is rejected. Ignored files
  such as `.env` are never served, and `.git` is read-only to the guest.
* **Hostile input.** All peer data is length-bounded before decoding, and the decoders are fuzzed.
* **proj Cloud.** Cloud projects pin a per-project server key on first connect. For relay projects the Noise session
  runs end to end between the host and each guest and the relay carries ciphertext; for cloud projects the server runs
  the host engine, so it can read that project's files by design. A direct QUIC path uses a fresh P-384 certificate
  whose SHA-256 the peer pinned over the signalling channel, and a first message authenticated with a secret of the
  session.
* **Relay trust root.** The relay host is the trust root for its guests, not the server. A guest attaches only when its
  key is not denied, is approved on the host machine itself, and is on the roster the server sends; its role is the
  lower of the roster role and the ceiling the host set (viewer or editor). The server can remove or downgrade a key
  but never add one or raise a role. First contact in either direction is the pairing-code flow: the host's user
  approves the machine by its code (as shown, or as a viewer), the guest's user confirms the same code, and only then
  is the approval stored on the host and the host machine pinned on the guest. Guests pin a relay host per account and
  host machine, so a new relay session id does not reset the pin, and a changed host key is refused and never
  overwritten. A guest also binds each relay project to the host machine it verified it with and refuses a server
  answer that calls that project cloud-hosted or names another machine; a session is used only when its handshake
  proved the host keys the user verified, on the first join and on every reconnect, and a reconnect that would need the
  code compared again ends the guest. Revoking a relay guest removes its approval and denies its key, together with
  every machine approved through its vouches, directly or transitively; `proj trust allow` lifts one deny at a time,
  after which a fresh approval is needed. A rejected machine is not prompted for again for 10 minutes, doubling per
  reject up to 24 hours, and is denied on the third reject. When the host loses its control channel to the server for
  60 s, every guest session is cut, and nothing attaches until a fresh roster arrives. A sandbox the host machine
  creates is approved locally over its control socket and never asks. One an editor guest creates is vouched for by
  that guest over its own end-to-end session, capped at the guest's own rights; with `relay.vouch = ask` (the default)
  the host shows it as a prompt for a sandbox that guest is creating, and only `relay.vouch = auto` approves it without
  a prompt. Accepting the prompt checks the voucher again, denying the voucher ends its open prompt, and the store
  refuses a vouch whose voucher is denied. A sandbox's approval lapses 24 hours after it was made unless its session is attached, which renews it. A
  host keeps at most 256 approvals, 32 per voucher, and takes 4 vouches a minute per guest.
* **Approval scope.** Every approval holds in one place: a relay project (by its server, its owner's account on the
  host or the verified host machine on a guest, and the name the host chose, which a new relay session keeps), a
  cloud project (by its server and id), or the LAN. A relay host refuses a server that answers a new project under
  another name than the one asked for. Relay admission, peer callers and the shared storage key
  each read approvals for their own project only, so a server that lists a machine approved for project B on project
  A's roster gets it a code compare in A, not access. A deny holds everywhere. Approvals stored by earlier builds of
  this release carry no scope and count only for LAN peer sessions; they authorise nothing on a relay or cloud project
  until the machine is approved there again. Writers of the approvals and denies take a file lock, so concurrent proj
  processes do not drop each other's change.
* **Membership and sandboxes.** Sharing a cloud project is an invitation: membership starts when the invitee accepts it
  with a verified account, and the answer to an invitation is the same for every address, so it does not reveal which
  addresses have accounts. A sandbox machine enrolled with a single-use key (valid 30 minutes, at most 10 unused per
  account) is limited to one project and holds at most the editor role there, never more than the machine that
  enrolled it; every other project looks missing to it, and an ephemeral machine cannot enroll others.
* **Git claim.** On cloud projects one editor session at a time may write `.git`. Even the holder cannot write anything
  under a `hooks` directory, config keys outside an allowlist, or a gitlink or `commondir` file that points outside a
  `.git` tree, because git would run them on every member's machine.
* **Peer sessions.** Machines of one project talk to each other over their own Noise session, end to end, with the same
  hybrid handshake and pinned keys as the sync. On a LAN project the host only signals and forwards ciphertext between
  two guests; on relay and cloud projects the proj server does. A forwarder can drop or delay a session and sees who
  talks to whom, when and how much, but cannot read or start anything: it holds no machine's secret keys. A caller
  counts only if its key is in the approvals of the target machine itself, so a key the server adds to an account or a
  roster is unknown to every target, and an approval for another project does not count. A first contact between two
  machines is a code compare shown to the target's user, and so is every session that did not resume against a pinned
  key, approved machine or not; the server's name for the machine is marked unverified until this machine has stored
  one. A machine
  takes part in at most 8 such sessions in both directions together and 2 with any one other machine, and a LAN guest
  may ask its host to open at most 20 a minute. Peer sessions have a version of their own, currently 2, which is
  checked in the first message after the handshake; two machines on different peer versions refuse each other and
  both need `proj update`.
* **Remote exec.** A machine runs another's command only under its own `exec-policy.toml` (off by default), for a key
  it approved itself as an editor; a viewer never executes. The server cannot start a job. argv[0] is resolved with the
  node's own `PATH` (absolute entries only), a program path with a `..` component is refused, and what runs is the
  canonical file the policy matched. A bare pattern such as `git` matches only a bare argv[0]; a program named by a path
  is matched only by a pattern that spells that path out, and a program inside the project (compared by file identity,
  so a firmlink or bind mount of the tree is still inside) only by a path from the project root such as
  `./scripts/x`. Remembering a prompt answer records that same path. Deny rules apply in every mode, to argv commands,
  to the commands found inside wrappers proj recognises (`env`, `env -S`, `nice`, `timeout`, `sudo`, `sh -c` and
  others), and to the simple commands a conservative lexer finds in a shell string; variables, `eval`, aliases,
  functions, scripts and wrappers it does not know get past them, so in `allow-all` the deny rules are a speed bump,
  not a boundary. Substitutions nested more than 8 deep and wrappers nested past 256 commands cannot be checked and are
  refused. `git config --edit` is refused; outside the repository (`--global`, `--system`, `--file`) `git config` may write
  only `user.name`, `user.email`, `init.defaultBranch` and `color.ui`, and inside it no key that runs a program or
  loads more config (`core.fsmonitor`, `core.pager`, `core.sshCommand`, `alias.*`, `filter.*`, `url.*`, `protocol.*`,
  `credential.helper`, `include.path`, `submodule.*.update` and the like). A
  job that runs git gets proj's own hardened git config from the node (no hooks, no fsmonitor, no implicit bare
  repositories, no `file` or `ext` transport), plus `core.sshCommand=ssh`, no credential helper and `core.pager=cat`,
  and `GIT_CEILING_DIRECTORIES` just above the project; every job gets `LESSSECURE=1`. A caller may never set
  variables that carry secrets, locate proj, or make a program load code or config the node did not choose (`PATH`,
  `HOME`, `LD_*`, `GIT_*`, `MAKEFLAGS`, `NPM_CONFIG_*`, `RUSTFLAGS`, `CARGO_TARGET_*_RUNNER`, `PYTHONPATH`, `PERL5OPT`,
  `JAVA_TOOL_OPTIONS`, `BASH_FUNC_*`, the proxy and certificate variables and more), compared without case, and an
  `[env] caller` glob that could reach one, such as `*`, makes the policy file an error. A prompt that goes unanswered
  holds its caller off for a minute, and three rejected or unanswered prompts in ten minutes for an hour. Refusals are logged at most 20 a minute per key and their command text is capped, with a
  BLAKE3 digest of the whole; the log keeps ten files of 8 MiB, and nodes sharing a state directory rotate it under a
  lock. Revoking a key refuses its spawns under the job table's lock and ends its running jobs.
* **What a job may leave behind.** A job is its process group. Processes it started are also looked for every second
  while their parent chain leads back to the job, and are killed when the job ends, is killed, is revoked or the node
  quits, even after `setsid` or a daemon's fork. A kill, a wall limit and a revocation look again at once, before the
  first signal, and once more shortly after; the final kill stops every process it finds, looks below them again
  until nothing new turns up, and only then sends `SIGKILL`, so a stopped process cannot fork past it. A process
  whose parent exited before any look saw it is reparented to init and is not found: one that leaves the process group
  and is started and detached between two looks outlives the job, as under any supervisor without cgroups or a job
  object. On Linux every job also gets `SIGKILL` when the node dies uncleanly (`PR_SET_PDEATHSIG`,
  from one long-lived spawning thread); its own children do not inherit that. On macOS a node that dies uncleanly
  leaves its jobs running with no wall-clock limit. On Windows a job object holds the whole tree and dies with the node.
  Every running job is recorded in the private state directory, and the next node to start ends what is left of a job
  whose node died, only where the pid and start time still match, and logs it as `node-crash`; until then the job
  (on macOS) or its descendants (on Linux) run on unlimited.
  CPU and memory limits are per process, not per job, and there is no process-count limit.
* **Shared storage.** A file of a cloud project is sealed on the sending machine before it leaves: its content is
  encrypted in 1 MiB chunks with XChaCha20-Poly1305 under a random per-file key, each chunk bound to the object, its
  position and a last-chunk flag, and the name, size and hash are sealed in a record under a key derived from the file
  key. The file key is wrapped under a project key, and the project key is wrapped for each machine with a hybrid
  wrap (ephemeral and static X25519 plus ML-KEM-768 to the recipient). A machine opens a wrap only from itself or from
  a key it approved for that same project, and wraps the key only for such keys, asking through the code compare the
  first time; the server cannot plant a project key of its own, though a machine approved for the project can (which
  it could also do as an editor making a new epoch). Each machine records the highest epoch it held per project and
  refuses to seal or to start an epoch when the server names an older one, so the server cannot roll a project back
  to a key a removed machine kept. After a restore that lost the newest epochs the owner runs
  `proj shared reset-epoch PROJECT` on each machine, which confirms with a person, only lowers that project's mark to
  the server's epoch and logs a line in `audit/shared.jsonl`; nothing runs it automatically and agents must never run
  it. A machine handed the key stores its own wrap of it, so the key survives the
  machine that handed it over. When a member or machine loses access the server drops that key's wraps and a machine
  that holds the key makes a new epoch for the machines it approved; a machine denied locally starts one too where
  the server allows it. File contents are not encrypted again, so a removed machine that already holds the old key or
  the plaintext keeps what it had. The server sees ciphertext, sizes, timestamps, scope and which machine shared a
  file, and can delete, hide or delay files. Files of relay and LAN projects never reach the server: they stay on the
  machine that shared them and are served over a peer session. A pull goes to a temporary file beside its destination,
  is checked against the file's BLAKE3 hash and is renamed into place without writing through a link. Shared storage
  needs the owner's `cache` plan as an entitlement only; it never uses the build cache.
* **Release signing.** Each release publishes `SHA256SUMS`, which lists the SHA-256 of every release archive
  (`proj-<target>.tar.gz` or `.zip`, and `Proj-macos.zip`), and `SHA256SUMS.sig`. The signature file holds an Ed25519
  signature and an ML-DSA-65 signature, both over the release tag, a newline and the manifest, so a manifest signed
  for one release does not verify for another. `proj update` installs a release only when both signatures verify
  against a key in `release-keys.txt`, which is compiled into the binary, and only then compares the archive with its
  one line in the manifest. A forged release therefore needs both keys. `release-keys.txt` holds one signer per line,
  newest first, and any listed signer is accepted, so a key can be rotated; a binary knows only the keys it was built
  with. The private keys are the `PROJ_RELEASE_SIGNING_KEY` secret of the `macos-signing` environment. The `sign` job
  of `release.yml` builds `tools/release-sign` before the secret is passed to the job, signs the manifest in one step,
  and checks the result against the keys in the repository before the release is published. Updating `Proj.app` also
  verifies its Developer ID signature, team and bundle identifier.

Known limits of release verification:

* `install.sh` and `install.ps1` check only the `.sha256` file published beside each archive, and on macOS the Developer
  ID signature of `Proj.app`. They cannot verify ML-DSA-65, so that check shows the download is intact, not who
  published it: whoever can replace a release's assets can replace an archive and its `.sha256` together.
  `proj update` has no such gap. To check a release by hand, build `tools/release-sign` from a checkout you trust, run
  `release-sign verify TAG SHA256SUMS SHA256SUMS.sig`, then `sha256sum -c SHA256SUMS`.
* A release published before signing started has no `SHA256SUMS.sig`, and `proj update --version` refuses it. Use the
  install script for it.

Known limits of remote exec:

* A command that exec policy lets another machine run has the rights of the user that runs the node. It can read
  anything that user can, `cloud.json` and the identity file included. That is why exec is off by default, needs an
  approval of the caller's key on the target itself and is never available to viewers.
* Allowing a tool that reads project files or project config equals allow-all for anyone who can edit the project:
  `cargo` (`.cargo/config.toml`, build scripts, `rustc-wrapper`, runners, even for `cargo metadata`), `npm`, `pip`,
  `make`, `python`, `node`, and `git` with a repository config the project carries (a pager, diff driver, filter or
  alias). On cloud projects the server is the sync host and can change file content, so an allowed build or git
  command on any machine runs server-chosen content; the server still cannot start a job.
* A malicious server can list made-up keys named like your machines and ask for a code compare. A first contact from
  another machine is offered as viewer (`a`); editor needs its own key (`e`). A card shows the name this machine stored
  for the key, or marks the server's as unverified; at most 4 such cards are open and 6 are shown an hour, past which
  they are refused with a hint.

Known limits of the post-quantum change:

* Authentication of a pinned peer is hybrid: a resume handshake needs both the X25519 static key and the ML-KEM-768
  static key, through encapsulation to the pinned key. A pairing handshake proves only the caller's X25519 key, so a
  target never skips the code compare on one, even for a key it approved. In pairing, authentication is the short
  code you compare.
* Identity hiding and the confidentiality of the first two handshake messages stay classical. They carry only public
  keys and machine names.
* The wrap that hands a cloud project's shared-storage key to a machine is authenticated by the wrapper's static X25519
  key only, so that authentication is classical; its confidentiality is hybrid. A server cannot forge a wrap, but a
  quantum computer could forge one in the name of an approved machine whose X25519 key it has broken.
* A vouch is trusted as far as the editor guest that sent it: with `relay.vouch = auto` the host approves a machine an
  editor or owner guest vouches for without a prompt, so a compromised editor machine can add machines up to its own
  ceiling until it is revoked; revoking it revokes those machines too.
* The sandbox bootstrap runs the server's install script in the box, and the creating machine pre-approves the key the
  box prints, so a malicious server can obtain editor access to that one project through a sandbox you create, until
  the box's approval lapses: create sandboxes only with servers you trust.
* The ML-KEM-768 known-answer test is pinned to the output of the `ml-kem` crate in use and has not yet been checked
  against a FIPS 203 test vector.

Of particular interest: anything that lets a guest escape the project root, read ignored files, or write `.git` without the claim or past its guard;
anything that lets an unpaired peer get past the handshake, or a relay guest attach without the host's approval; and the
install script.

Out of scope: other local users beyond file permissions, and a malicious host attacking its guest beyond the
FUSE mount's own confinement.
