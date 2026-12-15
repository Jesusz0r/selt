#!/usr/bin/env bash
# crates/selt-core owns application Git operations (AGENTS.md: one canonical
# implementation). Production Rust code must never spawn the `git` CLI;
# integration tests under `*/tests/*`, `*/tests*.rs`, and `#[cfg(test)]`
# modules are exempt.
set -euo pipefail

cd "$(dirname "$0")/.."

found=0
while IFS= read -r -d '' file; do
    case "$file" in
        */tests/*|*/tests.rs|*/tests_*.rs)
            continue
            ;;
    esac
    # Strip lines from the first `#[cfg(test)]` onward so inline unit-test
    # fixtures are exempt while all production code above is scanned.
    hit=$(awk '
        /^[[:space:]]*#\[cfg\(test\)\]/ { exit }
        /Command::new\([[:space:]]*"git(\.exe)?"[[:space:]]*\)/ {
            printf "%s:%d:%s\n", FILENAME, NR, $0
        }
    ' "$file")
    if [[ -n "$hit" ]]; then
        printf '%s\n' "$hit"
        found=1
    fi
done < <(find apps crates -type f -name '*.rs' -print0)

if [[ "$found" -ne 0 ]]; then
    echo "error: forbidden git CLI usage in production Rust code (see above)" >&2
    exit 1
fi

echo "ok: no git CLI usage in production Rust code"
