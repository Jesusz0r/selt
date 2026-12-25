#!/usr/bin/env python3
"""Deterministic Web Computer Use benchmark suite for Selt (`selt-browser-engine`).

Runs 10 real-world interactive scenarios against a local 127.0.0.1 HTTP fixture server
over the real `selt-browser-engine` JSONL stdio protocol (CEF OSR or local engine):

  S1.  form_5step            — 5-step form fill + select + submit
  S2.  animated_60fps        — Continuous 60fps CSS/rAF spinner + click panel reveal
  S3.  sse_hmr_stream        — Active text/event-stream (SSE/HMR) + DOM mutation click
  S4.  slow_ssr_navigation   — Slow 1.8s TTFB server navigation + stop_on_navigation
  S5.  cookie_and_modal      — Conditional cookie banner + dynamic modal action
  S6.  virtual_scroll_list   — Virtualized 4000px list (CTA mounts only at scrollY>=2100)
  S7.  canvas_and_zoom_150   — Interactive <canvas> click accuracy at 150% zoom
  S8.  drag_slider           — PointerEvents drag slider from 10% to 85%
  S9.  dense_saas_100        — 100-item SaaS table (measures snapshot/delta & 32KiB budget)
  S10. large_viewport_2k     — 2560×1440 screen popover (measures foveated vision token gain)

Measures:
  - Engine wall-clock latency (ms)
  - Required LLM round-trips (`llm_turns`) & modeled E2E time (`llm_turns * 2500ms + engine_ms`)
  - Text payload bytes & estimated text tokens (`ceil(bytes / 4)`)
  - Visual pixel area & estimated vision tokens (full viewport vs foveated crop)
  - Correctness / pass rate per scenario

Usage:
  python3 scripts/bench-web-computer-use.py \\
    --engine /Applications/Selt.app/Contents/Frameworks/SeltBrowserEngine.app/Contents/MacOS/selt-browser-engine \\
    --label v0.3.34-baseline \\
    --out /tmp/selt-bench-baseline.json

  python3 scripts/bench-web-computer-use.py --compare /tmp/selt-bench-baseline.json /tmp/selt-bench-after.json
"""

from __future__ import annotations

import argparse
import http.server
import json
import math
import os
import queue
import socketserver
import subprocess
import sys
import tempfile
import threading
import time
from dataclasses import asdict, dataclass
from pathlib import Path
from typing import Any

DEFAULT_ENGINE_PATHS = [
    "target/release/SeltBrowserEngine.app/Contents/MacOS/selt-browser-engine",
    "target/debug/SeltBrowserEngine.app/Contents/MacOS/selt-browser-engine",
    "/Applications/Selt.app/Contents/Frameworks/SeltBrowserEngine.app/Contents/MacOS/selt-browser-engine",
    "target/release/selt-browser-engine",
    "target/debug/selt-browser-engine",
]

ESTIMATED_LLM_TURN_MS = 2500.0


def estimate_vision_tokens(width: int, height: int) -> int:
    """Rough OpenAI/Anthropic-style tile vision token estimate (~750px²/token, 85 base)."""
    if width <= 0 or height <= 0:
        return 0
    # Match common 512x512 tile budgeting (~170 tokens/tile + 85 base).
    tiles_x = max(1, math.ceil(width / 512))
    tiles_y = max(1, math.ceil(height / 512))
    return 85 + 170 * tiles_x * tiles_y


def estimate_text_tokens(byte_len: int) -> int:
    return math.ceil(max(0, byte_len) / 4)


# ---------------------------------------------------------------------------
# Deterministic local HTTP fixture server (S1..S8)
# ---------------------------------------------------------------------------

S1_FORM_HTML = """<!doctype html><html><head><title>S1 Form</title></head><body>
<h1>Account Setup</h1>
<form id="setup" onsubmit="event.preventDefault(); document.getElementById('result').textContent = 'SAVED:' + document.getElementById('email').value + ':' + document.getElementById('name').value + ':' + document.getElementById('plan').value + ':' + document.getElementById('agree').checked;">
  <label for="email">Email</label><input id="email" type="email" placeholder="Email" />
  <label for="name">Full Name</label><input id="name" type="text" placeholder="Full Name" />
  <label for="plan">Plan</label>
  <select id="plan"><option value="free">Free</option><option value="pro">Pro</option><option value="team">Team</option></select>
  <label><input id="agree" type="checkbox" /> Accept terms</label>
  <button id="submit-btn" type="submit">Create Account</button>
</form>
<div id="result">IDLE</div>
</body></html>"""

S2_ANIMATED_HTML = """<!doctype html><html><head><title>S2 Animated 60fps</title>
<style>
  @keyframes spin { from { transform: rotate(0deg); } to { transform: rotate(360deg); } }
  .spinner { width: 28px; height: 28px; border: 4px solid #ddd; border-top-color: #09f; border-radius: 50%; animation: spin 0.6s linear infinite; }
</style></head><body>
<div class="spinner"></div>
<div id="tick">0</div>
<button id="toggle-panel" onclick="document.getElementById('panel').style.display='block'; document.getElementById('status').textContent='OPENED';">Open Panel</button>
<div id="panel" style="display:none; padding:16px; border:1px solid #333; margin-top:12px;">
  <p>Panel Details Ready</p>
  <button id="confirm-panel" onclick="document.getElementById('status').textContent='CONFIRMED';">Confirm Panel</button>
</div>
<div id="status">CLOSED</div>
<script>
  let n = 0;
  function step() { n++; document.getElementById('tick').textContent = String(n); requestAnimationFrame(step); }
  requestAnimationFrame(step);
</script>
</body></html>"""

S3_SSE_HTML = """<!doctype html><html><head><title>S3 SSE Stream</title></head><body>
<h1>Live Dashboard</h1>
<div id="sse-state">connecting</div>
<button id="deploy-btn" onclick="document.getElementById('deploy-status').textContent='DEPLOYED';">Deploy Now</button>
<div id="deploy-status">READY</div>
<script>
  const es = new EventSource('/events');
  es.onmessage = (e) => { document.getElementById('sse-state').textContent = 'live:' + e.data; };
</script>
</body></html>"""

S4_SLOW_NAV_START_HTML = """<!doctype html><html><head><title>S4 Start</title></head><body>
<h1>Start Page</h1>
<a id="slow-link" href="/s4-dest">Go to Dashboard</a>
<input id="should-not-fill" value="initial" />
</body></html>"""

S4_SLOW_NAV_DEST_HTML = """<!doctype html><html><head><title>S4 Dashboard</title></head><body>
<h1>Dashboard Loaded</h1>
<div id="dest-marker">ARRIVED</div>
</body></html>"""

S5_COOKIE_MODAL_HTML = """<!doctype html><html><head><title>S5 Cookie Modal</title>
<style>
  #cookie-banner { position:fixed; bottom:0; left:0; right:0; background:#222; color:#fff; padding:16px; z-index:100; }
  #modal { display:none; position:fixed; top:120px; left:200px; width:420px; background:#fff; border:2px solid #111; padding:20px; z-index:200; }
</style></head><body>
<h1>Settings</h1>
<button id="open-modal" onclick="document.getElementById('modal').style.display='block';">Delete Workspace</button>
<div id="modal">
  <h2>Confirm Action</h2>
  <input id="confirm-input" placeholder="Type DELETE" />
  <button id="modal-confirm" onclick="document.getElementById('modal-result').textContent='DELETED:' + document.getElementById('confirm-input').value; document.getElementById('modal').style.display='none';">Confirm Delete</button>
</div>
<div id="modal-result">PENDING</div>
<div id="cookie-banner">
  <span>We use cookies.</span>
  <button id="accept-cookies" onclick="document.getElementById('cookie-banner').remove();">Accept Cookies</button>
</div>
</body></html>"""

