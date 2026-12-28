---
name: selt-desktop-computer-use
description: >-
  Build, debug, and audit Selt's out-of-process macOS Desktop Computer Use
  engine and agent tool (`apps/selt-desktop-engine` and
  `crates/selt-agent/src/tools/desktop.rs`). Use when modifying ScreenCaptureKit
  capture/coordinates, multi-display or fullscreen windows, macOS Accessibility
  (AX) trees, Chrome/Electron targeting, Carbon keyboard layouts, Apple Vision
  OCR, Dock activation policy, or auditing live desktop sessions.
---

# Selt Desktop Computer Use Invariants & Debugging

## 1. Process Identity & Dock Policy

- `selt-desktop-engine` must set `NSApplicationActivationPolicyProhibited` on
  startup so macOS does not spawn a second Selt icon in the Dock or `Cmd+Tab`
  while retaining `Selt.app`'s TCC permissions.
- Keep all native macOS FFI strictly inside `apps/selt-desktop-engine/src/macos/`
  so Linux builds retain `#![cfg_attr(not(target_os = "macos"), forbid(unsafe_code))]`.

## 2. Capture Coordinates, Fullscreen, and Multi-Display

- Never assume `CGWindowListCopyWindowInfo` bounds match the ScreenCaptureKit
  pixel buffer (macOS fullscreen / Chrome Immersive Fullscreen can pillarbox if
  outer bounds are used).
- Always derive capture dimensions and returned `logical_bounds` from
  `SCContentFilter.contentRect` and `filter.pointPixelScale`, with
  `cfg.ignoreShadowsSingleWindow = YES` and `cfg.preservesAspectRatio = YES`,
  and use thread-safe `CGDisplayBounds`.
- Always report `logicalWidth`, `logicalHeight`, and
  `coordinateSpace: "logical"` with screenshots, retry transient
  ScreenCaptureKit failures, and surface explicit `screenshotError` details.
- Guard click coordinates against **all active displays**
  (`CGGetDisplaysWithPoint`), not only the primary display.
- After activating windows or switching Spaces, wait for frame settle
  (`selt_mac_wait_window_settled`) before capturing or clicking, and keep
  synthetic `CGEvent` click pacing (`12ms`/`14ms`/`18ms`) intact.

## 3. Universal Keyboard Layouts & Multilingual OCR

- Never hardcode US ANSI keycodes or restrict shortcuts/OCR to English/Spanish.
- Resolve keycodes dynamically via Carbon
  `TISCopyCurrentKeyboardLayoutInputSource` + `UCKeyTranslate` (skip dead keys,
  fall back to ASCII-capable layout for non-Latin/CJK shortcuts, and fall back
  to Unicode text for bare dead-key/IME/emoji characters).
- Enable Apple Vision automatic language detection across all supported
  languages on macOS 13+ (falling back to system preferred languages on older
  versions).
- Do not artificially restrict clipboard paste; Selt handles secret copying
  safely and agents legitimately paste tokens/keys during setup flows.

## 4. macOS Accessibility (AX), Chrome/Electron, and `batch` Schema

- In Objective-C JSON construction (`bridge.m`), always box booleans with
  `@YES` / `@NO` — never integer `0`/`1`, which breaks Rust `serde` `bool`
  deserialization in `scan_ax_nodes` and `menu_graph`. Surface AX JSON parse
  errors explicitly instead of silently returning empty nodes.
- For Chromium/Electron windows, enable `AXEnhancedUserInterface` and
  `AXManualAccessibility`, prioritize `AXWebArea` traversal, include
  `kAXHelpAttribute`, and bound traversal depth/timeout.
- Match localized macOS app names via normalized `bundle_id` segments when
  attaching (e.g. `Calculator` / `Calculadora`, `TextEdit` / `Editor de Texto`).
- Ensure `desktop` `batch` steps load OCR nodes on demand when resolving
  `@ocrN` / `ocr:` selectors, and keep every `desktop.batch.steps` field
  documented in `crates/selt-agent/src/tools/desktop.rs`.

## 5. Auditing Live Sessions & macOS Crashes

1. Inspect live agent runs in
   `~/.selt/agent-sessions/<project-key>/<session-id>/current/session.jsonl` to
   verify logical bounds, click coordinates, AX/OCR resolution, and
   `screenshotError`s.
2. For app crashes, inspect both `~/.selt/app/logs/crash-selt-*.log` (Rust
   panics) and `~/Library/Logs/DiagnosticReports/selt-*.ips` (native signals,
   thread counts, and mutex contention).
