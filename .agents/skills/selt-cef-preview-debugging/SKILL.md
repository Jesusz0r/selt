---
name: selt-cef-preview-debugging
description: >-
  Debug, modify, and verify Selt's out-of-process CEF Web Preview engine and
  runtime host bridge (`apps/selt-browser-engine` and
  `crates/selt-runtime/src/preview/`). Use when investigating Chromium/CEF
  feature flags, thread-affinity crashes, macOS `code_sign_clone` leaks, native
  sidecar crashes, or preview crash-card lifecycle bugs.
---

# Selt CEF Web Preview Debugging & Invariants

## 1. Verify Chromium/CEF Flags in the Binary

Never trust memory or guessed `k` prefixes for Chromium `base::Feature` names:

1. Inspect the bundled CEF binary directly with `dyld_info -fixups` or `strings`
   to confirm the exact runtime feature string (for example,
   `"MacAppCodeSignClone"`, without a leading `k`).
2. Validate behavior empirically with `python3 scripts/verify-macos-cef-no-clone.py`
   (expect `PASS backend=cef-osr ... created_during=0 created_after=0 exit_code=0`).

## 2. CEF Thread Affinity & Shutdown Ownership

1. `cef::Callback` must only be continued, cancelled, or dropped on
   `ThreadId::IO`. Keep `IoCallback` in `apps/selt-browser-engine/src/cef_dns.rs`
   as the single owner of this invariant: every normal path takes the handle
   explicitly on `ThreadId::IO` (`ResumeCallbackTask::execute` or `resolve_async`
   on `try_send` error), and `IoCallback::drop` unconditionally calls
   `std::mem::forget` on any untaken handle (including `Receiver<DnsJob>::drop`
   when `try_lock()` contends during `shutdown_dns_pool()`).
2. Store `Option<IoCallback>` directly on `DnsJob` and wrap it in
   `Arc<Mutex<IoCallback>>` when placing it inside `cef::wrap_task!` (which
   requires `Clone`).

## 3. Diagnosing Native Browser Engine Crashes on macOS

1. Check `~/.selt/app/logs` first for Rust panics; empty logs mean a native
   signal/crash outside Rust panic hooks.
2. Query macOS crash telemetry with `/usr/bin/log show` filtered for
   `ReportCrash` / `selt-browser-engine`, and check whether
   `~/Library/Logs/DiagnosticReports` exists if `.ips` files are missing.
3. In `crates/selt-runtime/src/preview/sidecar.rs`, report the real signal/exit
   code via non-reaping `waitid(..., WEXITED | WNOHANG | WNOWAIT)` (`#[cfg(unix)]`).
   When `dead == true` and the first probe returns `None`, keep the bounded
   25 ms retry (2 ms sleeps) so stdout EOF does not beat kernel zombie/corpse
   transition on macOS.
4. Filter known benign Chromium stderr noise (`SetApplicationIsDaemon:`,
   `Failed to resolve address for stun.`,
   `Unable to derive validation category for current process`,
   `ProcessIsSignedAndFulfillsRequirement:`) when formatting diagnostics.

## 4. Passive UI Callback Lifecycle Invariant

Passive UI callbacks must never spawn or auto-restart a crashed sidecar behind
the user's back (otherwise the crash card disappears before the user can read or
copy the error):

- In `crates/selt-runtime/src/preview/manager.rs`, keep early returns on
  `self.sidecar_crashed || self.process.is_none()` in `resize_active_to_canvas`
  (after caching logical size/scale), `set_tab_visibility`, `sync_tab_visibility`,
  and `hover_with`.
- Only explicit user actions (`restart_sidecar`, opening/reloading a tab) or
  allowed agent requests should restart the sidecar.
