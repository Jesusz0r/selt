#!/usr/bin/env bash
# Package Selt for macOS into release/Selt.app, release/Selt-<version>-<arch>.dmg,
# release/Selt-<version>-<arch>.zip, and raw core/agent binaries.
#
# Usage:
#   scripts/package-macos.sh [--profile debug|release] [--skip-build] [--no-dmg] [--offline]
#
# Optional signing & notarization env vars (used in release CI):
#   CSC_NAME                    Developer ID Application signing identity
#   APPLE_ID                    Apple ID email for notarytool
#   APPLE_APP_SPECIFIC_PASSWORD App-specific password for notarytool
#   APPLE_TEAM_ID               Apple Developer Team ID
set -euo pipefail

PROFILE="release"
SKIP_BUILD=0
NO_DMG=0
OFFLINE_FLAG=""

while [[ $# -gt 0 ]]; do
    case "$1" in
        --profile)
            PROFILE="${2:?missing value for --profile}"
            shift 2
            ;;
        --skip-build)
            SKIP_BUILD=1
            shift
            ;;
        --no-dmg)
            NO_DMG=1
            shift
            ;;
        --offline)
            OFFLINE_FLAG="--offline"
            shift
            ;;
        *)
            echo "Usage: $0 [--profile debug|release] [--skip-build] [--no-dmg] [--offline]" >&2
            exit 2
            ;;
    esac
done

case "$PROFILE" in
    debug) CARGO_PROFILE_FLAG="" ;;
    release) CARGO_PROFILE_FLAG="--release" ;;
    *) echo "Invalid profile: $PROFILE (expected debug or release)" >&2; exit 2 ;;
esac

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/.." && pwd)"
cd "$REPO_ROOT"

