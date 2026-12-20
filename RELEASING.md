# Releasing Selt

This runbook covers the Rust-only release pipeline: signing certificates,
CI secrets, local packaging, and the tag-driven GitHub release workflow.

## The release command

```bash
# 1. Bump `[workspace.package].version` in root Cargo.toml (must match the tag).
# 2. Update Cargo.lock (`cargo update --workspace --offline`, avoids building `target/`).
# 3. Commit with a `chore(release):` prefix and push:
git commit -m "chore(release): bump version to v0.2.0"
git push origin main
# 4. Tag and push:
git tag v0.2.0
git push origin v0.2.0
```

> **Why `chore(release):`?** `.github/workflows/lint.yml` skips single-commit
> pushes whose message starts with `chore(release):` so cutting a release from
> an already-green `main` does not run duplicate Linux/macOS CI. If a push
> contains additional commits before the release bump, `lint.yml` still runs.

GitHub Actions (`.github/workflows/release.yml`) runs `verify` (version/tag
match, `scripts/no-git-cli.sh`, `cargo fmt --all -- --check`) in parallel with
`build`, then `publish` once both pass. Full workspace Clippy and tests run in
`.github/workflows/lint.yml` on `main` and pull requests; if `verify` finds no
passing `lint.yml` run for `HEAD` (or for `HEAD^` when `HEAD` only touches
`Cargo.toml`/`Cargo.lock`), it runs Clippy, builds `selt-browser-engine`, and
executes `cargo test --workspace` as a fallback gate before `publish`.

`build` packages:
- **macOS arm64:** `Selt-<version>-arm64.dmg`, `Selt-<version>-arm64.zip`,
  `selt-core-darwin-arm64`, `selt-agent-darwin-arm64`
- **Linux x64:** `Selt-<version>-linux-x64.tar.gz`,
  `selt-core-linux-x64`, `selt-agent-linux-x64`

Verify with:

```bash
gh run list --limit 1
gh release view v0.2.0
```

## Local packaging

```bash
# macOS (.app, .dmg, .zip + raw core/agent binaries under release/)
./scripts/package-macos.sh --profile release

# Fast local .app bundle check using existing debug binaries (skipping DMG)
./scripts/package-macos.sh --profile debug --skip-build --no-dmg

# Linux (.tar.gz + raw core/agent binaries under release/)
./scripts/package-linux.sh --profile release
```

When `CEF_PATH` points to an exported CEF directory containing
`Chromium Embedded Framework.framework` (macOS) or `libcef.so` (Linux):
- `scripts/package-macos.sh` invokes `scripts/bundle-browser-engine.sh release --copy-framework`, embeds `SeltBrowserEngine.app` under `Selt.app/Contents/Frameworks/`, verifies the framework is a real directory (never a symlink), and signs nested `.dylib`s and `Chromium Embedded Framework.framework` inside-out before signing the helpers and outer `.app`.
- `scripts/package-linux.sh` builds `selt-browser-engine --features cef` and bundles it alongside `libcef.so` and CEF resources under `lib/selt-browser-engine/` (discovered via `$ORIGIN` rpath).
- CI (`release.yml`) caches and runs `export-cef-dir` on both `macos-15` and `ubuntu-24.04` and passes `--require-cef` so releases fail loudly instead of shipping the static stub backend.

## Prerequisites (macOS signing & notarization)

### The signing certificate

Apple's notary service rejects binaries signed with an **Apple Distribution**
certificate. You must sign with a **Developer ID Application** certificate:

1. Generate a CSR (`openssl req -new -newkey rsa:2048 -nodes ...`).
2. https://developer.apple.com/account/resources/certificates/list →
   **+** → **Developer ID** → **Developer ID Application** → upload the CSR.
3. Download and install the certificate; pair it with its private key in the
   login keychain.

Locally, export `CSC_NAME="Developer ID Application"` to sign with your
keychain identity. Without `CSC_NAME`, `scripts/package-macos.sh` performs
ad-hoc signing (`codesign --force --sign -`).

### The CI secrets

Repo secrets (https://github.com/Jesusz0r/selt/settings/secrets/actions):

| Secret | Value |
|---|---|
| `CSC_LINK` | base64 of the exported `.p12` identity |
| `CSC_KEY_PASSWORD` | the `.p12` export password |
| `CSC_NAME` | `Developer ID Application: ...` |
| `APPLE_ID` | the Apple account email |
| `APPLE_APP_SPECIFIC_PASSWORD` | app-specific password from https://appleid.apple.com |
| `APPLE_TEAM_ID` | Apple Developer Team ID |

Export the `.p12` from Keychain Access and upload without printing values:

```bash
base64 -i ~/Desktop/selt-dev-id.p12 | gh secret set CSC_LINK
gh secret set CSC_KEY_PASSWORD
```

When all four notarization variables (`CSC_NAME`, `APPLE_ID`,
`APPLE_APP_SPECIFIC_PASSWORD`, `APPLE_TEAM_ID`) are set, `scripts/package-macos.sh`
signs with hardened runtime (`build/entitlements.mac.plist`), submits the `.dmg`
via `xcrun notarytool submit --wait`, and staples it with `xcrun stapler staple`.

## The icon

`build/icon.svg`, `build/icon.icns`, and `build/icon.png` are committed under
`build/` and embedded directly by `scripts/package-macos.sh` and
`scripts/package-linux.sh`.

## Known failures (do not repeat)

1. **Tag/version mismatch.** The release workflow fails fast in `verify` and
   `build` if `Cargo.toml`'s `[workspace.package].version` does not equal the git
   tag (without the leading `v`). Keep them in lockstep.
2. **Nested binaries must be signed inside-out.** `scripts/package-macos.sh`
   signs nested `.dylib` libraries inside `Chromium Embedded Framework.framework`,
   the framework itself, CEF helpers, `SeltBrowserEngine.app`, `Contents/MacOS/*`
   (`selt`, `selt-agent`, `selt-core`), and finally `Selt.app` itself (running
   `codesign --verify --deep --strict` when signing with a Developer ID) before
   zipping and creating the `.dmg`.
3. **Never symlink the CEF framework in a distributable `.dmg`.** Local dev
   uses symlinks in `scripts/bundle-browser-engine.sh` for speed; release
   packaging always passes `--copy-framework`.
4. **Apple Distribution cert trap.** Only **Developer ID Application** passes
   notarization for real compiled binaries.

## Distribution channels

- **End users:** `.dmg` (macOS arm64) and `.tar.gz` (Linux x64) on GitHub
  Releases — zero Node/Electron runtime required.
- **From source:** `./scripts/install.sh` requires only a git checkout and
  Rust/cargo (`rust-toolchain.toml`).