def build_s6_scroll_html() -> str:
    rows = "\n".join(
        f'<div style="height:36px; border-bottom:1px solid #eee;">Row item #{i}</div>'
        for i in range(1, 115)
    )
    return f"""<!doctype html><html><head><title>S6 Virtualized Scroll List</title></head><body>
<h1>Billing History</h1>
{rows}
<div id="lazy-footer" style="min-height:120px;"></div>
<div id="billing-status">WAIT</div>
<script>
  let mounted = false;
  function maybeMount() {{
    if (!mounted && window.scrollY >= 2100) {{
      mounted = true;
      const btn = document.createElement('button');
      btn.id = 'billing-cta';
      btn.textContent = 'Confirm Billing';
      btn.onclick = () => {{ document.getElementById('billing-status').textContent = 'BILLING_OK'; }};
      document.getElementById('lazy-footer').appendChild(btn);
    }}
  }}
  window.addEventListener('scroll', maybeMount, {{ passive: true }});
  maybeMount();
</script>
</body></html>"""


def build_s9_dense_saas_html() -> str:
    rows = []
    for i in range(1, 95):
        rows.append(
            f'<tr data-id="{i}"><td>ISS-{1000 + i}</td>'
            f'<td>Fix latency regression in worker pool shard #{i}</td>'
            f'<td><button class="assign-btn" id="assign-{i}" onclick="document.getElementById(\'s9-out\').textContent=\'ASSIGNED:{i}\'">Assign #{i}</button></td>'
            f'<td><a href="#issue-{i}">View #{i}</a></td></tr>'
        )
    return f"""<!doctype html><html><head><title>S9 Dense SaaS Tracker</title></head><body>
<header>
  <input id="search-issues" placeholder="Filter issues..." />
  <button id="new-issue">New Issue</button>
  <span id="s9-out">IDLE</span>
</header>
<table><tbody>{''.join(rows)}</tbody></table>
</body></html>"""


S10_LARGE_2K_HTML = """<!doctype html><html><head><title>S10 2K Viewport Popover</title>
<style>
  body { margin: 0; font-family: sans-serif; background: #0f172a; color: #e2e8f0; }
  .toolbar { display:flex; gap:16px; padding:20px 32px; background:#1e293b; }
  #popover { display:none; position:fixed; top:84px; right:40px; width:340px; padding:16px; background:#1e293b; border:1px solid #38bdf8; border-radius:8px; }
</style></head><body>
<div class="toolbar">
  <button id="open-alerts" onclick="document.getElementById('popover').style.display='block';">Alerts (1)</button>
  <span id="alert-state">UNREAD</span>
</div>
<div id="popover">
  <h3>Deployment Alert</h3>
  <p>Production build #482 is ready to promote.</p>
  <button id="ack-alert" onclick="document.getElementById('alert-state').textContent='ACKED'; document.getElementById('popover').style.display='none';">Promote Now</button>
</div>
</body></html>"""


S7_CANVAS_ZOOM_HTML = """<!doctype html><html><head><title>S7 Canvas Zoom</title>
<style>body { margin: 0; padding: 0; }</style></head><body>
<canvas id="board" width="600" height="400" style="display:block; width:600px; height:400px; background:#f5f5f5;"></canvas>
<div id="canvas-state">HITS:0</div>
<script>
  const c = document.getElementById('board');
  const ctx = c.getContext('2d');
  let hits = 0;
  // Target button drawn in CSS coordinates x=[200..320], y=[140..200] (center 260, 170).
  function draw() {
    ctx.fillStyle = '#f5f5f5';
    ctx.fillRect(0, 0, 600, 400);
    ctx.fillStyle = hits > 0 ? '#16a34a' : '#2563eb';
    ctx.fillRect(200, 140, 120, 60);
    ctx.fillStyle = '#ffffff';
    ctx.font = '16px sans-serif';
    ctx.fillText(hits > 0 ? 'CLICKED' : 'TARGET', 228, 176);
  }
  draw();
  c.addEventListener('click', (e) => {
    const r = c.getBoundingClientRect();
    const x = e.clientX - r.left;
    const y = e.clientY - r.top;
    if (x >= 200 && x <= 320 && y >= 140 && y <= 200) {
      hits++;
      document.getElementById('canvas-state').textContent = 'HITS:' + hits;
      draw();
    } else {
      document.getElementById('canvas-state').textContent = 'MISS:' + Math.round(x) + ',' + Math.round(y);
    }
  });
</script>
</body></html>"""

S8_DRAG_HTML = """<!doctype html><html><head><title>S8 Drag Slider</title>
<style>
  body { margin: 0; padding: 40px; user-select: none; }
  #track { position: relative; width: 400px; height: 24px; background: #e5e7eb; border-radius: 12px; }
  #knob { position: absolute; left: 20px; top: -4px; width: 32px; height: 32px; background: #2563eb; border-radius: 50%; cursor: grab; }
</style></head><body>
<div id="track"><div id="knob"></div></div>
<div id="slider-val">VALUE:5</div>
<script>
  const track = document.getElementById('track');
  const knob = document.getElementById('knob');
  const out = document.getElementById('slider-val');
  let dragging = false;
  function updateAt(clientX) {
    const r = track.getBoundingClientRect();
    const pct = Math.max(0, Math.min(100, Math.round(((clientX - r.left) / r.width) * 100)));
    knob.style.left = Math.round((pct / 100) * (r.width - 32)) + 'px';
    out.textContent = 'VALUE:' + pct;
  }
  knob.addEventListener('mousedown', (e) => { dragging = true; updateAt(e.clientX); });
  window.addEventListener('mousemove', (e) => { if (dragging) updateAt(e.clientX); });
  window.addEventListener('mouseup', (e) => { if (dragging) { updateAt(e.clientX); dragging = false; } });
</script>
</body></html>"""

S6_SCROLL_HTML = build_s6_scroll_html()
S9_DENSE_SAAS_HTML = build_s9_dense_saas_html()


class ThreadedHTTPServer(socketserver.ThreadingMixIn, http.server.HTTPServer):
    daemon_threads = True
    allow_reuse_address = True

    def handle_error(self, request: Any, client_address: Any) -> None:
        exc_type = sys.exc_info()[0]
        if exc_type in (ConnectionResetError, BrokenPipeError, OSError):
            return
        super().handle_error(request, client_address)


class FixtureHandler(http.server.BaseHTTPRequestHandler):
    def log_message(self, format: str, *args: Any) -> None:
        return

    def _send_html(self, body: str) -> None:
        raw = body.encode("utf-8")
        self.send_response(200)
        self.send_header("Content-Type", "text/html; charset=utf-8")
        self.send_header("Content-Length", str(len(raw)))
        self.send_header("Cache-Control", "no-store")
        self.end_headers()
        self.wfile.write(raw)

    def do_GET(self) -> None:
        if self.path == "/s1":
            self._send_html(S1_FORM_HTML)
        elif self.path == "/s2":
            self._send_html(S2_ANIMATED_HTML)
        elif self.path == "/s3":
            self._send_html(S3_SSE_HTML)
        elif self.path == "/events":
            self.send_response(200)
            self.send_header("Content-Type", "text/event-stream")
            self.send_header("Cache-Control", "no-cache")
            self.send_header("Connection", "keep-alive")
            self.end_headers()
            try:
                for i in range(1, 40):
                    self.wfile.write(f"data: ping-{i}\n\n".encode("utf-8"))
                    self.wfile.flush()
                    time.sleep(0.35)
            except (BrokenPipeError, ConnectionResetError, OSError):
                pass
        elif self.path == "/s4-start":
            self._send_html(S4_SLOW_NAV_START_HTML)
        elif self.path == "/s4-dest":
            time.sleep(1.8)
            self._send_html(S4_SLOW_NAV_DEST_HTML)
        elif self.path == "/s5":
            self._send_html(S5_COOKIE_MODAL_HTML)
        elif self.path == "/s6":
            self._send_html(S6_SCROLL_HTML)
        elif self.path == "/s7":
            self._send_html(S7_CANVAS_ZOOM_HTML)
        elif self.path == "/s8":
            self._send_html(S8_DRAG_HTML)
        elif self.path == "/s9":
            self._send_html(S9_DENSE_SAAS_HTML)
        elif self.path == "/s10":
            self._send_html(S10_LARGE_2K_HTML)
        else:
            self.send_response(404)
            self.end_headers()


