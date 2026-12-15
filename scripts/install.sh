#!/usr/bin/env bash
# Selt source installer (100% Rust).
#
# Builds release binaries (`selt`, `selt-agent`, `selt-core`, `selt-browser-engine`)
# from the checked-out repository and installs symlinks into ~/.local/bin.
set -euo pipefail

case "$0" in
    install.sh | */install.sh) ;;
    *)
        echo "Source installation must run as scripts/install.sh from a checked-out Selt repository" >&2
        exit 1
        ;;
esac

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/.." && pwd)"
if [[ ! -f "$REPO_ROOT/Cargo.toml" ]] || [[ ! -f "$REPO_ROOT/apps/selt/Cargo.toml" ]]; then
    echo "Source installation must run from a checked-out Selt repository" >&2
    exit 1
fi
cd "$REPO_ROOT"

if ! command -v cargo >/dev/null 2>&1; then
    echo "Rust and cargo are required (https://rustup.rs)" >&2
    exit 1
fi

echo "Building Selt release binaries..."
cargo build --release -p selt -p selt-agent -p selt-core -p selt-browser-engine

BIN_DIR="${HOME}/.local/bin"
mkdir -p "$BIN_DIR"
for bin in selt selt-agent; do
    target="$BIN_DIR/$bin"
    if [[ -e "$target" && ! -L "$target" ]]; then
        echo "Skipping $target (existing regular file is not a symlink)" >&2
        continue
    fi
    ln -sfn "$REPO_ROOT/target/release/$bin" "$target"
done

echo
echo "Selt built and linked into $BIN_DIR."
echo "Run:"
echo "  selt"
echo "or:"
echo "  cargo run --release -p selt"
