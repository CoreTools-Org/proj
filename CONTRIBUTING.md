# Contributing

proj serves a project from a macOS, Linux or Windows host to a Linux or Windows guest (and experimentally a macOS
guest) over FUSE or WinFsp. Two rules come before everything else:
a guest must never reach outside the project root, and the guest mount should feel like a local disk.

## Build and test

```sh
git clone https://github.com/CoreTools-Org/proj
cd proj
cargo build
cargo test
```

Rust 1.89 or newer is required (edition 2024).

Before opening a pull request:

```sh
cargo fmt --check
RUSTFLAGS=-Dwarnings cargo clippy --all-targets
cargo test
```

CI runs these on Linux x86_64, Linux arm64, macOS and Windows, checks the `x86_64-apple-darwin` target, builds the static
musl release binaries, and runs the FUSE integration tests against them as both a normal user and root.

## FUSE integration tests

`tests/fuse_it.rs` drives a real host and guest against the binary named by `PROJ_BIN`. It needs Linux with
`/dev/fuse` and `fusermount3`. On macOS, run it in Docker:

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

`CARGO_TARGET_DIR` keeps the Linux build out of your local `target/`. The container runs as root, which matches the
CI `root` leg. On hosts with AppArmor, add `--security-opt apparmor:unconfined` if the mount is denied.

## Graphics and screenshots

The SVGs in `.github/assets/` use the proj palette: accent `#ff6b2c`, live green `#3ddc84`, error `#ff5c5c`, warning
`#f5b14c`, text `#f1f0ed`, secondary text `#b4b4b8`, muted `#8a8a90`, lines `#2a2b2f` and background `#08090a`. The
logo is a filled tile at the top left overlapped by an outlined tile at the bottom right. `hero`, `divider`, `flow`,
`merge`, `pairing` and `security` are plain SVG, written by hand. `speed.svg` comes from `scripts/speed_svg.py`
and the benchmark medians in it. The `tui-*.svg` screenshots are recorded from the real binary by
`scripts/tui_capture.py` and `scripts/tui_capture.json`, on a throwaway project in a scratch `HOME` and `PROJ_HOME`;
the header of `tui_capture.py` lists what it needs. Regenerate them after any change to the console that shows up
in them.

## Fuzzing

The decoders and path, delta and merge logic have fuzz targets in `fuzz/`. They need a nightly toolchain and
`cargo-fuzz`:

```sh
cargo +nightly fuzz list
cargo +nightly fuzz run frame_decode -- -max_total_time=60
```

CI fuzzes every target weekly.

## Conventions

* Performance and security come first. Any change on a hot path (scan, fetch, commit, inotify injection) should say
  what it costs.
* Peer data is decoded with postcard, every length is bounded before allocation, and no peer-data path uses
  `unwrap`, indexing or anything else that can panic. Release builds abort on panic, so a panic is a denial of
  service.
* `unsafe` is denied crate-wide and allowed only in `src/sys/`.
* Comments are rare (roughly 1 to 5% of lines), single-line and lowercase, and explain why rather than what.
* Tests must be able to fail for a real bug. Do not add tests that only restate the implementation. Every bug fix
  comes with a regression test.

## Releases

1. Bump the version in `Cargo.toml` and `Cargo.lock`, and add the release's changes to `CHANGELOG.md`.
2. Push to `main` and wait for CI on that exact commit to pass.
3. Tag that commit `vX.Y.Z`, matching the package version, and push the tag.

The release workflow refuses a tag that does not match the package version or whose commit has no successful CI
run on `main`. It builds macOS, Windows and static Linux binaries for arm64 and x86_64 and the signed `Proj.app`
(`Proj-macos.zip`), and publishes them with a `.sha256` file per archive, which `install.sh` and `install.ps1`
verify. Its `sign` job then writes `SHA256SUMS` for every archive and signs it into `SHA256SUMS.sig` (Ed25519 and
ML-DSA-65 over the tag and the manifest) with `tools/release-sign` and the `PROJ_RELEASE_SIGNING_KEY` secret of the
`macos-signing` environment, and checks the signature against `release-keys.txt` before the release is published.
`proj update` verifies that signature.

`release-keys.txt` lists the trusted signers, one `ed25519:<base64> mldsa65:<base64>` line each, newest first, and is
compiled into the binary. A binary accepts only the keys it was built with, so a rotation takes two releases. Run
`release-sign keygen` (it prints the secret on stdout and the public line on stderr) and add the public line to
`release-keys.txt`; the first release with that line is still signed with the old secret. Then store the new secret
as `PROJ_RELEASE_SIGNING_KEY` for the releases after it, and drop the old line once no binary that needs it is in use.