# ---------------------------------------------------------------------------
# JSONL Browser Engine Client
# ---------------------------------------------------------------------------

class EngineClient:
    def __init__(self, binary: Path, cache_dir: Path) -> None:
        env = os.environ.copy()
        env["SELT_PREVIEW_CACHE_DIR"] = str(cache_dir)
        self.proc = subprocess.Popen(
            [str(binary)],
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            bufsize=1,
            env=env,
        )
        self._events: queue.Queue[dict[str, Any]] = queue.Queue()
        self._stop = threading.Event()
        self._req_seq = 0
        self._nav_seq = 0
        self.last_frame_dims: dict[str, tuple[int, int]] = {}
        self.backend_name = "unknown"
        self._reader = threading.Thread(target=self._read_loop, daemon=True)
        self._reader.start()
        self._stderr_lines: list[str] = []
        self.last_errors: list[str] = []
        self._verbose = False
        self._err_reader = threading.Thread(target=self._read_stderr, daemon=True)
        self._err_reader.start()

        ev = self._wait_for(lambda e: e.get("event") == "ready", timeout=15.0)
        if not ev:
            raise RuntimeError(
                f"Engine did not emit Ready event (stderr: {' | '.join(self._stderr_lines[-5:])})"
            )
        self.backend_name = str(ev.get("backend", "unknown"))

    def _read_loop(self) -> None:
        assert self.proc.stdout is not None
        for line in self.proc.stdout:
            line = line.strip()
            if not line:
                continue
            try:
                ev = json.loads(line)
            except json.JSONDecodeError:
                continue
            if ev.get("event") in ("frame", "frame_file"):
                pid = ev.get("preview_id", "")
                self.last_frame_dims[pid] = (int(ev.get("width", 0)), int(ev.get("height", 0)))
            elif ev.get("event") in ("error", "fault", "render_process_crashed"):
                msg = ev.get("line") or ev.get("message") or ev.get("status") or str(ev)
                self.last_errors.append(f"{ev.get('event')}: {msg}")
            if self._verbose and ev.get("event") not in ("frame", "frame_file", "loading_progress", "cursor_changed"):
                print(f"  [ev] {ev}", file=sys.stderr)
            self._events.put(ev)
        self._stop.set()

    def _read_stderr(self) -> None:
        assert self.proc.stderr is not None
        for line in self.proc.stderr:
            self._stderr_lines.append(line.strip())

    def send(self, cmd: dict[str, Any]) -> None:
        assert self.proc.stdin is not None
        self.proc.stdin.write(json.dumps(cmd) + "\n")
        self.proc.stdin.flush()

    def _wait_for(self, pred, timeout: float = 20.0) -> dict[str, Any] | None:
        deadline = time.monotonic() + timeout
        while time.monotonic() < deadline:
            rem = max(0.01, deadline - time.monotonic())
            try:
                ev = self._events.get(timeout=min(rem, 0.2))
            except queue.Empty:
                if self.proc.poll() is not None:
                    return None
                continue
            if pred(ev):
                return ev
        return None

    def create_session(self, preview_id: str, width: int = 1280, height: int = 800) -> None:
        self.send(
            {
                "cmd": "create_session",
                "preview_id": preview_id,
                "project_id": "bench",
                "viewport": "desktop",
                "private": True,
                "width": width,
                "height": height,
                "scale_millis": 1000,
            }
        )
        self._wait_for(
            lambda e: e.get("event") == "session_created" and e.get("preview_id") == preview_id,
            timeout=10.0,
        )

    def navigate(self, preview_id: str, url: str) -> float:
        self._nav_seq += 1
        seq = self._nav_seq
        self.last_errors.clear()
        t0 = time.perf_counter()
        self.send({"cmd": "navigate", "preview_id": preview_id, "url": url, "nav_seq": seq})
        ev = self._wait_for(
            lambda e: e.get("event") == "navigated"
            and e.get("preview_id") == preview_id
            and e.get("loading") is False
            and e.get("url", "").startswith(url),
            timeout=15.0,
        )
        if not ev:
            raise TimeoutError(
                f"Timed out navigating to {url} (errors={self.last_errors[-3:]} stderr={self._stderr_lines[-3:]})"
            )
        load_errs = [e for e in self.last_errors if "[load] ERR_" in e]
        if load_errs:
            raise RuntimeError(f"Page load failed for {url}: {load_errs[-1]}")
        # Wait briefly for initial paint on CEF.
        self._wait_for(
            lambda e: e.get("event") in ("frame", "frame_file") and e.get("preview_id") == preview_id,
            timeout=2.0,
        )
        return (time.perf_counter() - t0) * 1000.0

    def resize(self, preview_id: str, width: int, height: int) -> None:
        self.send(
            {
                "cmd": "resize",
                "preview_id": preview_id,
                "width": width,
                "height": height,
                "scale_millis": 1000,
            }
        )
        self._wait_for(
            lambda e: e.get("event") == "viewport_applied" and e.get("preview_id") == preview_id,
            timeout=3.0,
        )

    def set_zoom(self, preview_id: str, level_hundredths: int) -> None:
        self.send(
            {
                "cmd": "set_zoom",
                "preview_id": preview_id,
                "level_hundredths": level_hundredths,
            }
        )
        time.sleep(0.15)

    def dom_action(
        self,
        preview_id: str,
        action: dict[str, Any],
        timeout: float = 25.0,
        expected_origin: str | None = None,
    ) -> tuple[dict[str, Any], float]:
        self._req_seq += 1
        req_id = f"bench-{self._req_seq}"
        t0 = time.perf_counter()
        cmd: dict[str, Any] = {
            "cmd": "dom_action",
            "request_id": req_id,
            "preview_id": preview_id,
            "action": action,
        }
        if expected_origin is not None:
            cmd["expected_origin"] = expected_origin
        self.send(cmd)
        ev = self._wait_for(
            lambda e: e.get("event") == "dom_action_result" and e.get("request_id") == req_id,
            timeout=timeout,
        )
        elapsed_ms = (time.perf_counter() - t0) * 1000.0
        if not ev:
            return {"ok": False, "error": "timeout"}, elapsed_ms
        return ev, elapsed_ms

    def pointer_drag_fallback(self, preview_id: str, x0: int, y0: int, x1: int, y1: int, steps: int = 10) -> float:
        t0 = time.perf_counter()
        self.send({"cmd": "pointer", "preview_id": preview_id, "phase": "down", "x": x0, "y": y0, "clicks": 1, "button": "left"})
        for i in range(1, steps + 1):
            time.sleep(0.016)
            ix = round(x0 + (x1 - x0) * (i / steps))
            iy = round(y0 + (y1 - y0) * (i / steps))
            self.send({"cmd": "pointer", "preview_id": preview_id, "phase": "move", "x": ix, "y": iy, "clicks": 1, "button": "left"})
        time.sleep(0.016)
        self.send({"cmd": "pointer", "preview_id": preview_id, "phase": "up", "x": x1, "y": y1, "clicks": 1, "button": "left"})
        time.sleep(0.05)
        return (time.perf_counter() - t0) * 1000.0

    def pointer_click_fallback(self, preview_id: str, x: int, y: int) -> float:
        t0 = time.perf_counter()
        self.send({"cmd": "pointer_click", "preview_id": preview_id, "x": x, "y": y})
        time.sleep(0.08)
        return (time.perf_counter() - t0) * 1000.0

    def probe_capability(self, preview_id: str, action: dict[str, Any]) -> bool:
        """Probe whether the running engine understands a newer PreviewDomAction variant."""
        self._req_seq += 1
        req_id = f"probe-{self._req_seq}"
        self.send(
            {
                "cmd": "dom_action",
                "request_id": req_id,
                "preview_id": preview_id,
                "action": action,
            }
        )
        ev = self._wait_for(
            lambda e: (e.get("event") == "dom_action_result" and e.get("request_id") == req_id)
            or e.get("event") == "fault",
            timeout=2.0,
        )
        return bool(ev and ev.get("event") == "dom_action_result")

    def close(self) -> None:
        try:
            self.send({"cmd": "shutdown"})
            self.proc.wait(timeout=5)
        except Exception:
            self.proc.kill()


