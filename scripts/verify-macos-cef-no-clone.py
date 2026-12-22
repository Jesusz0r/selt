#!/usr/bin/env python3
"""Smoke-check that macOS CEF `selt-browser-engine` creates zero code_sign_clone.* dirs."""

from __future__ import annotations

import http.server
import json
import os
from pathlib import Path
import queue
import shutil
import subprocess
import sys
import tempfile
import threading
import time

CLONE_ROOT_NAME = "com.selt.browser-engine.code_sign_clone"
CLONE_PREFIX = "code_sign_clone."
HTML_BODY = (
    b"<!doctype html><html><head><title>selt-cef-smoke</title></head>"
    b"<body><h1>ok</h1></body></html>"
)


class _SmokeHandler(http.server.BaseHTTPRequestHandler):
    def do_GET(self) -> None:  # noqa: N802
        self.send_response(200)
        self.send_header("Content-Type", "text/html; charset=utf-8")
        self.send_header("Content-Length", str(len(HTML_BODY)))
        self.end_headers()
        self.wfile.write(HTML_BODY)

    def log_message(self, format: str, *args: object) -> None:  # noqa: A002
        return


def _candidate_clone_roots() -> list[Path]:
    roots: list[Path] = []
    seen: set[Path] = set()

    darwin_tmp = subprocess.check_output(
        ["getconf", "DARWIN_USER_TEMP_DIR"], text=True
    ).strip()
    if darwin_tmp:
        primary = Path(darwin_tmp).resolve().parent / "X" / CLONE_ROOT_NAME
        roots.append(primary)
        seen.add(primary)

    raw_tmpdir = os.environ.get("TMPDIR", "").strip()
    if raw_tmpdir and (
        raw_tmpdir.startswith("/var/folders")
        or raw_tmpdir.startswith("/private/var/folders")
    ):
        tmp_path = Path(raw_tmpdir)
        if tmp_path.name == "T":
            secondary = tmp_path.resolve().parent / "X" / CLONE_ROOT_NAME
            if secondary not in seen:
                roots.append(secondary)
                seen.add(secondary)

    return roots


def _snapshot_clones(roots: list[Path]) -> set[Path]:
    found: set[Path] = set()
    for root in roots:
        if not root.is_dir():
            continue
        try:
            for entry in root.iterdir():
                if entry.name.startswith(CLONE_PREFIX):
                    found.add(entry)
        except OSError:
            continue
    return found


def _dump_diagnostics(
    label: str, stderr_lines: list[str], seen_events: list[dict[str, object]]
) -> None:
    print(f"ERROR: {label}", file=sys.stderr)
    if seen_events:
        print(f"Recent events ({len(seen_events)}):", file=sys.stderr)
        for ev in seen_events[-20:]:
            print(f"  {json.dumps(ev)}", file=sys.stderr)
    if stderr_lines:
        print(f"stderr tail ({len(stderr_lines)} lines):", file=sys.stderr)
        for line in stderr_lines[-40:]:
            print(f"  {line.rstrip()}", file=sys.stderr)


def _send_cmd(proc: subprocess.Popen[str], payload: dict[str, object]) -> None:
    assert proc.stdin is not None
    proc.stdin.write(json.dumps(payload) + "\n")
    proc.stdin.flush()


