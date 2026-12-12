#!/bin/sh
# installs the latest proj release; PROJ_VERSION pins a release, PROJ_INSTALL_DIR overrides ~/.local/bin,
# PROJ_NO_APP=1 installs only the bare binary on macOS 27 and later, where the native app is the default
set -eu

REPO="CoreTools-Org/proj"
DEST="${PROJ_INSTALL_DIR:-$HOME/.local/bin}"
VERSION="${PROJ_VERSION:-latest}"
APP_TEAM="H2X57PJPJ6"
APP_ID="app.coretools.proj"
APP_ZIP="Proj-macos.zip"
LSREGISTER="/System/Library/Frameworks/CoreServices.framework/Frameworks/LaunchServices.framework/Support/lsregister"

say() { printf 'proj-install: %s\n' "$*"; }
die() { printf 'proj-install: error: %s\n' "$*" >&2; exit 1; }

fetch() {
  if command -v curl >/dev/null 2>&1; then
    curl -fsSL --proto '=https' --tlsv1.2 --retry 3 "$1" -o "$2"
  elif command -v wget >/dev/null 2>&1; then
    wget -q "$1" -O "$2"
  else
    die "curl or wget is required"
  fi
}

sha256() {
  if command -v sha256sum >/dev/null 2>&1; then
    sha256sum "$1" | awk '{print $1}'
  elif command -v shasum >/dev/null 2>&1; then
    shasum -a 256 "$1" | awk '{print $1}'
  else
    die "sha256sum or shasum is required"
  fi
}

# downloads $1 and its .sha256 into $tmp and checks the digest
download_verified() {
  say "downloading $1 ($VERSION)"
  fetch "$base/$1" "$tmp/$1" || die "download failed; no release asset $1${2:-}"
  fetch "$base/$1.sha256" "$tmp/$1.sha256" || die "checksum download failed"

  expected="$(awk 'NR == 1 {print $1}' "$tmp/$1.sha256")"
  case "$expected" in
    *[!0-9a-f]* | "") die "malformed checksum file" ;;
  esac
  [ "${#expected}" -eq 64 ] || die "malformed checksum file"
  actual="$(sha256 "$tmp/$1")"
  [ "$expected" = "$actual" ] || die "checksum mismatch (expected $expected, got $actual)"
}

path_hint() {
  case ":$PATH:" in
    *":$DEST:"*) ;;
    *) say "add it to PATH:  export PATH=\"$DEST:\$PATH\"" ;;
  esac
}

cleanup() {
  rm -rf "$tmp"
  if [ -n "$stage" ]; then rm -rf "$stage"; fi
}

install_app() {
  app_dir="$HOME/Applications"
  app="$app_dir/Proj.app"
  helper="Contents/Helpers/proj"

  download_verified "$APP_ZIP" "; this release may predate the native app; set PROJ_NO_APP=1 to install the bare command line tool"

  mkdir "$tmp/x"
  ditto -x -k "$tmp/$APP_ZIP" "$tmp/x"
  listing="$(find "$tmp/x" -mindepth 1 -maxdepth 1 -exec basename {} \; | LC_ALL=C sort | tr '\n' ' ')"
  [ "$listing" = "Proj.app " ] || die "unexpected archive contents: $listing"
  if [ ! -d "$tmp/x/Proj.app" ] || [ -L "$tmp/x/Proj.app" ]; then
    die "archive Proj.app is not a directory"
  fi
  if [ ! -f "$tmp/x/Proj.app/$helper" ] || [ -L "$tmp/x/Proj.app/$helper" ]; then
    die "the app's helper proj is not a regular file"
  fi

  mkdir -p "$app_dir"
  stage="$app_dir/.proj-install-$$.app"
  rm -rf "$stage"
  ditto "$tmp/x/Proj.app" "$stage"

  # developer id application leaf under apple's developer id ca, issued to our team
  codesign --verify --deep --strict -R="anchor apple generic and certificate 1[field.1.2.840.113635.100.6.2.6] exists and certificate leaf[field.1.2.840.113635.100.6.1.13] exists and certificate leaf[subject.OU] = \"$APP_TEAM\"" "$stage" ||
    die "the app's signature does not verify as a Developer ID of team $APP_TEAM"
  details="$(codesign -dv "$stage" 2>&1)" || die "cannot read the app's signature"
  printf '%s\n' "$details" | grep -qx "TeamIdentifier=$APP_TEAM" || die "the app is not signed by team $APP_TEAM"
  bundle_id="$(/usr/libexec/PlistBuddy -c 'Print :CFBundleIdentifier' "$stage/Contents/Info.plist")" || die "cannot read the app's bundle identifier"
  [ "$bundle_id" = "$APP_ID" ] || die "the app's bundle identifier is '$bundle_id', expected $APP_ID"

  app_version="$(/usr/libexec/PlistBuddy -c 'Print :CFBundleShortVersionString' "$stage/Contents/Info.plist")" || die "cannot read the app's version"
  case "$VERSION" in
    latest) ;;
    *) [ "$app_version" = "${VERSION#v}" ] || die "the app is version $app_version, expected ${VERSION#v}" ;;
  esac
  reported="$("$stage/$helper" --version 2>/dev/null)" || die "the app's helper does not run"
  printf '%s\n' "$reported" | tr -s '[:space:]' '\n' | grep -qxF -- "$app_version" ||
    die "the app's helper reports '$reported', expected $app_version"

  old="$app_dir/.proj-old-$$.app"
  if [ -e "$app" ] || [ -L "$app" ]; then
    mv "$app" "$old" || die "cannot move the old app aside to $old"
    if ! mv "$stage" "$app"; then
      mv "$old" "$app" || die "cannot move the new app into place, and the previous app could not be restored; it is at $old"
      die "cannot move the new app into place"
    fi
    rm -rf "$old"
  else
    mv "$stage" "$app" || die "cannot move the new app into place"
  fi
  stage=""

  "$LSREGISTER" -f -R "$app" || say "warning: lsregister failed; open the app once to register it"
  if [ -d "$app/Contents/Extensions/ProjFS.appex" ]; then
    pluginkit -a "$app/Contents/Extensions/ProjFS.appex" || say "warning: pluginkit failed; open the app once to register the extension"
  fi

  if [ -d "$DEST/proj" ] && [ ! -L "$DEST/proj" ]; then
    die "$DEST/proj is a directory"
  fi
  mkdir -p "$DEST"
  ln -s "$app/$helper" "$DEST/proj.link-$$"
  mv -f "$DEST/proj.link-$$" "$DEST/proj"

  say "installed $("$DEST/proj" --version 2>/dev/null || echo proj) as $app"
  say "linked $DEST/proj to the app's command line tool"
  path_hint
  say "one-time step: enable \"proj\" in System Settings > General > Login Items & Extensions > File System Extensions (or open Proj.app)"
}

