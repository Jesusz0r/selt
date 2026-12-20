#!/usr/bin/env bash
# Package Selt for Linux into release/Selt-<version>-linux-<arch>.tar.gz
# and raw core/agent binaries.
#
# Usage:
#   scripts/package-linux.sh [--profile debug|release] [--skip-build] [--offline] [--require-cef]
set -euo pipefail

PROFILE="release"
SKIP_BUILD=0
OFFLINE_FLAG=""
REQUIRE_CEF=0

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
        --require-cef)
            REQUIRE_CEF=1
            shift
            ;;
        *)
            echo "Usage: $0 [--profile debug|release] [--skip-build] [--offline] [--require-cef]" >&2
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

CEF_PATH="${CEF_PATH:-$HOME/.local/share/cef}"
HAS_CEF=0
if [[ -f "$CEF_PATH/libcef.so" ]]; then
    HAS_CEF=1
elif [[ "$REQUIRE_CEF" -eq 1 ]]; then
    echo "Missing libcef.so in CEF_PATH=$CEF_PATH (--require-cef was set)" >&2
    echo "Install it via: export-cef-dir --force \"$CEF_PATH\"" >&2
    exit 1
fi

if [[ "$SKIP_BUILD" -eq 0 ]]; then
    build_args=(build)
    [[ -n "$OFFLINE_FLAG" ]] && build_args+=("$OFFLINE_FLAG")
    [[ -n "$CARGO_PROFILE_FLAG" ]] && build_args+=("$CARGO_PROFILE_FLAG")
    if [[ "$HAS_CEF" -eq 1 ]]; then
        CEF_PATH="$CEF_PATH" cargo "${build_args[@]}" -p selt -p selt-agent -p selt-core -p selt-browser-engine --features selt-browser-engine/cef
    else
        cargo "${build_args[@]}" -p selt -p selt-agent -p selt-core -p selt-browser-engine
    fi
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
if [[ "$HAS_CEF" -eq 1 ]]; then
    # Keep `bin/` clean and colocate `selt-browser-engine` with `libcef.so` and CEF
    # resources under `lib/selt-browser-engine/` (resolved via `$ORIGIN` rpath).
    CEF_BUNDLE_DIR="$BUNDLE_DIR/lib/selt-browser-engine"
    mkdir -p "$CEF_BUNDLE_DIR"
    cp -RL "$CEF_PATH/." "$CEF_BUNDLE_DIR/"
    cp "$TARGET_DIR/selt-browser-engine" "$CEF_BUNDLE_DIR/selt-browser-engine"
    chmod +x "$CEF_BUNDLE_DIR/selt-browser-engine"
    if [[ -f "$CEF_BUNDLE_DIR/chrome-sandbox" ]]; then
        chmod +x "$CEF_BUNDLE_DIR/chrome-sandbox"
    fi
else
    cp "$TARGET_DIR/selt-browser-engine" "$BUNDLE_DIR/bin/selt-browser-engine"
fi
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

printf '%s\n' "$VERSION" > "$BUNDLE_DIR/.selt-bundle"

TARBALL="$RELEASE_DIR/${BUNDLE_NAME}.tar.gz"
rm -f "$TARBALL"
if command -v pigz >/dev/null 2>&1; then
    tar -C "$STAGING_DIR" -I pigz -cf "$TARBALL" "$BUNDLE_NAME"
else
    tar -C "$STAGING_DIR" -czf "$TARBALL" "$BUNDLE_NAME"
fi

cp "$TARGET_DIR/selt-core" "$RELEASE_DIR/selt-core-linux-${ARCH_TAG}"
cp "$TARGET_DIR/selt-agent" "$RELEASE_DIR/selt-agent-linux-${ARCH_TAG}"
chmod +x "$RELEASE_DIR/selt-core-linux-${ARCH_TAG}" "$RELEASE_DIR/selt-agent-linux-${ARCH_TAG}"

echo "Packaged Linux release v${VERSION} in $RELEASE_DIR"