VERSION="$(awk '
    /^\[workspace\.package\]/ { in_ws = 1; next }
    /^\[/ { in_ws = 0 }
    in_ws && /^version[[:space:]]*=/ {
        gsub(/["[:space:]]/, "", $2)
        print $2
        exit
    }
' FS='=' Cargo.toml)"

if [[ -z "$VERSION" ]]; then
    echo "Failed to read workspace version from Cargo.toml" >&2
    exit 1
fi

ARCH="$(uname -m)"
if [[ "$ARCH" == "arm64" ]]; then
    ARCH_TAG="arm64"
else
    ARCH_TAG="$ARCH"
fi

CEF_PATH="${CEF_PATH:-$HOME/.local/share/cef}"
HAS_CEF=0
if [[ -d "$CEF_PATH/Chromium Embedded Framework.framework" ]]; then
    HAS_CEF=1
fi

if [[ "$SKIP_BUILD" -eq 0 ]]; then
    build_args=(build)
    [[ -n "$OFFLINE_FLAG" ]] && build_args+=("$OFFLINE_FLAG")
    [[ -n "$CARGO_PROFILE_FLAG" ]] && build_args+=("$CARGO_PROFILE_FLAG")
    cargo "${build_args[@]}" -p selt -p selt-agent -p selt-core -p selt-browser-engine

    if [[ "$HAS_CEF" -eq 1 ]]; then
        CEF_PATH="$CEF_PATH" bash scripts/bundle-browser-engine.sh "$PROFILE" --copy-framework
    fi
fi

TARGET_DIR="$REPO_ROOT/target/$PROFILE"
RELEASE_DIR="$REPO_ROOT/release"
APP_DIR="$RELEASE_DIR/Selt.app"
CONTENTS_DIR="$APP_DIR/Contents"
MACOS_DIR="$CONTENTS_DIR/MacOS"
FRAMEWORKS_DIR="$CONTENTS_DIR/Frameworks"
RESOURCES_DIR="$CONTENTS_DIR/Resources"

for bin in selt selt-agent selt-core; do
    if [[ ! -x "$TARGET_DIR/$bin" ]]; then
        echo "Missing built binary: $TARGET_DIR/$bin" >&2
        exit 1
    fi
done

mkdir -p "$RELEASE_DIR"
rm -rf "$APP_DIR"
mkdir -p "$MACOS_DIR" "$FRAMEWORKS_DIR" "$RESOURCES_DIR"

cp "$TARGET_DIR/selt" "$MACOS_DIR/selt"
cp "$TARGET_DIR/selt-agent" "$MACOS_DIR/selt-agent"
cp "$TARGET_DIR/selt-core" "$MACOS_DIR/selt-core"
chmod +x "$MACOS_DIR/selt" "$MACOS_DIR/selt-agent" "$MACOS_DIR/selt-core"

if [[ -d "$TARGET_DIR/SeltBrowserEngine.app" ]]; then
    cp -R "$TARGET_DIR/SeltBrowserEngine.app" "$FRAMEWORKS_DIR/SeltBrowserEngine.app"
elif [[ -x "$TARGET_DIR/selt-browser-engine" ]]; then
    cp "$TARGET_DIR/selt-browser-engine" "$MACOS_DIR/selt-browser-engine"
    chmod +x "$MACOS_DIR/selt-browser-engine"
fi

if [[ -f "$REPO_ROOT/build/icon.icns" ]]; then
    cp "$REPO_ROOT/build/icon.icns" "$RESOURCES_DIR/icon.icns"
fi

cat > "$CONTENTS_DIR/Info.plist" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>CFBundleDevelopmentRegion</key>
    <string>English</string>
    <key>CFBundleDisplayName</key>
    <string>Selt</string>
    <key>CFBundleExecutable</key>
    <string>selt</string>
    <key>CFBundleIconFile</key>
    <string>icon</string>
    <key>CFBundleIdentifier</key>
    <string>com.selt.app</string>
    <key>CFBundleInfoDictionaryVersion</key>
    <string>6.0</string>
    <key>CFBundleName</key>
    <string>Selt</string>
    <key>CFBundlePackageType</key>
    <string>APPL</string>
    <key>CFBundleShortVersionString</key>
    <string>${VERSION}</string>
    <key>CFBundleSignature</key>
    <string>????</string>
    <key>CFBundleVersion</key>
    <string>${VERSION}</string>
    <key>LSApplicationCategoryType</key>
    <string>public.app-category.developer-tools</string>
    <key>LSMinimumSystemVersion</key>
    <string>13.0</string>
    <key>NSHighResolutionCapable</key>
    <true/>
    <key>NSSupportsAutomaticGraphicsSwitching</key>
    <true/>
</dict>
</plist>
EOF

ENTITLEMENTS="$REPO_ROOT/build/entitlements.mac.plist"
sign_item() {
    local target="$1"
    if [[ -n "${CSC_NAME:-}" ]]; then
        codesign --force --options runtime --timestamp --entitlements "$ENTITLEMENTS" --sign "$CSC_NAME" "$target"
    else
        codesign --force --sign - "$target" >/dev/null 2>&1 || true
    fi
}

if [[ -d "$FRAMEWORKS_DIR/SeltBrowserEngine.app" ]]; then
    for helper in "$FRAMEWORKS_DIR/SeltBrowserEngine.app/Contents/Frameworks/"*.app; do
        [[ -d "$helper" ]] && sign_item "$helper"
    done
    sign_item "$FRAMEWORKS_DIR/SeltBrowserEngine.app"
fi

for bin in "$MACOS_DIR/"*; do
    [[ -f "$bin" ]] && sign_item "$bin"
done
sign_item "$APP_DIR"

cp "$TARGET_DIR/selt-core" "$RELEASE_DIR/selt-core-darwin-${ARCH_TAG}"
cp "$TARGET_DIR/selt-agent" "$RELEASE_DIR/selt-agent-darwin-${ARCH_TAG}"
chmod +x "$RELEASE_DIR/selt-core-darwin-${ARCH_TAG}" "$RELEASE_DIR/selt-agent-darwin-${ARCH_TAG}"

if [[ "$NO_DMG" -eq 0 ]]; then
    ZIP_PATH="$RELEASE_DIR/Selt-${VERSION}-${ARCH_TAG}.zip"
    DMG_PATH="$RELEASE_DIR/Selt-${VERSION}-${ARCH_TAG}.dmg"
    rm -f "$ZIP_PATH" "$DMG_PATH"

    ditto -c -k --keepParent "$APP_DIR" "$ZIP_PATH"

    STAGING_DIR="$(mktemp -d "${TMPDIR:-/tmp}/selt-dmg.XXXXXX")"
    trap 'rm -rf "$STAGING_DIR"' EXIT
    cp -R "$APP_DIR" "$STAGING_DIR/Selt.app"
    ln -s /Applications "$STAGING_DIR/Applications"
    hdiutil create -volname "Selt" -srcfolder "$STAGING_DIR" -ov -format UDZO "$DMG_PATH" >/dev/null

    if [[ -n "${CSC_NAME:-}" ]]; then
        codesign --force --timestamp --sign "$CSC_NAME" "$DMG_PATH"
    fi

    if [[ -n "${CSC_NAME:-}" && -n "${APPLE_ID:-}" && -n "${APPLE_APP_SPECIFIC_PASSWORD:-}" && -n "${APPLE_TEAM_ID:-}" ]]; then
        xcrun notarytool submit "$DMG_PATH" \
            --apple-id "$APPLE_ID" \
            --password "$APPLE_APP_SPECIFIC_PASSWORD" \
            --team-id "$APPLE_TEAM_ID" \
            --wait
        xcrun stapler staple "$DMG_PATH"
    fi
fi

echo "Packaged macOS release v${VERSION} in $RELEASE_DIR"
