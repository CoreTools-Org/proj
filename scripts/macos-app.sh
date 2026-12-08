#!/bin/bash
# usage: scripts/macos-app.sh [--install]
#        scripts/macos-app.sh --release (--cli <universal proj> | --cli-arm64 <proj> --cli-x86_64 <proj>)
# local mode builds Proj.app (host app embedding the ProjFS FSKit extension) into target/macos; --install copies it to ~/Applications
# --release builds a universal Developer ID signed, notarized and stapled app into dist/Proj-macos.zip; it reads these from the environment:
#   APPLE_CERTIFICATE (base64 .p12), APPLE_CERTIFICATE_PASSWORD, APPLE_ID, APPLE_PASSWORD (app-specific), APPLE_TEAM_ID,
#   PROJ_FSKIT_PROVISIONING_PROFILE_B64 (base64 Developer ID profile for app.coretools.proj.fskit with the FSKit capability)
set -euo pipefail

# lipo lists the slices in any order
universal() {
    case " $1 " in *" arm64 "*) ;; *) return 1 ;; esac
    case " $1 " in *" x86_64 "*) ;; *) return 1 ;; esac
}

usage() {
    echo "usage: scripts/macos-app.sh [--install]" >&2
    echo "       scripts/macos-app.sh --release (--cli <universal proj> | --cli-arm64 <proj> --cli-x86_64 <proj>)" >&2
    exit 2
}

mode=local
install=0
cli_universal=""
cli_arm64=""
cli_x86_64=""
if [ "$#" -ge 1 ] && [ "$1" = "--release" ]; then
    mode=release
    shift
    while [ "$#" -gt 0 ]; do
        if [ "$#" -lt 2 ]; then usage; fi
        case "$1" in
            --cli) cli_universal="$2" ;;
            --cli-arm64) cli_arm64="$2" ;;
            --cli-x86_64) cli_x86_64="$2" ;;
            *) usage ;;
        esac
        shift 2
    done
    if [ -n "$cli_universal" ]; then
        if [ -n "$cli_arm64" ] || [ -n "$cli_x86_64" ]; then usage; fi
    elif [ -z "$cli_arm64" ] || [ -z "$cli_x86_64" ]; then
        usage
    fi
else
    if [ "$#" -gt 1 ]; then usage; fi
    if [ "$#" -eq 1 ]; then
        if [ "$1" = "--install" ]; then install=1; else usage; fi
    fi
fi

if [ "$(uname -s)" != "Darwin" ]; then
    echo "macos-app.sh only runs on macOS" >&2
    exit 1
fi
tools="xcodegen xcodebuild codesign ditto pluginkit"
if [ "$mode" = release ]; then
    tools="xcodegen xcodebuild codesign ditto security lipo xcrun spctl shasum plutil"
fi
for tool in $tools; do
    if ! command -v "$tool" >/dev/null 2>&1; then
        echo "missing required tool: $tool" >&2
        exit 1
    fi
done

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
version="$(awk -F'"' '/^version = /{print $2; exit}' "$root/Cargo.toml")"
if [ -z "$version" ]; then
    echo "could not read version from $root/Cargo.toml" >&2
    exit 1
fi