# ---------------------------------------------------------------------------
# Scenario runners
# ---------------------------------------------------------------------------

@dataclass
class ScenarioMetrics:
    name: str
    mode: str
    passed: bool
    engine_ms: float
    llm_turns: int
    modeled_e2e_ms: float
    text_bytes: int
    est_text_tokens: int
    est_vision_tokens: int
    detail: str


def payload_bytes(ev: dict[str, Any]) -> int:
    data = ev.get("data")
    if data is None:
        return 0
    return len(json.dumps(data, separators=(",", ":")).encode("utf-8"))


def run_s1_form(
    client: EngineClient,
    pid: str,
    base_url: str,
    supports_batch: bool,
    supports_intent: bool,
) -> ScenarioMetrics:
    client.navigate(pid, f"{base_url}/s1")
    text_bytes = 0
    if supports_batch and supports_intent:
        # Camino A: Zero-snapshot 1-turn semantic intent batch!
        batch, t_batch = client.dom_action(
            pid,
            {
                "action": "batch",
                "steps": [
                    {"action": "fill", "intent": {"role": "textbox", "name": "Email"}, "text": "ada@selt.dev"},
                    {"action": "fill", "intent": {"role": "textbox", "name": "Full Name"}, "text": "Ada Lovelace"},
                    {"action": "select_option", "intent": {"role": "combobox", "name": "Plan"}, "value": "pro"},
                    {"action": "click", "intent": {"role": "checkbox", "name": "Accept terms"}},
                    {"action": "click", "intent": {"role": "button", "name": "Create Account"}},
                ],
                "observe": "delta",
            },
        )
        text_bytes += payload_bytes(batch)
        engine_ms = t_batch
        llm_turns = 1
        mode = "intent_batch"
    elif supports_batch:
        # Phase 1: 1 snapshot turn + 1 batch turn (2 LLM turns).
        snap, t_snap = client.dom_action(pid, {"action": "snapshot", "interactive": True, "compact": True, "urls": False})
        text_bytes += payload_bytes(snap)
        batch, t_batch = client.dom_action(
            pid,
            {
                "action": "batch",
                "steps": [
                    {"action": "fill", "selector": "#email", "text": "ada@selt.dev"},
                    {"action": "fill", "selector": "#name", "text": "Ada Lovelace"},
                    {"action": "select_option", "selector": "#plan", "value": "pro"},
                    {"action": "click", "selector": "#agree"},
                    {"action": "click", "selector": "#submit-btn"},
                ],
                "observe": "delta",
            },
        )
        text_bytes += payload_bytes(batch)
        engine_ms = t_snap + t_batch
        llm_turns = 2
        mode = "batch"
    else:
        # Legacy: snapshot + 5 separate step calls + post-snapshot = 6 LLM turns.
        total_ms = 0.0
        for act in [
            {"action": "snapshot", "interactive": True, "compact": True, "urls": False},
            {"action": "fill", "selector": "#email", "text": "ada@selt.dev"},
            {"action": "fill", "selector": "#name", "text": "Ada Lovelace"},
            {"action": "select_option", "selector": "#plan", "value": "pro"},
            {"action": "click", "selector": "#agree"},
            {"action": "click", "selector": "#submit-btn"},
            {"action": "snapshot", "interactive": True, "compact": True, "urls": False},
        ]:
            res, dt = client.dom_action(pid, act)
            total_ms += dt
            text_bytes += payload_bytes(res)
        engine_ms = total_ms
        llm_turns = 7
        mode = "serial"

    check, _ = client.dom_action(pid, {"action": "get", "property": "text", "selector": "#result"})
    val = (check.get("data") or {}).get("value", "")
    err = check.get("error") or (client.last_errors[-1] if client.last_errors else "")
    passed = val == "SAVED:ada@selt.dev:Ada Lovelace:pro:true"
    return ScenarioMetrics(
        name="S1_form_5step",
        mode=mode,
        passed=passed,
        engine_ms=round(engine_ms, 1),
        llm_turns=llm_turns,
        modeled_e2e_ms=round(engine_ms + llm_turns * ESTIMATED_LLM_TURN_MS, 1),
        text_bytes=text_bytes,
        est_text_tokens=estimate_text_tokens(text_bytes),
        est_vision_tokens=0,
        detail=val if passed else f"val={val!r} err={err}",
    )


def run_s2_animated(
    client: EngineClient,
    pid: str,
    base_url: str,
    supports_batch: bool,
    supports_reactive: bool,
) -> ScenarioMetrics:
    client.navigate(pid, f"{base_url}/s2")
    text_bytes = 0
    if supports_batch and supports_reactive:
        res, dt = client.dom_action(
            pid,
            {
                "action": "batch",
                "steps": [
                    {"action": "click", "intent": {"role": "button", "name": "Open Panel"}},
                    {"action": "click", "intent": {"role": "button", "name": "Confirm Panel"}},
                ],
                "observe": "delta",
            },
        )
        text_bytes += payload_bytes(res)
        engine_ms = dt
        llm_turns = 1
        mode = "intent_batch"
    elif supports_batch:
        res, dt = client.dom_action(
            pid,
            {
                "action": "batch",
                "steps": [
                    {"action": "click", "selector": "#toggle-panel"},
                    {"action": "click", "selector": "#confirm-panel"},
                ],
                "observe": "delta",
            },
        )
        text_bytes += payload_bytes(res)
        engine_ms = dt
        llm_turns = 2
        mode = "batch"
    else:
        r1, dt1 = client.dom_action(pid, {"action": "click", "selector": "#toggle-panel"})
        r2, dt2 = client.dom_action(pid, {"action": "click", "selector": "#confirm-panel"})
        text_bytes += payload_bytes(r1) + payload_bytes(r2)
        engine_ms = dt1 + dt2
        llm_turns = 3
        mode = "serial"
    check, _ = client.dom_action(pid, {"action": "get", "property": "text", "selector": "#status"})
    val = (check.get("data") or {}).get("value", "")
    return ScenarioMetrics(
        name="S2_animated_60fps",
        mode=mode,
        passed=(val == "CONFIRMED"),
        engine_ms=round(engine_ms, 1),
        llm_turns=llm_turns,
        modeled_e2e_ms=round(engine_ms + llm_turns * ESTIMATED_LLM_TURN_MS, 1),
        text_bytes=text_bytes,
        est_text_tokens=estimate_text_tokens(text_bytes),
        est_vision_tokens=0,
        detail=val,
    )