def main() -> int:
    if len(sys.argv) != 2:
        print(
            f"Usage: {sys.argv[0]} <path/to/SeltBrowserEngine.app/Contents/MacOS/selt-browser-engine>",
            file=sys.stderr,
        )
        return 2

    engine_bin = Path(sys.argv[1]).resolve()
    if not engine_bin.is_file() or not os.access(engine_bin, os.X_OK):
        print(f"ERROR: engine binary not executable: {engine_bin}", file=sys.stderr)
        return 2

    clone_roots = _candidate_clone_roots()
    if not clone_roots:
        print("ERROR: could not determine macOS clone root", file=sys.stderr)
        return 2

    before = _snapshot_clones(clone_roots)

    server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), _SmokeHandler)
    port = int(server.server_address[1])
    server_thread = threading.Thread(target=server.serve_forever, daemon=True)
    server_thread.start()

    cache_dir = Path(tempfile.mkdtemp(prefix="selt-cef-smoke-"))
    env = os.environ.copy()
    env["SELT_PREVIEW_CACHE_DIR"] = str(cache_dir)

    proc: subprocess.Popen[str] | None = None
    stderr_lines: list[str] = []
    seen_events: list[dict[str, object]] = []
    events_q: queue.Queue[dict[str, object] | None] = queue.Queue()

    try:
        proc = subprocess.Popen(
            [str(engine_bin)],
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            bufsize=1,
            env=env,
        )

        def _read_stdout() -> None:
            assert proc is not None and proc.stdout is not None
            for line in proc.stdout:
                stripped = line.strip()
                if not stripped:
                    continue
                try:
                    obj = json.loads(stripped)
                except json.JSONDecodeError:
                    stderr_lines.append(f"[non-json stdout] {stripped}")
                    continue
                if isinstance(obj, dict):
                    events_q.put(obj)
            events_q.put(None)

        def _read_stderr() -> None:
            assert proc is not None and proc.stderr is not None
            for line in proc.stderr:
                stderr_lines.append(line)

        stdout_thread = threading.Thread(target=_read_stdout, daemon=True)
        stderr_thread = threading.Thread(target=_read_stderr, daemon=True)
        stdout_thread.start()
        stderr_thread.start()

        # 1. Wait up to 20s for `ready` with backend == "cef".
        deadline = time.monotonic() + 20.0
        ready = False
        while time.monotonic() < deadline:
            remaining = max(0.05, deadline - time.monotonic())
            try:
                ev = events_q.get(timeout=min(remaining, 0.5))
            except queue.Empty:
                if proc.poll() is not None:
                    _dump_diagnostics(
                        f"engine exited prematurely before ready (code={proc.returncode})",
                        stderr_lines,
                        seen_events,
                    )
                    return 1
                continue
            if ev is None:
                proc.wait(timeout=5)
                _dump_diagnostics(
                    f"stdout closed before ready (code={proc.returncode})",
                    stderr_lines,
                    seen_events,
                )
                return 1
            seen_events.append(ev)
            if ev.get("event") == "fault":
                _dump_diagnostics(
                    f"received fault before ready: {ev.get('message')}",
                    stderr_lines,
                    seen_events,
                )
                return 1
            if ev.get("event") == "ready":
                backend = ev.get("backend")
                if backend not in ("cef", "cef-osr"):
                    _dump_diagnostics(
                        f"expected backend='cef-osr', got {backend!r}",
                        stderr_lines,
                        seen_events,
                    )
                    return 1
                ready_backend = str(backend)
                ready = True
                break

        if not ready:
            _dump_diagnostics(
                "timed out waiting for ready event", stderr_lines, seen_events
            )
            return 1

        # 2. Open a session and navigate to our local HTTP page.
        target_prefix = f"http://127.0.0.1:{port}"
        _send_cmd(
            proc,
            {
                "cmd": "create_session",
                "preview_id": "p1",
                "project_id": "proj1",
                "viewport": "desktop",
            },
        )
        _send_cmd(
            proc,
            {
                "cmd": "navigate",
                "preview_id": "p1",
                "url": f"{target_prefix}/",
            },
        )

        # 3. Wait up to 25s for completed navigation or a rendered frame.
        session_created = False
        loaded = False
        deadline = time.monotonic() + 25.0
        while time.monotonic() < deadline:
            remaining = max(0.05, deadline - time.monotonic())
            try:
                ev = events_q.get(timeout=min(remaining, 0.5))
            except queue.Empty:
                if proc.poll() is not None:
                    _dump_diagnostics(
                        f"engine exited prematurely during load (code={proc.returncode})",
                        stderr_lines,
                        seen_events,
                    )
                    return 1
                continue
            if ev is None:
                proc.wait(timeout=5)
                _dump_diagnostics(
                    f"stdout closed during load (code={proc.returncode})",
                    stderr_lines,
                    seen_events,
                )
                return 1
            seen_events.append(ev)
            ev_name = ev.get("event")
            if ev_name == "fault":
                _dump_diagnostics(
                    f"received fault during load: {ev.get('message')}",
                    stderr_lines,
                    seen_events,
                )
                return 1
            if ev_name == "session_created" and ev.get("preview_id") == "p1":
                session_created = True
            elif (
                ev_name == "navigated"
                and ev.get("preview_id") == "p1"
                and str(ev.get("url", "")).startswith(target_prefix)
                and ev.get("loading") is False
            ):
                loaded = True
                break
            elif (
                session_created
                and ev_name in ("frame_file", "frame")
                and ev.get("preview_id") == "p1"
            ):
                loaded = True
                break

        if not loaded:
            _dump_diagnostics(
                "timed out waiting for navigated(loading=false) or frame event",
                stderr_lines,
                seen_events,
            )
            return 1

        # 4. Keep the browser session open so any async CodeSignCloneManager task would run.
        time.sleep(3.0)
        during = _snapshot_clones(clone_roots)
        created_during = sorted(during - before)
        if created_during:
            _dump_diagnostics(
                f"created {len(created_during)} code_sign_clone dir(s) while active: "
                + ", ".join(str(p) for p in created_during),
                stderr_lines,
                seen_events,
            )
            return 1

        # 5. Graceful shutdown.
        _send_cmd(proc, {"cmd": "shutdown"})
        if proc.stdin is not None:
            proc.stdin.close()
        try:
            exit_code = proc.wait(timeout=15.0)
        except subprocess.TimeoutExpired:
            _dump_diagnostics(
                "timed out waiting for graceful shutdown", stderr_lines, seen_events
            )
            return 1

        stderr_thread.join(timeout=2.0)
        if exit_code != 0:
            _dump_diagnostics(
                f"expected exit_code=0 on shutdown, got {exit_code}",
                stderr_lines,
                seen_events,
            )
            return 1

        after = _snapshot_clones(clone_roots)
        created_after = sorted(after - before)
        if created_after:
            _dump_diagnostics(
                f"created {len(created_after)} code_sign_clone dir(s) after shutdown: "
                + ", ".join(str(p) for p in created_after),
                stderr_lines,
                seen_events,
            )
            return 1

        roots_str = ", ".join(str(r) for r in clone_roots)
        print(
            f"PASS backend={ready_backend} roots=[{roots_str}] "
            f"created_during=0 created_after=0 exit_code={exit_code}"
        )
        return 0
    finally:
        if proc is not None and proc.poll() is None:
            proc.terminate()
            try:
                proc.wait(timeout=3.0)
            except subprocess.TimeoutExpired:
                proc.kill()
                proc.wait(timeout=3.0)
        server.shutdown()
        server.server_close()
        shutil.rmtree(cache_dir, ignore_errors=True)


if __name__ == "__main__":
    raise SystemExit(main())