if [ "$mode" = release ]; then
    # nothing below may trace: it handles certificates and passwords
    set +x
    expected_team="H2X57PJPJ6"
    fskit_id="$expected_team.app.coretools.proj.fskit"

    for name in APPLE_CERTIFICATE APPLE_CERTIFICATE_PASSWORD APPLE_ID APPLE_PASSWORD APPLE_TEAM_ID PROJ_FSKIT_PROVISIONING_PROFILE_B64; do
        if [ -z "${!name:-}" ]; then
            echo "missing required environment variable: $name" >&2
            exit 1
        fi
    done
    # shell variables are not inherited by child processes, so xcodegen and xcodebuild never see the secrets
    certificate_b64="$APPLE_CERTIFICATE"
    certificate_password="$APPLE_CERTIFICATE_PASSWORD"
    apple_id="$APPLE_ID"
    apple_password="$APPLE_PASSWORD"
    team_id="$APPLE_TEAM_ID"
    profile_b64="$PROJ_FSKIT_PROVISIONING_PROFILE_B64"
    unset APPLE_CERTIFICATE APPLE_CERTIFICATE_PASSWORD APPLE_ID APPLE_PASSWORD APPLE_TEAM_ID PROJ_FSKIT_PROVISIONING_PROFILE_B64
    if [ "$team_id" != "$expected_team" ]; then
        echo "APPLE_TEAM_ID does not match the team the app is built for" >&2
        exit 1
    fi

    work="$(mktemp -d "${RUNNER_TEMP:-${TMPDIR:-/tmp}}/proj-macos-release.XXXXXX")"
    keychain="$work/signing.keychain-db"
    previous_keychains=()
    while IFS= read -r line; do
        line="${line#*\"}"
        previous_keychains+=("${line%\"*}")
    done < <(security list-keychains -d user)

    cleanup() {
        if [ "${#previous_keychains[@]}" -gt 0 ]; then
            security list-keychains -d user -s ${previous_keychains[@]+"${previous_keychains[@]}"} >/dev/null 2>&1 || true
        fi
        security delete-keychain "$keychain" >/dev/null 2>&1 || true
        rm -rf "$work"
    }
    trap cleanup EXIT

    if [ -n "$cli_universal" ]; then
        cli="$cli_universal"
    else
        cli="$work/proj-universal"
        lipo -create -output "$cli" "$cli_arm64" "$cli_x86_64"
    fi
    if [ ! -f "$cli" ]; then
        echo "missing proj binary: $cli" >&2
        exit 1
    fi
    cli_archs="$(lipo -archs "$cli")"
    if ! universal "$cli_archs"; then
        echo "proj binary is not universal (arm64 x86_64): $cli_archs" >&2
        exit 1
    fi

    (cd "$root/macos" && xcodegen generate)

    derived="$root/target/macos-release"
    rm -rf "$derived"
    xcodebuild \
        -project "$root/macos/Proj.xcodeproj" \
        -scheme Proj \
        -configuration Release \
        -destination 'generic/platform=macOS' \
        -derivedDataPath "$derived" \
        ARCHS="arm64 x86_64" \
        ONLY_ACTIVE_ARCH=NO \
        CODE_SIGN_STYLE=Manual \
        CODE_SIGNING_ALLOWED=NO \
        CODE_SIGNING_REQUIRED=NO \
        CODE_SIGN_IDENTITY="" \
        MARKETING_VERSION="$version" \
        build

    app="$derived/Build/Products/Release/Proj.app"
    appex="$app/Contents/Extensions/ProjFS.appex"
    helper="$app/Contents/Helpers/proj"
    if [ ! -d "$appex" ]; then
        echo "build did not produce $appex" >&2
        exit 1
    fi

    app_archs="$(lipo -archs "$app/Contents/MacOS/Proj")"
    if ! universal "$app_archs"; then
        echo "Proj is not universal (arm64 x86_64): $app_archs" >&2
        exit 1
    fi
    built_version="$(plutil -extract CFBundleShortVersionString raw -o - "$app/Contents/Info.plist")"
    if [ "$built_version" != "$version" ]; then
        echo "app version $built_version does not match release version $version" >&2
        exit 1
    fi

    mkdir -p "$app/Contents/Helpers"
    cp "$cli" "$helper"
    chmod 755 "$helper"

    # everything above ran without any secret in reach; from here the secrets are used by signing tools only
    profile="$work/fskit.provisionprofile"
    profile_plist="$work/profile.plist"
    printf '%s' "$profile_b64" | base64 --decode > "$profile"
    security cms -D -i "$profile" > "$profile_plist"
    plist() { /usr/libexec/PlistBuddy -c "Print :$1" "$profile_plist" 2>/dev/null; }
    profile_app_id="$(plist Entitlements:com.apple.application-identifier || plist Entitlements:application-identifier || true)"
    if [ "$profile_app_id" != "$fskit_id" ]; then
        echo "provisioning profile application-identifier is '$profile_app_id', expected '$fskit_id'" >&2
        exit 1
    fi
    if [ "$(plist Entitlements:com.apple.developer.fskit.fsmodule || true)" != "true" ]; then
        echo "provisioning profile lacks com.apple.developer.fskit.fsmodule" >&2
        exit 1
    fi
    if [ "$(plist TeamIdentifier:0 || true)" != "$expected_team" ]; then
        echo "provisioning profile belongs to a different team" >&2
        exit 1
    fi
    expires="$(plutil -extract ExpirationDate raw -o - "$profile_plist")"
    case "$expires" in
        [0-9][0-9][0-9][0-9]-[0-9][0-9]-[0-9][0-9]T*) ;;
        *)
            echo "unexpected provisioning profile expiration format: $expires" >&2
            exit 1
            ;;
    esac
    if [[ "$expires" < "$(date -u +%Y-%m-%dT%H:%M:%SZ)" ]]; then
        echo "provisioning profile expired at $expires" >&2
        exit 1
    fi

    # security takes the keychain and certificate passwords only on argv; the keychain password is random and the keychain is deleted on exit
    keychain_password="$(uuidgen)"
    security create-keychain -p "$keychain_password" "$keychain"
    security set-keychain-settings -lut 21600 "$keychain"
    security unlock-keychain -p "$keychain_password" "$keychain"
    printf '%s' "$certificate_b64" | base64 --decode > "$work/certificate.p12"
    security import "$work/certificate.p12" -k "$keychain" -P "$certificate_password" -T /usr/bin/codesign -T /usr/bin/security >/dev/null
    rm -f "$work/certificate.p12"
    unset certificate_b64 certificate_password profile_b64
    security set-key-partition-list -S apple-tool:,apple: -s -k "$keychain_password" "$keychain" >/dev/null
    # the search list needs the temporary keychain so codesign can build the chain to the Developer ID intermediate
    security list-keychains -d user -s "$keychain" ${previous_keychains[@]+"${previous_keychains[@]}"}

    identity="$(security find-identity -v -p codesigning "$keychain" | awk -v team="($expected_team)" '/Developer ID Application/ && index($0, team) {print $2; exit}')"
    if [ -z "$identity" ]; then
        echo "no Developer ID Application identity for team $expected_team in the imported certificate" >&2
        exit 1
    fi

    # sandboxed extensions need the identifiers Xcode would inject from the profile
    entitlements="$work/ProjFS.entitlements"
    cp "$root/macos/Ext/ProjFS.entitlements" "$entitlements"
    /usr/libexec/PlistBuddy -c "Add :com.apple.application-identifier string $fskit_id" "$entitlements"
    /usr/libexec/PlistBuddy -c "Add :com.apple.developer.team-identifier string $expected_team" "$entitlements"
    cp "$profile" "$appex/Contents/embedded.provisionprofile"

    sign() {
        codesign --force --options runtime --timestamp --keychain "$keychain" --sign "$identity" "$@"
    }
    # the macfuse fallback dlopens libfuse3, which macfuse signs with its own team id
    sign --entitlements "$root/macos/Helper.entitlements" "$helper"
    sign --entitlements "$entitlements" "$appex"
    sign "$app"

    codesign --verify --strict --deep --verbose=2 "$app"
    for signed in "$helper" "$appex" "$app"; do
        flags="$(codesign -d --verbose=2 "$signed" 2>&1)"
        case "$flags" in
            *"flags="*"runtime"*) ;;
            *)
                echo "$signed is not signed with the hardened runtime" >&2
                exit 1
                ;;
        esac
    done
    case "$(codesign -d --entitlements - "$helper" 2>&1)" in
        *com.apple.security.cs.disable-library-validation*) ;;
        *)
            echo "signature of $helper lacks com.apple.security.cs.disable-library-validation" >&2
            exit 1
            ;;
    esac
    case "$(codesign -d --entitlements - "$appex" 2>&1)" in
        *com.apple.developer.fskit.fsmodule*) ;;
        *)
            echo "signature of $appex lacks com.apple.developer.fskit.fsmodule" >&2
            exit 1
            ;;
    esac

    # notarytool takes a flat archive, not the bundle
    ditto -c -k --keepParent "$app" "$work/notarize.zip"
    set +e
    xcrun notarytool submit "$work/notarize.zip" \
        --apple-id "$apple_id" \
        --password "$apple_password" \
        --team-id "$team_id" \
        --wait \
        --output-format json > "$work/notary.json"
    submit_status=$?
    set -e
    notary_state="$(plutil -extract status raw -o - "$work/notary.json" 2>/dev/null || true)"
    notary_id="$(plutil -extract id raw -o - "$work/notary.json" 2>/dev/null || true)"
    if [ "$submit_status" -ne 0 ] || [ "$notary_state" != "Accepted" ]; then
        echo "notarization finished as '${notary_state:-unknown}' (submit exit $submit_status)" >&2
        if [ -n "$notary_id" ]; then
            xcrun notarytool log "$notary_id" \
                --apple-id "$apple_id" \
                --password "$apple_password" \
                --team-id "$team_id" >&2 || true
        fi
        exit 1
    fi

    xcrun stapler staple "$app"
    xcrun stapler validate "$app"
    spctl -a -vv -t exec "$app"

    dist="$root/dist"
    mkdir -p "$dist"
    rm -f "$dist/Proj-macos.zip" "$dist/Proj-macos.zip.sha256"
    ditto -c -k --keepParent "$app" "$dist/Proj-macos.zip"
    (cd "$dist" && shasum -a 256 Proj-macos.zip > Proj-macos.zip.sha256)
    echo "built $dist/Proj-macos.zip (version $version)"
    exit 0