case "$(uname -s)" in
  Darwin) os="apple-darwin" ;;
  Linux) os="unknown-linux-musl" ;;
  MINGW* | MSYS* | CYGWIN*) die "on Windows, install from PowerShell: irm https://proj.sh/install.ps1 | iex" ;;
  *) die "unsupported OS $(uname -s); proj runs on macOS, Linux and Windows" ;;
esac

case "$(uname -m)" in
  arm64 | aarch64) arch="aarch64" ;;
  x86_64 | amd64) arch="x86_64" ;;
  *) die "unsupported architecture $(uname -m)" ;;
esac

# a shell under rosetta reports x86_64 on apple silicon
if [ "$os" = apple-darwin ] && [ "$arch" = x86_64 ] && [ "$(sysctl -n sysctl.proc_translated 2>/dev/null || true)" = 1 ]; then
  arch="aarch64"
fi

target="$arch-$os"
archive="proj-$target.tar.gz"

app_mode=0
if [ "$os" = apple-darwin ]; then
  darwin="$(uname -r | cut -d. -f1)"
  case "$darwin" in
    *[!0-9]* | "") darwin=0 ;;
  esac
  if [ "$darwin" -ge 27 ]; then
    app_mode=1
  fi
  case "${PROJ_NO_APP:-}" in
    "" | 0) ;;
    *) app_mode=0 ;;
  esac
fi

case "$VERSION" in
  latest) base="https://github.com/$REPO/releases/latest/download" ;;
  *[!0-9A-Za-z.+-]* | "") die "invalid PROJ_VERSION '$VERSION'" ;;
  v*) base="https://github.com/$REPO/releases/download/$VERSION" ;;
  *) base="https://github.com/$REPO/releases/download/v$VERSION" ;;
esac

stage=""
tmp="$(mktemp -d 2>/dev/null || mktemp -d -t proj)"
trap cleanup EXIT
trap 'exit 1' INT TERM

if [ "$app_mode" = 1 ]; then
  install_app
  say "run 'proj doctor' to check your environment"
  exit 0
fi

download_verified "$archive"

listing="$(tar -tzf "$tmp/$archive" | sed 's|^\./||' | LC_ALL=C sort | tr '\n' ' ')"
[ "$listing" = "LICENSE README.md proj " ] || die "unexpected archive contents: $listing"

mkdir "$tmp/x"
tar -xzf "$tmp/$archive" -C "$tmp/x"
if [ ! -f "$tmp/x/proj" ] || [ -L "$tmp/x/proj" ]; then
  die "archive proj is not a regular file"
fi

mkdir -p "$DEST"
cp "$tmp/x/proj" "$DEST/proj.new"
chmod 755 "$DEST/proj.new"
mv -f "$DEST/proj.new" "$DEST/proj"

say "installed $("$DEST/proj" --version 2>/dev/null || echo proj) to $DEST"
path_hint

if [ "$os" = unknown-linux-musl ]; then
  say "'proj join' needs fuse3 (fusermount3) on this machine"
  if ! command -v fusermount3 >/dev/null 2>&1; then
    say "fusermount3 not found; install fuse3 with your package manager:"
    say "  Debian/Ubuntu:  sudo apt install fuse3"
    say "  Fedora/RHEL:    sudo dnf install fuse3"
    say "  Arch:           sudo pacman -S fuse3"
    say "  Alpine:         sudo apk add fuse3"
    say "  openSUSE:       sudo zypper install fuse3"
  fi
fi
say "run 'proj doctor' to check your environment"
