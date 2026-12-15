#!/usr/bin/env bash
# Package Selt for Linux into release/Selt-<version>-linux-<arch>.tar.gz
# and raw core/agent binaries.
#
# Usage:
#   scripts/package-linux.sh [--profile debug|release] [--skip-build] [--offline]
set -euo pipefail

PROFILE="release"
SKIP_BUILD=0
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
        --offline)
            OFFLINE_FLAG="--offline"
            shift
            ;;
        *)
            echo "Usage: $0 [--profile debug|release] [--skip-build] [--offline]" >&2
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
case "$ARCH" in
    x86_64) ARCH_TAG="x64" ;;
    aarch64|arm64) ARCH_TAG="arm64" ;;
    *) ARCH_TAG="$ARCH" ;;
esac

if [[ "$SKIP_BUILD" -eq 0 ]]; then
    build_args=(build)
    [[ -n "$OFFLINE_FLAG" ]] && build_args+=("$OFFLINE_FLAG")
    [[ -n "$CARGO_PROFILE_FLAG" ]] && build_args+=("$CARGO_PROFILE_FLAG")
    cargo "${build_args[@]}" -p selt -p selt-agent -p selt-core -p selt-browser-engine
fi

TARGET_DIR="$REPO_ROOT/target/$PROFILE"
RELEASE_DIR="$REPO_ROOT/release"
mkdir -p "$RELEASE_DIR"

for bin in selt selt-agent selt-core selt-browser-engine; do
    if [[ ! -x "$TARGET_DIR/$bin" ]]; then
        echo "Missing built binary: $TARGET_DIR/$bin" >&2
        exit 1
    fi
done

BUNDLE_NAME="Selt-${VERSION}-linux-${ARCH_TAG}"
STAGING_DIR="$(mktemp -d "${TMPDIR:-/tmp}/selt-linux.XXXXXX")"
trap 'rm -rf "$STAGING_DIR"' EXIT
BUNDLE_DIR="$STAGING_DIR/$BUNDLE_NAME"
mkdir -p "$BUNDLE_DIR/bin" "$BUNDLE_DIR/share/applications" "$BUNDLE_DIR/share/icons/hicolor/512x512/apps"

cp "$TARGET_DIR/selt" "$BUNDLE_DIR/bin/selt"
cp "$TARGET_DIR/selt-agent" "$BUNDLE_DIR/bin/selt-agent"
cp "$TARGET_DIR/selt-core" "$BUNDLE_DIR/bin/selt-core"
cp "$TARGET_DIR/selt-browser-engine" "$BUNDLE_DIR/bin/selt-browser-engine"
chmod +x "$BUNDLE_DIR/bin/"*

if [[ -f "$REPO_ROOT/build/icon.png" ]]; then
    cp "$REPO_ROOT/build/icon.png" "$BUNDLE_DIR/share/icons/hicolor/512x512/apps/selt.png"
fi

cat > "$BUNDLE_DIR/share/applications/selt.desktop" <<EOF
[Desktop Entry]
Name=Selt
Comment=Native coding agent workbench
Exec=selt %F
Icon=selt
Terminal=false
Type=Application
Categories=Development;IDE;
EOF

TARBALL="$RELEASE_DIR/${BUNDLE_NAME}.tar.gz"
rm -f "$TARBALL"
tar -C "$STAGING_DIR" -czf "$TARBALL" "$BUNDLE_NAME"

cp "$TARGET_DIR/selt-core" "$RELEASE_DIR/selt-core-linux-${ARCH_TAG}"
cp "$TARGET_DIR/selt-agent" "$RELEASE_DIR/selt-agent-linux-${ARCH_TAG}"
chmod +x "$RELEASE_DIR/selt-core-linux-${ARCH_TAG}" "$RELEASE_DIR/selt-agent-linux-${ARCH_TAG}"

echo "Packaged Linux release v${VERSION} in $RELEASE_DIR"