fi

(cd "$root/macos" && xcodegen generate)

xcodebuild \
    -project "$root/macos/Proj.xcodeproj" \
    -scheme Proj \
    -configuration Release \
    -allowProvisioningUpdates \
    -derivedDataPath "$root/target/macos" \
    MARKETING_VERSION="$version" \
    build

app="$root/target/macos/Build/Products/Release/Proj.app"
appex="$app/Contents/Extensions/ProjFS.appex"
if [ ! -d "$appex" ]; then
    echo "build did not produce $appex" >&2
    exit 1
fi

codesign --verify --strict --deep "$app"
entitlements="$(codesign -d --entitlements - "$appex" 2>&1)"
case "$entitlements" in
    *com.apple.developer.fskit.fsmodule*) ;;
    *)
        echo "signature of $appex lacks com.apple.developer.fskit.fsmodule" >&2
        exit 1
        ;;
esac
echo "built $app (version $version)"

if [ "$install" -eq 0 ]; then
    exit 0
fi

dest="$HOME/Applications/Proj.app"
lsregister="/System/Library/Frameworks/CoreServices.framework/Frameworks/LaunchServices.framework/Support/lsregister"

was_enabled=0
if [ -x "$dest/Contents/MacOS/Proj" ] && "$dest/Contents/MacOS/Proj" --status >/dev/null 2>&1; then
    was_enabled=1
fi

mkdir -p "$HOME/Applications"
if [ -d "$dest" ]; then
    rm -rf "$HOME/Applications/Proj.app"
fi
ditto "$app" "$dest"
"$lsregister" -f -R "$dest"
pluginkit -a "$dest/Contents/Extensions/ProjFS.appex"
echo "installed $dest"

status="$("$dest/Contents/MacOS/Proj" --status || true)"
echo "file system extension status: ${status:-unknown}"
if [ "$was_enabled" -eq 1 ] && [ "$status" != "enabled" ]; then
    echo "the extension was enabled before this install; re-signing can require enabling it again under" >&2
    echo "System Settings > General > Login Items & Extensions > File System Extensions" >&2
elif [ "$status" != "enabled" ]; then
    echo "enable it under System Settings > General > Login Items & Extensions > File System Extensions" >&2
fi
