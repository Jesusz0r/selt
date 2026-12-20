#!/usr/bin/env bash
set -euo pipefail

PROFILE="debug"
COPY_FRAMEWORK=0
SKIP_BUILD=0
SKIP_SIGN=0
OFFLINE_FLAG=""
for arg in "$@"; do
    case "$arg" in
        debug|release)
            PROFILE="$arg"
            ;;
        --copy-framework)
            COPY_FRAMEWORK=1
            ;;
        --skip-build)
            SKIP_BUILD=1
            ;;
        --skip-sign)
            SKIP_SIGN=1
            ;;
        --offline)
            OFFLINE_FLAG="--offline"
            ;;
        *)
            echo "Usage: $0 [debug|release] [--copy-framework] [--skip-build] [--skip-sign] [--offline]" >&2
            exit 2
            ;;
    esac
done

case "$PROFILE" in
    debug)
        CARGO_PROFILE_FLAG=""
        ;;
    release)
        CARGO_PROFILE_FLAG="--release"
        ;;
esac

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/.." && pwd)"
CEF_PATH="${CEF_PATH:-$HOME/.local/share/cef}"
FRAMEWORK_NAME="Chromium Embedded Framework.framework"

if [[ ! -d "$CEF_PATH/$FRAMEWORK_NAME" ]]; then
    echo "Missing $FRAMEWORK_NAME in CEF_PATH=$CEF_PATH" >&2
    echo "Install it via: export-cef-dir --force \"$CEF_PATH\"" >&2
    exit 1
fi

export CEF_PATH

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
VERSION="${VERSION:-0.3.5}"

if [[ "$SKIP_BUILD" -eq 0 ]]; then
    build_args=(build)
    [[ -n "$OFFLINE_FLAG" ]] && build_args+=("$OFFLINE_FLAG")
    build_args+=(-p selt-browser-engine --features cef)
    [[ -n "$CARGO_PROFILE_FLAG" ]] && build_args+=("$CARGO_PROFILE_FLAG")
    cargo "${build_args[@]}"
fi

TARGET_DIR="$REPO_ROOT/target/$PROFILE"
BIN_SRC="$TARGET_DIR/selt-browser-engine"
if [[ ! -x "$BIN_SRC" ]]; then
    echo "Missing built browser engine binary: $BIN_SRC" >&2
    exit 1
fi
APP_DIR="$TARGET_DIR/SeltBrowserEngine.app"
CONTENTS_DIR="$APP_DIR/Contents"
MACOS_DIR="$CONTENTS_DIR/MacOS"
FRAMEWORKS_DIR="$CONTENTS_DIR/Frameworks"
RESOURCES_DIR="$CONTENTS_DIR/Resources"

rm -rf "$APP_DIR"
mkdir -p "$MACOS_DIR" "$FRAMEWORKS_DIR" "$RESOURCES_DIR"

cp "$BIN_SRC" "$MACOS_DIR/selt-browser-engine"
chmod +x "$MACOS_DIR/selt-browser-engine"

copy_tree() {
    local flags="$1" src="$2" dst="$3"
    if ! cp -c"$flags" "$src" "$dst" 2>/dev/null; then
        rm -rf "$dst"
        cp -"$flags" "$src" "$dst"
    fi
}

if [[ "$COPY_FRAMEWORK" -eq 1 ]]; then
    copy_tree RL "$CEF_PATH/$FRAMEWORK_NAME" "$FRAMEWORKS_DIR/$FRAMEWORK_NAME"
else
    # Symlink the large CEF framework for fast local builds without duplicating ~200 MB.
    ln -sfn "$CEF_PATH/$FRAMEWORK_NAME" "$FRAMEWORKS_DIR/$FRAMEWORK_NAME"
fi

write_plist() {
    local plist_path="$1"
    local bundle_name="$2"
    local exec_name="$3"
    local bundle_id="$4"
    cat > "$plist_path" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>CFBundleDevelopmentRegion</key>
    <string>English</string>
    <key>CFBundleDisplayName</key>
    <string>${bundle_name}</string>
    <key>CFBundleExecutable</key>
    <string>${exec_name}</string>
    <key>CFBundleIdentifier</key>
    <string>${bundle_id}</string>
    <key>CFBundleInfoDictionaryVersion</key>
    <string>6.0</string>
    <key>CFBundleName</key>
    <string>${bundle_name}</string>
    <key>CFBundlePackageType</key>
    <string>APPL</string>
    <key>CFBundleShortVersionString</key>
    <string>${VERSION}</string>
    <key>CFBundleSignature</key>
    <string>????</string>
    <key>CFBundleVersion</key>
    <string>${VERSION}</string>
    <key>LSEnvironment</key>
    <dict>
        <key>MallocNanoZone</key>
        <string>0</string>
    </dict>
    <key>LSMinimumSystemVersion</key>
    <string>11.0</string>
    <key>LSUIElement</key>
    <true/>
    <key>NSSupportsAutomaticGraphicsSwitching</key>
    <true/>
</dict>
</plist>
EOF
}

write_plist "$CONTENTS_DIR/Info.plist" "SeltBrowserEngine" "selt-browser-engine" "com.selt.browser-engine"

create_helper() {
    local suffix="$1"
    local id_suffix="$2"
    local helper_name="SeltBrowserEngine ${suffix}"
    local helper_app="$FRAMEWORKS_DIR/${helper_name}.app"
    mkdir -p "$helper_app/Contents/MacOS" "$helper_app/Contents/Resources"
    cp "$BIN_SRC" "$helper_app/Contents/MacOS/${helper_name}"
    chmod +x "$helper_app/Contents/MacOS/${helper_name}"
    write_plist \
        "$helper_app/Contents/Info.plist" \
        "$helper_name" \
        "$helper_name" \
        "com.selt.browser-engine.${id_suffix}"
    if [[ "$SKIP_SIGN" -eq 0 ]]; then
        codesign --force --sign - "$helper_app" >/dev/null 2>&1 || true
    fi
}

create_helper "Helper" "helper"
create_helper "Helper (GPU)" "helper.gpu"
create_helper "Helper (Renderer)" "helper.renderer"
create_helper "Helper (Plugin)" "helper.plugin"
create_helper "Helper (Alerts)" "helper.alerts"

if [[ "$SKIP_SIGN" -eq 0 ]]; then
    codesign --force --sign - "$MACOS_DIR/selt-browser-engine" >/dev/null 2>&1 || true
    codesign --force --sign - "$APP_DIR" >/dev/null 2>&1 || true
fi

echo "Bundled $APP_DIR"