def run_s3_sse(
    client: EngineClient,
    pid: str,
    base_url: str,
    supports_batch: bool,
    supports_reactive: bool,
) -> ScenarioMetrics:
    client.navigate(pid, f"{base_url}/s3")
    time.sleep(0.25)  # Let EventSource connect and start streaming.
    text_bytes = 0
    if supports_batch and supports_reactive:
        res, dt = client.dom_action(
            pid,
            {
                "action": "batch",
                "steps": [{"action": "click", "intent": {"role": "button", "name": "Deploy Now"}}],
                "observe": "delta",
            },
        )
        text_bytes += payload_bytes(res)
        engine_ms = dt
        llm_turns = 1
        mode = "intent_batch"
    elif supports_batch:
        res, dt = client.dom_action(
            pid,
            {
                "action": "batch",
                "steps": [{"action": "click", "selector": "#deploy-btn"}],
                "observe": "delta",
            },
        )
        text_bytes += payload_bytes(res)
        engine_ms = dt
        llm_turns = 2
        mode = "batch"
    else:
        res, dt = client.dom_action(pid, {"action": "click", "selector": "#deploy-btn"})
        text_bytes += payload_bytes(res)
        engine_ms = dt
        llm_turns = 2
        mode = "serial"
    check, _ = client.dom_action(pid, {"action": "get", "property": "text", "selector": "#deploy-status"})
    val = (check.get("data") or {}).get("value", "")
    return ScenarioMetrics(
        name="S3_sse_hmr_stream",
        mode=mode,
        passed=(val == "DEPLOYED"),
        engine_ms=round(engine_ms, 1),
        llm_turns=llm_turns,
        modeled_e2e_ms=round(engine_ms + llm_turns * ESTIMATED_LLM_TURN_MS, 1),
        text_bytes=text_bytes,
        est_text_tokens=estimate_text_tokens(text_bytes),
        est_vision_tokens=0,
        detail=val,
    )


def run_s4_slow_ssr(
    client: EngineClient,
    pid: str,
    base_url: str,
    supports_batch: bool,
    supports_reactive: bool,
) -> ScenarioMetrics:
    client.navigate(pid, f"{base_url}/s4-start")
    text_bytes = 0
    if supports_batch:
        step0 = (
            {"action": "click", "intent": {"role": "link", "name": "Go to Dashboard"}}
            if supports_reactive
            else {"action": "click", "selector": "#slow-link"}
        )
        res, dt = client.dom_action(
            pid,
            {
                "action": "batch",
                "steps": [
                    step0,
                    {"action": "fill", "selector": "#should-not-fill", "text": "WRONG"},
                ],
                "stop_on_navigation": True,
                "observe": "snapshot",
            },
        )
        text_bytes += payload_bytes(res)
        data = res.get("data") or {}
        aborted = data.get("abortReason") == "navigation"
        check, _ = client.dom_action(pid, {"action": "get", "property": "text", "selector": "#dest-marker"})
        arrived = (check.get("data") or {}).get("value", "") == "ARRIVED"
        passed = aborted and arrived
        detail = f"abortReason={data.get('abortReason')} arrived={arrived}"
        engine_ms = dt
        llm_turns = 1 if supports_reactive else 2
        mode = "intent_batch" if supports_reactive else "batch"
    else:
        res, dt = client.dom_action(pid, {"action": "click", "selector": "#slow-link"})
        text_bytes += payload_bytes(res)
        # Serial agent must explicitly wait for destination DOM after clicking a slow SSR link.
        wait_res, dt_wait = client.dom_action(
            pid, {"action": "wait", "selector": "#dest-marker", "timeout_ms": 5000}
        )
        text_bytes += payload_bytes(wait_res)
        snap_res, dt_snap = client.dom_action(
            pid, {"action": "snapshot", "interactive": True, "compact": True, "urls": False}
        )
        text_bytes += payload_bytes(snap_res)
        check, _ = client.dom_action(pid, {"action": "get", "property": "text", "selector": "#dest-marker"})
        arrived = (check.get("data") or {}).get("value", "") == "ARRIVED"
        passed = arrived
        detail = f"arrived={arrived}" if arrived else f"arrived=False err={check.get('error') or wait_res.get('error')}"
        engine_ms = dt + dt_wait + dt_snap
        llm_turns = 4
        mode = "serial"
    return ScenarioMetrics(
        name="S4_slow_ssr_nav_1800ms",
        mode=mode,
        passed=passed,
        engine_ms=round(engine_ms, 1),
        llm_turns=llm_turns,
        modeled_e2e_ms=round(engine_ms + llm_turns * ESTIMATED_LLM_TURN_MS, 1),
        text_bytes=text_bytes,
        est_text_tokens=estimate_text_tokens(text_bytes),
        est_vision_tokens=0,
        detail=detail,
    )


def run_s5_cookie_modal(
    client: EngineClient,
    pid: str,
    base_url: str,
    supports_batch: bool,
    supports_reactive: bool,
) -> ScenarioMetrics:
    client.navigate(pid, f"{base_url}/s5")
    text_bytes = 0
    vis_tokens = estimate_vision_tokens(1280, 800)
    if supports_batch and supports_reactive:
        # Camino A: single reactive micro-program with `if_present` + `foveated` observe!
        res, dt = client.dom_action(
            pid,
            {
                "action": "batch",
                "steps": [
                    {
                        "action": "if_present",
                        "selector": "#cookie-banner",
                        "then": [{"action": "click", "selector": "#accept-cookies"}],
                    },
                    {"action": "click", "selector": "#open-modal"},
                    {"action": "fill", "selector": "#confirm-input", "text": "DELETE"},
                    {"action": "click", "selector": "#modal-confirm"},
                ],
                "observe": "foveated",
            },
        )
        text_bytes += payload_bytes(res)
        data = res.get("data") or {}
        foveated = data.get("foveatedCrop") or data.get("changedBbox")
        if isinstance(foveated, dict) and foveated.get("width", 0) > 0 and foveated.get("height", 0) > 0:
            vis_tokens = estimate_vision_tokens(int(foveated["width"]), int(foveated["height"]))
        engine_ms = dt
        llm_turns = 1
        mode = "reactive"
    elif supports_batch:
        snap, t0 = client.dom_action(pid, {"action": "snapshot", "interactive": True, "compact": True, "urls": False})
        text_bytes += payload_bytes(snap)
        b1, t1 = client.dom_action(
            pid,
            {
                "action": "batch",
                "steps": [
                    {"action": "click", "selector": "#accept-cookies"},
                    {"action": "click", "selector": "#open-modal"},
                ],
                "observe": "delta",
            },
        )
        text_bytes += payload_bytes(b1)
        b2, t2 = client.dom_action(
            pid,
            {
                "action": "batch",
                "steps": [
                    {"action": "fill", "selector": "#confirm-input", "text": "DELETE"},
                    {"action": "click", "selector": "#modal-confirm"},
                ],
                "observe": "delta",
            },
        )
        text_bytes += payload_bytes(b2)
        engine_ms = t0 + t1 + t2
        llm_turns = 3
        mode = "batch"
    else:
        total_ms = 0.0
        for act in [
            {"action": "snapshot", "interactive": True, "compact": True, "urls": False},
            {"action": "click", "selector": "#accept-cookies"},
            {"action": "click", "selector": "#open-modal"},
            {"action": "snapshot", "interactive": True, "compact": True, "urls": False},
            {"action": "fill", "selector": "#confirm-input", "text": "DELETE"},
            {"action": "click", "selector": "#modal-confirm"},
        ]:
            res, dt = client.dom_action(pid, act)
            total_ms += dt
            text_bytes += payload_bytes(res)
        engine_ms = total_ms
        llm_turns = 6
        mode = "serial"
    check, _ = client.dom_action(pid, {"action": "get", "property": "text", "selector": "#modal-result"})
    val = (check.get("data") or {}).get("value", "")
    return ScenarioMetrics(
        name="S5_cookie_and_modal",
        mode=mode,
        passed=(val == "DELETED:DELETE"),
        engine_ms=round(engine_ms, 1),
        llm_turns=llm_turns,
        modeled_e2e_ms=round(engine_ms + llm_turns * ESTIMATED_LLM_TURN_MS, 1),
        text_bytes=text_bytes,
        est_text_tokens=estimate_text_tokens(text_bytes),
        est_vision_tokens=vis_tokens,
        detail=val,
    )


