# Contributing

Two rules come before everything else: a guest must never reach outside the project root, and the guest mount should feel
like a local disk.

## Build and test

```sh
git clone https://github.com/CoreTools-Org/proj
cd proj
cargo build
```

Rust 1.89 or newer is required (edition 2024). Before opening a pull request:

```sh
cargo fmt --all --check
RUSTFLAGS=-Dwarnings cargo clippy --all-targets
cargo test
```

If you change `tools/release-sign`, also run `cargo fmt --check` and `cargo test` with
`--manifest-path tools/release-sign/Cargo.toml`. CI runs on Linux x86_64 and arm64, macOS and Windows. It also checks
the `x86_64-apple-darwin` target and the install scripts, builds static musl binaries and runs the FUSE suites against
them as a normal user and as root.

## FUSE integration tests

`fuse_it`, `fuse_git` and `fuse_nested` drive a real host and guest against the binary named by `PROJ_BIN`. They need
Linux with `/dev/fuse` and `fusermount3`. On macOS, run one in Docker:

```sh
docker run --rm -it --device /dev/fuse --cap-add SYS_ADMIN \
  -v "$PWD":/src -w /src -e CARGO_TARGET_DIR=/target rust:1 sh -c '
    set -e
    apt-get update -qq && apt-get install -y --no-install-recommends fuse3 musl-tools inotify-tools
    t="$(uname -m)-unknown-linux-musl"
    rustup target add "$t"
    cargo build --locked --release --target "$t"
    PROJ_BIN="/target/$t/release/proj" cargo test --locked --test fuse_it -- --test-threads=1'
```

- `CARGO_TARGET_DIR` keeps the Linux build out of your local `target/`.
- The container runs as root, like the CI `root` leg.
- On hosts with AppArmor, add `--security-opt apparmor:unconfined` if the mount is denied.

## Fuzzing

The decoders and the path, delta and merge logic have targets in `fuzz/`. They need a nightly toolchain and
`cargo-fuzz`:

```sh
cargo +nightly fuzz list
cargo +nightly fuzz run frame_decode -- -max_total_time=60
```

A weekly workflow runs every target and `cargo audit`.

## Conventions

- Performance and security come first. A change on a hot path (scan, fetch, commit, inotify injection) says what it
  costs.
- Peer data is decoded with postcard. Bound every length before allocation, and never use `unwrap`, indexing or anything
  else that can panic on a peer-data path: release builds abort on panic.
- `unsafe` is denied crate-wide and allowed only in `src/sys/`.
- Comments are rare (about 1 to 5% of lines), single-line, lowercase, and explain why.
- Tests must be able to fail for a real bug. Every bug fix comes with a regression test.

## Graphics and screenshots

Pictures show the host in orange (`#ff6b2c`, text `#170702`) and the guest in black (`#08090a`, text `#f4f1ec`). Draw one
only where it explains more than a sentence or a table would. No boxes in boxes, numbered circles or coloured edges.

| Files | Source |
|---|---|
| `hero.webp` | The wordmark from the front page of proj.sh |
| `flow.svg`, `merge.svg` | Plain SVG, written by hand |
| `speed.svg` | `scripts/speed_svg.py OUT.svg`, with the benchmark medians in the script |
| `tui-*.svg` | `scripts/tui_capture.py` with `scripts/tui_capture.json`; its header lists what it needs |

Regenerate the screenshots after a console change that shows up in them. New benchmark figures come from the step summary
of the `bench` workflow; update the README with them.

## Releases

1. Bump the version in `Cargo.toml` and `Cargo.lock`, and add the changes to `CHANGELOG.md`.
2. Push to `main` and wait for CI on that exact commit to pass.
3. Tag that commit `vX.Y.Z`, matching the package version, and push the tag.

The release workflow then:

1. Refuses a tag that does not match the package version, or whose commit has no successful CI run on `main`.
2. Builds macOS, Linux (static) and Windows binaries for x86_64 and arm64, each with a `.sha256` file, and the signed and
   notarised `Proj.app` (`Proj-macos.zip`).
3. Writes `SHA256SUMS` for every archive, signs it into `SHA256SUMS.sig` with `tools/release-sign`, and checks the
   signature against the signer's built-in `release-keys.txt`.
4. Publishes the GitHub release.

The app and signing jobs run in the `macos-signing` environment, which may require a reviewer's approval. The signing
secret is its `PROJ_RELEASE_SIGNING_KEY`.

### Rotating the signing key

`release-keys.txt` lists trusted signers, one `ed25519:<base64> mldsa65:<base64>` line each, newest first. It is compiled
into the binary, which accepts only those keys, so a rotation takes two releases.

1. Run `release-sign keygen`. It prints the secret on stdout and the public line on stderr.
2. Add the public line to `release-keys.txt` and release, still signed with the old secret.
3. Store the new secret as `PROJ_RELEASE_SIGNING_KEY` for later releases.
4. Drop the old line once no binary that needs it is in use.