def run_s6_long_scroll(
    client: EngineClient, pid: str, base_url: str, supports_reactive: bool
) -> ScenarioMetrics:
    client.navigate(pid, f"{base_url}/s6")
    if supports_reactive:
        res, dt = client.dom_action(
            pid,
            {
                "action": "batch",
                "steps": [
                    {
                        "action": "scroll_until",
                        "intent": {"role": "button", "name": "Confirm Billing"},
                        "direction": "down",
                        "amount": 700,
                        "max_scrolls": 8,
                    },
                    {"action": "click", "intent": {"role": "button", "name": "Confirm Billing"}},
                ],
                "observe": "delta",
            },
        )
        text_bytes = payload_bytes(res)
        check, _ = client.dom_action(pid, {"action": "get", "property": "text", "selector": "#billing-status"})
        val = (check.get("data") or {}).get("value", "")
        return ScenarioMetrics(
            name="S6_virtual_scroll_list",
            mode="scroll_until",
            passed=(val == "BILLING_OK"),
            engine_ms=round(dt, 1),
            llm_turns=1,
            modeled_e2e_ms=round(dt + ESTIMATED_LLM_TURN_MS, 1),
            text_bytes=text_bytes,
            est_text_tokens=estimate_text_tokens(text_bytes),
            est_vision_tokens=0,
            detail=f"{val} (1 turn)",
        )
    total_ms = 0.0
    text_bytes = 0
    turns = 0
    # Simulate agent scrolling down in viewport increments until CTA is clicked.
    for _ in range(7):
        turns += 1
        res, dt = client.dom_action(pid, {"action": "scroll", "direction": "down", "amount": 700})
        total_ms += dt
        text_bytes += payload_bytes(res)
        snap, dt2 = client.dom_action(pid, {"action": "snapshot", "interactive": True, "compact": True, "urls": False})
        total_ms += dt2
        text_bytes += payload_bytes(snap)
        snap_text = (snap.get("data") or {}).get("snapshot", "")
        if "Confirm Billing" in snap_text:
            break
    turns += 1
    click_res, dt3 = client.dom_action(pid, {"action": "click", "selector": "#billing-cta"})
    total_ms += dt3
    text_bytes += payload_bytes(click_res)
    check, _ = client.dom_action(pid, {"action": "get", "property": "text", "selector": "#billing-status"})
    val = (check.get("data") or {}).get("value", "")
    return ScenarioMetrics(
        name="S6_virtual_scroll_list",
        mode="scroll_loop",
        passed=(val == "BILLING_OK"),
        engine_ms=round(total_ms, 1),
        llm_turns=turns,
        modeled_e2e_ms=round(total_ms + turns * ESTIMATED_LLM_TURN_MS, 1),
        text_bytes=text_bytes,
        est_text_tokens=estimate_text_tokens(text_bytes),
        est_vision_tokens=0,
        detail=f"{val} ({turns} turns)",
    )


def run_s7_canvas_zoom(
    client: EngineClient,
    pid: str,
    base_url: str,
    supports_click_at: bool,
    supports_reactive: bool,
) -> ScenarioMetrics:
    client.navigate(pid, f"{base_url}/s7")
    # Set zoom to ~150% (1.2 ^ 2.22 = 1.499x).
    # The canvas target center is CSS (260, 170) -> post-zoom viewport DIPs (390, 255).
    client.set_zoom(pid, 222)
    screenshot_x, screenshot_y = 390, 255
    text_bytes = 0
    vis_tokens = estimate_vision_tokens(1280, 800)
    if supports_click_at and supports_reactive:
        # Turn 1 (modeled): initial screenshot to see canvas target.
        # Turn 2: click_at inside foveated batch so verification returns only the changed canvas box!
        res, dt = client.dom_action(
            pid,
            {
                "action": "batch",
                "steps": [
                    {"action": "click", "x": screenshot_x, "y": screenshot_y, "button": "left", "clicks": 1},
                ],
                "observe": "foveated",
            },
        )
        text_bytes += payload_bytes(res)
        data = res.get("data") or {}
        foveated = data.get("foveatedCrop") or data.get("changedBbox")
        if isinstance(foveated, dict) and foveated.get("width", 0) > 0 and foveated.get("height", 0) > 0:
            vis_tokens = estimate_vision_tokens(int(foveated["width"]), int(foveated["height"]))
        mode = "foveated_xy"
    elif supports_click_at:
        res, dt = client.dom_action(
            pid,
            {"action": "click_at", "x": screenshot_x, "y": screenshot_y, "button": "left", "clicks": 1},
        )
        text_bytes += payload_bytes(res)
        mode = "click_at"
    else:
        dt = client.pointer_click_fallback(pid, screenshot_x, screenshot_y)
        mode = "pointer_click"
    check, _ = client.dom_action(pid, {"action": "get", "property": "text", "selector": "#canvas-state"})
    val = (check.get("data") or {}).get("value", "")
    client.set_zoom(pid, 0)
    return ScenarioMetrics(
        name="S7_canvas_zoom_150",
        mode=mode,
        passed=(val == "HITS:1"),
        engine_ms=round(dt, 1),
        llm_turns=2,
        modeled_e2e_ms=round(dt + 2 * ESTIMATED_LLM_TURN_MS, 1),
        text_bytes=text_bytes,
        est_text_tokens=estimate_text_tokens(text_bytes),
        est_vision_tokens=vis_tokens,
        detail=f"{val} (vis={vis_tokens}tok)",
    )


def run_s8_drag(
    client: EngineClient,
    pid: str,
    base_url: str,
    supports_drag: bool,
    supports_reactive: bool,
) -> ScenarioMetrics:
    client.navigate(pid, f"{base_url}/s8")
    # Track starts at (40, 40), width 400. Knob starts at left=20 (center x=76, y=52).
    # Drag to ~85% (x=380, y=52).
    text_bytes = 0
    vis_tokens = estimate_vision_tokens(1280, 800)
    if supports_drag and supports_reactive:
        res, dt = client.dom_action(
            pid,
            {
                "action": "batch",
                "steps": [
                    {"action": "drag", "from_x": 76, "from_y": 52, "to_x": 380, "to_y": 52, "steps": 10},
                ],
                "observe": "foveated",
            },
        )
        text_bytes += payload_bytes(res)
        data = res.get("data") or {}
        foveated = data.get("foveatedCrop") or data.get("changedBbox")
        if isinstance(foveated, dict) and foveated.get("width", 0) > 0 and foveated.get("height", 0) > 0:
            vis_tokens = estimate_vision_tokens(int(foveated["width"]), int(foveated["height"]))
        mode = "foveated_drag"
        llm_turns = 1
    elif supports_drag:
        res, dt = client.dom_action(
            pid,
            {"action": "drag", "from_x": 76, "from_y": 52, "to_x": 380, "to_y": 52, "steps": 10},
        )
        text_bytes += payload_bytes(res)
        mode = "dom_drag"
        llm_turns = 2
    else:
        dt = client.pointer_drag_fallback(pid, 76, 52, 380, 52, steps=10)
        mode = "pointer_drag"
        llm_turns = 2
    check, _ = client.dom_action(pid, {"action": "get", "property": "text", "selector": "#slider-val"})
    val = (check.get("data") or {}).get("value", "")
    pct = 0
    if val.startswith("VALUE:"):
        try:
            pct = int(val.split(":", 1)[1])
        except ValueError:
            pct = 0
    passed = pct >= 75
    return ScenarioMetrics(
        name="S8_drag_slider",
        mode=mode,
        passed=passed,
        engine_ms=round(dt, 1),
        llm_turns=llm_turns,
        modeled_e2e_ms=round(dt + llm_turns * ESTIMATED_LLM_TURN_MS, 1),
        text_bytes=text_bytes,
        est_text_tokens=estimate_text_tokens(text_bytes),
        est_vision_tokens=vis_tokens,
        detail=f"{val} (vis={vis_tokens}tok)",
    )


def run_s9_dense_saas(
    client: EngineClient,
    pid: str,
    base_url: str,
    supports_batch: bool,
    supports_intent: bool,
) -> ScenarioMetrics:
    client.navigate(pid, f"{base_url}/s9")
    text_bytes = 0
    if supports_batch and supports_intent:
        # Camino A: Zero-snapshot 1-turn intent batch on 94-row dense SaaS table!
        b, t1 = client.dom_action(
            pid,
            {
                "action": "batch",
                "steps": [
                    {"action": "fill", "intent": {"role": "textbox", "name": "Filter issues"}, "text": "shard #42"},
                    {"action": "click", "intent": {"role": "button", "name": "Assign #42"}},
                ],
                "observe": "delta",
            },
        )
        text_bytes += payload_bytes(b)
        engine_ms = t1
        llm_turns = 1
        mode = "intent_batch"
        batch_bytes = payload_bytes(b)
    elif supports_batch:
        snap, t0 = client.dom_action(pid, {"action": "snapshot", "interactive": True, "compact": True, "urls": False})
        text_bytes += payload_bytes(snap)
        b, t1 = client.dom_action(
            pid,
            {
                "action": "batch",
                "steps": [
                    {"action": "fill", "selector": "#search-issues", "text": "shard #42"},
                    {"action": "click", "selector": "#assign-42"},
                ],
                "observe": "delta",
            },
        )
        text_bytes += payload_bytes(b)
        engine_ms = t0 + t1
        llm_turns = 2
        mode = "batch"
        batch_bytes = payload_bytes(b)
    else:
        total_ms = 0.0
        for act in [
            {"action": "snapshot", "interactive": True, "compact": True, "urls": False},
            {"action": "fill", "selector": "#search-issues", "text": "shard #42"},
            {"action": "click", "selector": "#assign-42"},
            {"action": "snapshot", "interactive": True, "compact": True, "urls": False},
        ]:
            res, dt = client.dom_action(pid, act)
            total_ms += dt
            text_bytes += payload_bytes(res)
        engine_ms = total_ms
        llm_turns = 4
        mode = "serial"
        batch_bytes = 0

    check, _ = client.dom_action(pid, {"action": "get", "property": "text", "selector": "#s9-out"})
    val = (check.get("data") or {}).get("value", "")
    # Also enforce that batch payload stays well under 32 KiB agent truncation cap.
    under_cap = batch_bytes < 32 * 1024
    passed = (val == "ASSIGNED:42") and under_cap
    detail = f"{val} ({text_bytes}B)" if under_cap else f"{val} OVER_32K_CAP({batch_bytes}B)"
    return ScenarioMetrics(
        name="S9_dense_saas_100",
        mode=mode,
        passed=passed,
        engine_ms=round(engine_ms, 1),
        llm_turns=llm_turns,
        modeled_e2e_ms=round(engine_ms + llm_turns * ESTIMATED_LLM_TURN_MS, 1),
        text_bytes=text_bytes,
        est_text_tokens=estimate_text_tokens(text_bytes),
        est_vision_tokens=0,
        detail=detail,
    )


def run_s10_large_2k(
    client: EngineClient,
    pid: str,
    base_url: str,
    supports_batch: bool,
    supports_reactive: bool,
) -> ScenarioMetrics:
    client.resize(pid, 2560, 1440)
    client.navigate(pid, f"{base_url}/s10")
    text_bytes = 0
    vis_tokens = estimate_vision_tokens(2560, 1440)
    if supports_batch:
        res, dt = client.dom_action(
            pid,
            {
                "action": "batch",
                "steps": [
                    {"action": "click", "selector": "#open-alerts"},
                    {"action": "click", "selector": "#ack-alert"},
                ],
                "observe": "foveated" if supports_reactive else "delta",
            },
        )
        text_bytes += payload_bytes(res)
        data = res.get("data") or {}
        # If engine emits foveated crop (Camino A), score vision tokens by the cropped area!
        foveated = data.get("foveatedCrop") or data.get("changedBbox")
        if isinstance(foveated, dict) and foveated.get("width", 0) > 0 and foveated.get("height", 0) > 0:
            vis_tokens = estimate_vision_tokens(int(foveated["width"]), int(foveated["height"]))
        engine_ms = dt
        llm_turns = 1 if supports_reactive else 2
        mode = "foveated" if supports_reactive else "batch"
    else:
        r1, dt1 = client.dom_action(pid, {"action": "click", "selector": "#open-alerts"})
        r2, dt2 = client.dom_action(pid, {"action": "click", "selector": "#ack-alert"})
        text_bytes += payload_bytes(r1) + payload_bytes(r2)
        engine_ms = dt1 + dt2
        llm_turns = 3
        mode = "serial"
    check, _ = client.dom_action(pid, {"action": "get", "property": "text", "selector": "#alert-state"})
    val = (check.get("data") or {}).get("value", "")
    client.resize(pid, 1280, 800)
    return ScenarioMetrics(
        name="S10_large_viewport_2k",
        mode=mode,
        passed=(val == "ACKED"),
        engine_ms=round(engine_ms, 1),
        llm_turns=llm_turns,
        modeled_e2e_ms=round(engine_ms + llm_turns * ESTIMATED_LLM_TURN_MS, 1),
        text_bytes=text_bytes,
        est_text_tokens=estimate_text_tokens(text_bytes),
        est_vision_tokens=vis_tokens,
        detail=f"{val} (2560x1440 vis={vis_tokens}tok)",
    )


def print_report(report: dict[str, Any]) -> None:
    print(f"\n=== Selt Web Computer Use Benchmark: {report['label']} ({report['backend']}) ===")
    print(f"Engine: {report['engine']}")
    print(f"Capabilities: {report['capabilities']}\n")
    hdr = f"{'Scenario':<24} {'Mode':<13} {'Pass':<5} {'Engine(ms)':>10} {'Turns':>6} {'E2E(ms)':>10} {'TxtTok':>7} {'VisTok':>7}  Detail"
    print(hdr)
    print("-" * len(hdr))
    for s in report["scenarios"]:
        ok = "PASS" if s["passed"] else "FAIL"
        print(
            f"{s['name']:<24} {s['mode']:<13} {ok:<5} {s['engine_ms']:>10.1f} {s['llm_turns']:>6} "
            f"{s['modeled_e2e_ms']:>10.1f} {s['est_text_tokens']:>7} {s['est_vision_tokens']:>7}  {s['detail']}"
        )
    tot = report["totals"]
    print("-" * len(hdr))
    print(
        f"{'TOTAL':<24} {'':<13} {tot['passed']}/{tot['total']:<3} {tot['engine_ms']:>10.1f} "
        f"{tot['llm_turns']:>6} {tot['modeled_e2e_ms']:>10.1f} {tot['est_text_tokens']:>7} {tot['est_vision_tokens']:>7}\n"
    )


def compare_reports(base_path: Path, cand_path: Path) -> None:
    base = json.loads(base_path.read_text())
    cand = json.loads(cand_path.read_text())
    b_map = {s["name"]: s for s in base["scenarios"]}
    c_map = {s["name"]: s for s in cand["scenarios"]}
    print(f"\n=== Comparison: {base['label']} -> {cand['label']} ===\n")
    hdr = f"{'Scenario':<24} {'Pass':<11} {'Engine(ms)':>20} {'Turns':>12} {'E2E(ms)':>20} {'Tokens':>18}"
    print(hdr)
    print("-" * len(hdr))
    for name in b_map:
        b = b_map[name]
        c = c_map.get(name)
        if not c:
            continue
        p_str = f"{'OK' if b['passed'] else 'FAIL'}->{'OK' if c['passed'] else 'FAIL'}"
        b_tok = b["est_text_tokens"] + b["est_vision_tokens"]
        c_tok = c["est_text_tokens"] + c["est_vision_tokens"]
        print(
            f"{name:<24} {p_str:<11} {b['engine_ms']:>7.0f}->{c['engine_ms']:>7.0f}ms "
            f"{b['llm_turns']:>4}->{c['llm_turns']:<4}   "
            f"{b['modeled_e2e_ms']:>7.0f}->{c['modeled_e2e_ms']:>7.0f}ms "
            f"{b_tok:>6}->{c_tok:>6}"
        )
    bt, ct = base["totals"], cand["totals"]
    b_all_tok = bt["est_text_tokens"] + bt["est_vision_tokens"]
    c_all_tok = ct["est_text_tokens"] + ct["est_vision_tokens"]
    e2e_gain = ((bt["modeled_e2e_ms"] - ct["modeled_e2e_ms"]) / max(1.0, bt["modeled_e2e_ms"])) * 100.0
    tok_gain = ((b_all_tok - c_all_tok) / max(1, b_all_tok)) * 100.0
    print("-" * len(hdr))
    print(
        f"TOTAL: Pass {bt['passed']}/{bt['total']} -> {ct['passed']}/{ct['total']} | "
        f"Engine {bt['engine_ms']:.0f}ms -> {ct['engine_ms']:.0f}ms | "
        f"Turns {bt['llm_turns']} -> {ct['llm_turns']} | "
        f"E2E {bt['modeled_e2e_ms']:.0f}ms -> {ct['modeled_e2e_ms']:.0f}ms ({e2e_gain:+.1f}%) | "
        f"Tokens {b_all_tok} -> {c_all_tok} ({tok_gain:+.1f}%)\n"
    )


def resolve_engine(explicit: str | None) -> Path:
    if explicit:
        p = Path(explicit)
        if not p.exists():
            raise FileNotFoundError(f"Engine binary not found: {p}")
        return p
    for cand in DEFAULT_ENGINE_PATHS:
        p = Path(cand)
        if p.exists():
            return p
    raise FileNotFoundError(
        "No selt-browser-engine binary found. Pass --engine <path>."
    )


def main() -> int:
    ap = argparse.ArgumentParser(description="Selt Web Computer Use benchmark suite")
    ap.add_argument("--engine", help="Path to selt-browser-engine binary")
    ap.add_argument("--label", default="baseline", help="Label for this benchmark run")
    ap.add_argument("--out", help="Write JSON report to this path")
    ap.add_argument("--verbose", action="store_true", help="Log engine events to stderr")
    ap.add_argument("--compare", nargs=2, metavar=("BASE", "CAND"), help="Compare two JSON reports")
    args = ap.parse_args()

    if args.compare:
        compare_reports(Path(args.compare[0]), Path(args.compare[1]))
        return 0

    engine_bin = resolve_engine(args.engine)
    srv = ThreadedHTTPServer(("127.0.0.1", 0), FixtureHandler)
    port = srv.server_address[1]
    base_url = f"http://127.0.0.1:{port}"
    srv_thread = threading.Thread(target=srv.serve_forever, daemon=True)
    srv_thread.start()

    cache_dir = Path(tempfile.mkdtemp(prefix="selt-bench-cef-"))
    pid = "bench-1"
    client = EngineClient(engine_bin, cache_dir)
    client._verbose = args.verbose
    try:
        client.create_session(pid)
        client.navigate(pid, f"{base_url}/s1")
        supports_batch = client.probe_capability(
            pid, {"action": "batch", "steps": [{"action": "wait", "ms": 1}], "observe": "none"}
        )
        supports_click_at = client.probe_capability(
            pid, {"action": "click_at", "x": 1, "y": 1, "button": "left", "clicks": 1}
        )
        supports_drag = client.probe_capability(
            pid, {"action": "drag", "from_x": 1, "from_y": 1, "to_x": 2, "to_y": 2, "steps": 2}
        )
        supports_reactive = supports_batch and client.probe_capability(
            pid,
            {
                "action": "batch",
                "steps": [{"action": "assert", "selector": "#email"}],
                "observe": "foveated",
            },
        )
        capabilities = {
            "batch": supports_batch,
            "click_at": supports_click_at,
            "drag": supports_drag,
            "reactive_foveated": supports_reactive,
        }

        scenarios = [
            run_s1_form(client, pid, base_url, supports_batch, supports_reactive),
            run_s2_animated(client, pid, base_url, supports_batch, supports_reactive),
            run_s3_sse(client, pid, base_url, supports_batch, supports_reactive),
            run_s4_slow_ssr(client, pid, base_url, supports_batch, supports_reactive),
            run_s5_cookie_modal(client, pid, base_url, supports_batch, supports_reactive),
            run_s6_long_scroll(client, pid, base_url, supports_reactive),
            run_s7_canvas_zoom(client, pid, base_url, supports_click_at, supports_reactive),
            run_s8_drag(client, pid, base_url, supports_drag, supports_reactive),
            run_s9_dense_saas(client, pid, base_url, supports_batch, supports_reactive),
            run_s10_large_2k(client, pid, base_url, supports_batch, supports_reactive),
        ]
    finally:
        client.close()
        srv.shutdown()
        subprocess.run(["rm", "-rf", str(cache_dir)], check=False)

    totals = {
        "passed": sum(1 for s in scenarios if s.passed),
        "total": len(scenarios),
        "engine_ms": round(sum(s.engine_ms for s in scenarios), 1),
        "llm_turns": sum(s.llm_turns for s in scenarios),
        "modeled_e2e_ms": round(sum(s.modeled_e2e_ms for s in scenarios), 1),
        "text_bytes": sum(s.text_bytes for s in scenarios),
        "est_text_tokens": sum(s.est_text_tokens for s in scenarios),
        "est_vision_tokens": sum(s.est_vision_tokens for s in scenarios),
    }
    report = {
        "label": args.label,
        "engine": str(engine_bin),
        "backend": client.backend_name,
        "capabilities": capabilities,
        "scenarios": [asdict(s) for s in scenarios],
        "totals": totals,
    }
    print_report(report)
    if args.out:
        Path(args.out).write_text(json.dumps(report, indent=2) + "\n")
        print(f"Saved report to {args.out}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
