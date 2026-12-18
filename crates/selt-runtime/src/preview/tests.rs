//! Integration tests for WebPreviewManager + real `selt-browser-engine` sidecar.

use std::io::{Cursor, Read, Write};
use std::net::TcpListener;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use selt_shared::web_preview::{
    HandoffDecision, PreviewAgentRequest, PreviewGetProperty, PreviewLogKind, ScreenshotFormat,
    WebPreviewRect, WebPreviewViewport,
};

use super::manager::WebPreviewManager;

fn temp_dir(name: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "selt-preview-rt-{name}-{}-{}",
        std::process::id(),
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

struct TestHttpServer {
    port: u16,
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl Drop for TestHttpServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

fn spawn_test_http_server() -> TestHttpServer {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let port = listener.local_addr().unwrap().port();
    let stop = Arc::new(AtomicBool::new(false));
    let stop_flag = Arc::clone(&stop);
    let handle = thread::spawn(move || {
        while !stop_flag.load(Ordering::Relaxed) {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    let _ = stream.set_nonblocking(false);
                    let mut buf = [0u8; 4096];
                    let n = stream.read(&mut buf).unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let first_line = req.lines().next().unwrap_or("");

                    if first_line.starts_with("GET /set-cookie") {
                        let body = "<html><head><title>Project A</title></head><body><h1>Session Set</h1></body></html>";
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nSet-Cookie: auth=secretA; Path=/\r\nContent-Length: {}\r\n\r\n{body}",
                            body.len()
                        );
                        let _ = stream.write_all(resp.as_bytes());
                    } else if first_line.starts_with("GET /whoami") {
                        let body = if req.contains("auth=secretA") {
                            "<html><head><title>Authed</title></head><body><h1 id=\"who\">Authed</h1></body></html>"
                        } else {
                            "<html><head><title>Guest</title></head><body><h1 id=\"who\">Guest</h1></body></html>"
                        };
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}",
                            body.len()
                        );
                        let _ = stream.write_all(resp.as_bytes());
                    } else if first_line.starts_with("GET /redirect-ssrf") {
                        let resp = "HTTP/1.1 302 Found\r\nLocation: http://169.254.169.254/latest\r\nContent-Length: 0\r\n\r\n";
                        let _ = stream.write_all(resp.as_bytes());
                    } else if first_line.starts_with("GET /form") {
                        let body = "<html><head><meta charset=\"utf-8\"><title>Form</title></head><body style=\"margin:0\">\
                            <form id=\"f\" onsubmit=\"event.preventDefault();document.getElementById('sub').textContent=document.getElementById('inp').value;\">\
                            <input id=\"inp\" type=\"text\" style=\"position:fixed;left:20px;top:20px;width:300px;height:40px\" />\
                            </form>\
                            <div id=\"sub\">none</div>\
                            </body></html>";
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\n\r\n{body}",
                            body.len()
                        );
                        let _ = stream.write_all(resp.as_bytes());
                    } else if first_line.starts_with("GET /interactive") {
                        let body = "<html><head><title>Interactive</title></head><body style=\"margin:0\">\
                            <button id=\"btn\" style=\"position:fixed;left:20px;top:20px;width:200px;height:60px\" onclick=\"document.getElementById('out').textContent='clicked'\">Click</button>\
                            <div id=\"out\">idle</div><div id=\"sc\">0</div>\
                            <div style=\"height:3000px\"></div>\
                            <script>window.addEventListener('scroll',function(){document.getElementById('sc').textContent=String(Math.round(window.scrollY));});</script>\
                            </body></html>";
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\n\r\n{body}",
                            body.len()
                        );
                        let _ = stream.write_all(resp.as_bytes());
                    } else if first_line.starts_with("GET /next") {
                        let body = "<html><head><title>Next Page</title></head><body><h1>Arrived Next</h1></body></html>";
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}",
                            body.len()
                        );
                        let _ = stream.write_all(resp.as_bytes());
                    } else {
                        let body = "<html><head><title>Selt Demo App</title></head><body>\
                            <h1>Welcome</h1>\
                            <button id=\"save-btn\" onclick=\"console.log('clicked save')\">Save item</button>\
                            <input id=\"name-input\" placeholder=\"Enter name\"/>\
                            <a id=\"next-link\" href=\"/next\">Go next</a>\
                            <script>console.log('boot ok'); console.error('minor console issue');</script>\
                            </body></html>";
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}",
                            body.len()
                        );
                        let _ = stream.write_all(resp.as_bytes());
                    }
                }
                Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(10));
                }
                Err(_) => break,
            }
        }
    });
    TestHttpServer {
        port,
        stop,
        handle: Some(handle),
    }
}

#[test]
fn sidecar_is_lazy_and_shuts_down_when_last_preview_closes() {
    let dir = temp_dir("lazy");
    let mut mgr = WebPreviewManager::new(Some(dir.clone()));
    assert!(!mgr.is_sidecar_running());

    let srv = spawn_test_http_server();
    let resp = mgr.handle_agent_request(PreviewAgentRequest::Open {
        url: format!("http://127.0.0.1:{}/", srv.port),
        preview_id: None,
        project_id: Some("proj-1".into()),
        clear_errors: false,
        new_tab: false,
    });
    assert!(resp.ok, "open failed: {:?}", resp.error);
    assert!(mgr.is_sidecar_running());

    let id = resp.preview_id.unwrap();
    let closed = mgr.handle_agent_request(PreviewAgentRequest::Close {
        preview_id: Some(id),
        all: false,
    });
    assert!(closed.ok);
    assert_eq!(
        closed.data.as_ref().unwrap()["openTabs"]
            .as_array()
            .unwrap()
            .len(),
        0
    );
    assert!(!mgr.is_sidecar_running());

    drop(srv);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn isolates_sessions_captures_logs_and_screenshots() {
    let dir = temp_dir("e2e");
    let srv = spawn_test_http_server();
    let port = srv.port;
    let mut mgr = WebPreviewManager::new(Some(dir.clone()));

    // 1. Open app on project A.
    let open_resp = mgr.handle_agent_request(PreviewAgentRequest::Open {
        url: format!("http://127.0.0.1:{port}/"),
        preview_id: None,
        project_id: Some("proj-a".into()),
        clear_errors: false,
        new_tab: false,
    });
    assert!(open_resp.ok, "open failed: {:?}", open_resp.error);
    let preview_a = open_resp.preview_id.unwrap();

    // 2. Verify bounded console, network, and error logs were captured.
    let logs = mgr.handle_agent_request(PreviewAgentRequest::Logs {
        kind: PreviewLogKind::All,
        clear: false,
        preview_id: Some(preview_a.clone()),
    });
    assert!(logs.ok);
    let data = logs.data.unwrap();
    assert!(
        !data["console"].as_array().unwrap().is_empty(),
        "expected console logs in {data}"
    );
    assert!(
        !data["network"].as_array().unwrap().is_empty(),
        "expected network logs in {data}"
    );
    assert!(
        !data["errors"].as_array().unwrap().is_empty(),
        "expected errors in {data}"
    );

    // 3. Level 2 DOM actions + paste-chord guard.
    let snap = mgr.handle_agent_request(PreviewAgentRequest::Snapshot {
        interactive: true,
        compact: true,
        urls: false,
        selector: None,
        preview_id: Some(preview_a.clone()),
    });
    assert!(snap.ok);
    assert!(
        snap.data.unwrap()["snapshot"]
            .as_str()
            .unwrap()
            .contains("Save item")
    );

    let paste = mgr.handle_agent_request(PreviewAgentRequest::Press {
        key: "Cmd+V".into(),
        selector: Some("#name-input".into()),
        preview_id: Some(preview_a.clone()),
    });
    assert!(!paste.ok);

    let filled = mgr.handle_agent_request(PreviewAgentRequest::Fill {
        selector: "#name-input".into(),
        text: "Selt User".into(),
        preview_id: Some(preview_a.clone()),
    });
    assert!(filled.ok);

    let got = mgr.handle_agent_request(PreviewAgentRequest::Get {
        property: PreviewGetProperty::Value,
        selector: Some("#name-input".into()),
        preview_id: Some(preview_a.clone()),
    });
    assert_eq!(got.data.unwrap()["value"], "Selt User");

    // 3b. Click link -> Back -> Forward settlement stays deterministic even with console.error on /.
    let clicked = mgr.handle_agent_request(PreviewAgentRequest::Click {
        selector: "#next-link".into(),
        preview_id: Some(preview_a.clone()),
    });
    assert!(clicked.ok);
    let back = mgr.handle_agent_request(PreviewAgentRequest::Back {
        preview_id: Some(preview_a.clone()),
    });
    assert!(back.ok);
    assert_eq!(back.data.unwrap()["title"], "Selt Demo App");
    let fwd = mgr.handle_agent_request(PreviewAgentRequest::Forward {
        preview_id: Some(preview_a.clone()),
    });
    assert!(fwd.ok);
    assert_eq!(fwd.data.unwrap()["title"], "Next Page");

    // 4. Screenshots in PNG and JPEG + exact region bounds & viewport resize.
    let png_shot = mgr.handle_agent_request(PreviewAgentRequest::Screenshot {
        selector: None,
        rect: Some(WebPreviewRect {
            x: 10,
            y: 10,
            width: 320,
            height: 200,
        }),
        format: Some(ScreenshotFormat::Png),
        preview_id: Some(preview_a.clone()),
    });
    assert!(png_shot.ok);
    let png_path = std::path::PathBuf::from(
        png_shot.data.as_ref().unwrap()["imagePath"]
            .as_str()
            .unwrap(),
    );
    let png_bytes = std::fs::read(&png_path).unwrap();
    let reader = png::Decoder::new(Cursor::new(&png_bytes))
        .read_info()
        .unwrap();
    assert_eq!((reader.info().width, reader.info().height), (320, 200));

    let vp = mgr.handle_agent_request(PreviewAgentRequest::Viewport {
        viewport: WebPreviewViewport::Mobile,
        preview_id: Some(preview_a.clone()),
    });
    assert!(vp.ok);
    let jpg_shot = mgr.handle_agent_request(PreviewAgentRequest::Screenshot {
        selector: None,
        rect: None,
        format: Some(ScreenshotFormat::Jpeg),
        preview_id: Some(preview_a.clone()),
    });
    assert!(jpg_shot.ok);
    let jpg_path = std::path::PathBuf::from(
        jpg_shot.data.as_ref().unwrap()["imagePath"]
            .as_str()
            .unwrap(),
    );
    let jpg_bytes = std::fs::read(&jpg_path).unwrap();
    let mut jdec = zune_jpeg::JpegDecoder::new(Cursor::new(&jpg_bytes));
    jdec.decode().unwrap();
    let jinfo = jdec.info().unwrap();
    assert_eq!((jinfo.width, jinfo.height), (390, 844));

    // 5. Handoff lifecycle & selection draft.
    let handoff = mgr.handle_agent_request(PreviewAgentRequest::Handoff {
        reason: "Approve login".into(),
        preview_id: Some(preview_a.clone()),
    });
    assert!(handoff.ok);
    assert!(
        mgr.session_by_id(&preview_a)
            .unwrap()
            .state
            .handoff
            .is_some()
    );
    mgr.resolve_handoff(&preview_a, HandoffDecision::Cancel)
        .unwrap();
    assert!(
        mgr.session_by_id(&preview_a)
            .unwrap()
            .state
            .handoff
            .is_none()
    );

    // 6. Cookie isolation between proj-a and proj-b + SSRF redirect rejection.
    let set_cookie = mgr.handle_agent_request(PreviewAgentRequest::Open {
        url: format!("http://127.0.0.1:{port}/set-cookie"),
        preview_id: Some(preview_a.clone()),
        project_id: None,
        clear_errors: false,
        new_tab: false,
    });
    assert!(set_cookie.ok);
    let open_b = mgr.handle_agent_request(PreviewAgentRequest::Open {
        url: format!("http://127.0.0.1:{port}/whoami"),
        preview_id: None,
        project_id: Some("proj-b".into()),
        clear_errors: false,
        new_tab: false,
    });
    assert!(open_b.ok);
    assert_eq!(open_b.data.unwrap()["title"], "Guest");

    let status = mgr.handle_agent_request(PreviewAgentRequest::Open {
        url: format!("http://127.0.0.1:{port}/redirect-ssrf"),
        preview_id: Some(preview_a.clone()),
        project_id: None,
        clear_errors: false,
        new_tab: false,
    });
    assert!(
        status.data.unwrap()["errors"]
            .as_array()
            .unwrap()
            .iter()
            .any(|e| e.as_str().unwrap_or("").contains("Blocked redirect target"))
    );

    drop(mgr);
    drop(srv);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn shares_project_session_times_out_wait_cleanly_and_persists_when_cef() {
    let dir = temp_dir("persist");
    let srv = spawn_test_http_server();
    let port = srv.port;

    let (is_cef, tab1_id) = {
        let mut mgr = WebPreviewManager::new(Some(dir.clone()));

        // 1. Two ephemeral tabs for the same project share cookies.
        let r1 = mgr.handle_agent_request(PreviewAgentRequest::Open {
            url: format!("http://127.0.0.1:{port}/set-cookie"),
            preview_id: None,
            project_id: Some("proj-shared".into()),
            clear_errors: false,
            new_tab: false,
        });
        assert!(r1.ok, "tab1 open failed: {:?}", r1.error);
        let tab1 = r1.preview_id.unwrap();

        let r2 = mgr.handle_agent_request(PreviewAgentRequest::Open {
            url: format!("http://127.0.0.1:{port}/whoami"),
            preview_id: None,
            project_id: Some("proj-shared".into()),
            clear_errors: false,
            new_tab: true,
        });
        assert!(r2.ok, "tab2 open failed: {:?}", r2.error);
        assert_eq!(r2.data.unwrap()["title"], "Authed");

        // 2. Wait on a missing selector returns failure before sidecar RPC timeout.
        let started = std::time::Instant::now();
        let wait = mgr.handle_agent_request(PreviewAgentRequest::Wait {
            ms: None,
            selector: Some("#does-not-exist".into()),
            text: None,
            preview_id: Some(tab1.clone()),
        });
        assert!(!wait.ok);
        assert!(
            started.elapsed() < Duration::from_secs(15),
            "wait took too long: {:?}",
            started.elapsed()
        );

        let is_cef = mgr.sidecar_backend_name() == Some("cef-osr");
        if is_cef {
            // 3. Persistent session writes cookies to `dir/cef-profiles` and survives restart.
            mgr.set_persistent(&tab1, true).unwrap();
            let set_p = mgr.handle_agent_request(PreviewAgentRequest::Open {
                url: format!("http://127.0.0.1:{port}/set-cookie"),
                preview_id: Some(tab1.clone()),
                project_id: None,
                clear_errors: false,
                new_tab: false,
            });
            assert!(set_p.ok, "persistent navigate failed: {:?}", set_p.error);
            // Close all tabs so sidecar flushes cookies and shuts down cleanly.
            mgr.handle_agent_request(PreviewAgentRequest::Close {
                preview_id: Some(r2.preview_id.unwrap()),
                all: false,
            });
            mgr.handle_agent_request(PreviewAgentRequest::Close {
                preview_id: Some(tab1.clone()),
                all: false,
            });
            assert!(!mgr.is_sidecar_running());
        }
        (is_cef, tab1)
    };
    let _ = tab1_id;

    if is_cef {
        let mut mgr2 = WebPreviewManager::new(Some(dir.clone()));
        let boot = mgr2.handle_agent_request(PreviewAgentRequest::Open {
            url: format!("http://127.0.0.1:{port}/"),
            preview_id: None,
            project_id: Some("proj-shared".into()),
            clear_errors: false,
            new_tab: false,
        });
        assert!(boot.ok);
        let tab_reopened = boot.preview_id.unwrap();
        mgr2.set_persistent(&tab_reopened, true).unwrap();
        let whoami = mgr2.handle_agent_request(PreviewAgentRequest::Open {
            url: format!("http://127.0.0.1:{port}/whoami"),
            preview_id: Some(tab_reopened),
            project_id: None,
            clear_errors: false,
            new_tab: false,
        });
        assert!(whoami.ok);
        assert_eq!(whoami.data.unwrap()["title"], "Authed");
    }

    drop(srv);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn cef_live_pointer_click_and_wheel_scroll_mutate_dom_and_paint() {
    let srv = spawn_test_http_server();
    let dir = temp_dir("cef-interactive");
    let mut mgr = WebPreviewManager::new(Some(dir.clone()));

    let open = mgr.handle_agent_request(PreviewAgentRequest::Open {
        url: format!("http://127.0.0.1:{}/interactive", srv.port),
        preview_id: None,
        project_id: Some("proj-int".into()),
        clear_errors: false,
        new_tab: false,
    });
    assert!(open.ok, "open failed: {:?}", open.error);
    let id = open.preview_id.unwrap();
    let is_cef = mgr.sidecar_backend_name() == Some("cef-osr");
    eprintln!("backend={:?}", mgr.sidecar_backend_name());

    if is_cef {
        // Click fixed button at (80, 45).
        mgr.pointer_event(
            &id,
            selt_shared::web_preview::PreviewPointerPhase::Down,
            80,
            45,
            1,
        )
        .unwrap();
        mgr.pointer_event(
            &id,
            selt_shared::web_preview::PreviewPointerPhase::Up,
            80,
            45,
            1,
        )
        .unwrap();
        // Scroll down 300px at (400, 400).
        mgr.scroll_at(&id, 0, 300, Some(400), Some(400)).unwrap();

        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        while std::time::Instant::now() < deadline {
            mgr.poll();
            thread::sleep(Duration::from_millis(50));
        }

        let out = mgr.handle_agent_request(PreviewAgentRequest::Get {
            property: PreviewGetProperty::Text,
            selector: Some("#out".into()),
            preview_id: Some(id.clone()),
        });
        let sc = mgr.handle_agent_request(PreviewAgentRequest::Get {
            property: PreviewGetProperty::Text,
            selector: Some("#sc".into()),
            preview_id: Some(id.clone()),
        });
        eprintln!("after click out={:?} scroll={:?}", out.data, sc.data);
        assert_eq!(out.data.unwrap()["value"], "clicked");
        let scroll_val: i32 = sc.data.unwrap()["value"]
            .as_str()
            .unwrap_or("0")
            .trim()
            .parse()
            .unwrap_or(0);
        assert!(
            scroll_val > 0,
            "expected window.scrollY > 0, got {scroll_val}"
        );

        // Verify Retina HiDPI 2x frame dimensions from Resize(scale=2.0).
        mgr.resize_active_to_canvas(640, 480, 2.0);
        let hidpi_deadline = std::time::Instant::now() + Duration::from_secs(3);
        let mut saw_hidpi = false;
        while std::time::Instant::now() < hidpi_deadline {
            mgr.poll();
            if let Some(frame) = mgr.latest_frame(&id)
                && frame.width == 1280
                && frame.height == 960
            {
                saw_hidpi = true;
                break;
            }
            thread::sleep(Duration::from_millis(50));
        }
        assert!(
            saw_hidpi,
            "expected crisp 2x HiDPI frame (1280x960), got {:?}",
            mgr.latest_frame(&id).map(|f| (f.width, f.height))
        );

        // Verify live Inspector hover highlight creates overlay + label over #btn, and clears on exit.
        mgr.set_inspect(&id, true).unwrap();
        mgr.hover_at(&id, 80, 45, false).unwrap();
        thread::sleep(Duration::from_millis(250));
        mgr.poll();
        let lbl = mgr.handle_agent_request(PreviewAgentRequest::Get {
            property: PreviewGetProperty::Text,
            selector: Some("#__selt_inspect_label__".into()),
            preview_id: Some(id.clone()),
        });
        assert!(
            lbl.ok
                && lbl
                    .data
                    .as_ref()
                    .and_then(|d| d["value"].as_str())
                    .is_some_and(|v| v.contains("button#btn")),
            "expected live inspect highlight label for button#btn, got {lbl:?}"
        );
        mgr.set_inspect(&id, false).unwrap();
        thread::sleep(Duration::from_millis(200));
        mgr.poll();
        let cleared = mgr.handle_agent_request(PreviewAgentRequest::Get {
            property: PreviewGetProperty::Text,
            selector: Some("#__selt_inspect_overlay__".into()),
            preview_id: Some(id.clone()),
        });
        assert!(
            !cleared.ok,
            "expected inspect overlay removed after disabling inspect, got {cleared:?}"
        );
    }

    drop(srv);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn cef_live_keyboard_backspace_enter_at_and_accents() {
    let srv = spawn_test_http_server();
    let dir = temp_dir("cef-keyboard");
    let mut mgr = WebPreviewManager::new(Some(dir.clone()));

    let open = mgr.handle_agent_request(PreviewAgentRequest::Open {
        url: format!("http://127.0.0.1:{}/form", srv.port),
        preview_id: None,
        project_id: Some("proj-kbd".into()),
        clear_errors: false,
        new_tab: false,
    });
    assert!(open.ok, "open failed: {:?}", open.error);
    let id = open.preview_id.unwrap();
    if mgr.sidecar_backend_name() == Some("cef-osr") {
        // Click inside the fixed input at (100, 40) to focus it.
        mgr.pointer_event(
            &id,
            selt_shared::web_preview::PreviewPointerPhase::Down,
            100,
            40,
            1,
        )
        .unwrap();
        mgr.pointer_event(
            &id,
            selt_shared::web_preview::PreviewPointerPhase::Up,
            100,
            40,
            1,
        )
        .unwrap();
        thread::sleep(Duration::from_millis(150));
        mgr.poll();

        for key in [
            "h",
            "i",
            "@",
            "e",
            "x",
            "Backspace",
            "á",
            "ArrowLeft",
            "Backspace",
            "Enter",
        ] {
            mgr.key_press(&id, key).unwrap();
            thread::sleep(Duration::from_millis(40));
            mgr.poll();
        }
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while std::time::Instant::now() < deadline {
            mgr.poll();
            thread::sleep(Duration::from_millis(50));
        }

        let val = mgr.handle_agent_request(PreviewAgentRequest::Get {
            property: PreviewGetProperty::Value,
            selector: Some("#inp".into()),
            preview_id: Some(id.clone()),
        });
        let sub = mgr.handle_agent_request(PreviewAgentRequest::Get {
            property: PreviewGetProperty::Text,
            selector: Some("#sub".into()),
            preview_id: Some(id.clone()),
        });
        eprintln!("after keyboard val={:?} sub={:?}", val.data, sub.data);
        assert_eq!(val.data.unwrap()["value"], "hi@á");
        assert_eq!(sub.data.unwrap()["value"], "hi@á");
    }

    drop(srv);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn agent_open_reuses_existing_tab_by_default_skips_handoff_and_supports_new_tab() {
    let srv = spawn_test_http_server();
    let port = srv.port;
    let dir = temp_dir("reuse-tabs");
    let mut mgr = WebPreviewManager::new(Some(dir.clone()));

    // 1. First open creates tab1 in proj-reuse.
    let first = mgr.handle_agent_request(PreviewAgentRequest::Open {
        url: format!("http://127.0.0.1:{port}/"),
        preview_id: None,
        project_id: Some("proj-reuse".into()),
        clear_errors: false,
        new_tab: false,
    });
    assert!(first.ok, "first open failed: {:?}", first.error);
    let tab1 = first.preview_id.clone().unwrap();
    let first_tabs = first.data.as_ref().unwrap()["openTabs"].as_array().unwrap();
    assert_eq!(first_tabs.len(), 1);

    // 2. Second open without preview_id or new_tab reuses tab1 instead of spawning a second tab.
    let reused = mgr.handle_agent_request(PreviewAgentRequest::Open {
        url: format!("http://127.0.0.1:{port}/whoami"),
        preview_id: None,
        project_id: Some("proj-reuse".into()),
        clear_errors: false,
        new_tab: false,
    });
    assert!(reused.ok, "reused open failed: {:?}", reused.error);
    assert_eq!(reused.preview_id.as_deref(), Some(tab1.as_str()));
    assert_eq!(
        reused.data.as_ref().unwrap()["openTabs"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        reused.data.as_ref().unwrap()["url"].as_str(),
        Some(format!("http://127.0.0.1:{port}/whoami").as_str())
    );

    // 3. Passing new_tab: true keeps tab1 alive and opens a second tab (URL fragment stripped in openTabs).
    let second = mgr.handle_agent_request(PreviewAgentRequest::Open {
        url: format!("http://127.0.0.1:{port}/#access_token=secret-fragment"),
        preview_id: None,
        project_id: Some("proj-reuse".into()),
        clear_errors: false,
        new_tab: true,
    });
    assert!(second.ok, "new_tab open failed: {:?}", second.error);
    let tab2 = second.preview_id.clone().unwrap();
    assert_ne!(tab2, tab1);
    let tabs_after_second = second.data.as_ref().unwrap()["openTabs"]
        .as_array()
        .unwrap();
    assert_eq!(tabs_after_second.len(), 2);
    assert!(
        tabs_after_second
            .iter()
            .all(|t| !t["url"].as_str().unwrap_or("").contains("secret-fragment")),
        "openTabs must strip URL fragments"
    );

    // 4. If tab2 has an active handoff, default Open skips tab2 and reuses tab1,
    //    clearing stale errors and disabling inspect on the reused tab.
    mgr.set_inspect(&tab1, true).unwrap();
    let handoff = mgr.handle_agent_request(PreviewAgentRequest::Handoff {
        reason: "Waiting for user login".into(),
        preview_id: Some(tab2.clone()),
    });
    assert!(handoff.ok);
    let skip_handoff = mgr.handle_agent_request(PreviewAgentRequest::Open {
        url: format!("http://127.0.0.1:{port}/form"),
        preview_id: None,
        project_id: Some("proj-reuse".into()),
        clear_errors: false,
        new_tab: false,
    });
    assert!(skip_handoff.ok);
    assert_eq!(
        skip_handoff.preview_id.as_deref(),
        Some(tab1.as_str()),
        "default Open must not clobber a tab with an active user handoff"
    );
    assert!(
        !mgr.session_by_id(&tab1).unwrap().state.inspect,
        "reusing a tab for Open must disable stale inspect mode"
    );

    // Explicit preview_id targeting a handoff tab must also refuse to clobber it.
    let explicit_handoff = mgr.handle_agent_request(PreviewAgentRequest::Open {
        url: format!("http://127.0.0.1:{port}/"),
        preview_id: Some(tab2.clone()),
        project_id: Some("proj-reuse".into()),
        clear_errors: false,
        new_tab: false,
    });
    assert!(!explicit_handoff.ok);

    // 5. Closing an inactive tab in a background project preserves its remembered active tab.
    let third = mgr.handle_agent_request(PreviewAgentRequest::Open {
        url: format!("http://127.0.0.1:{port}/whoami"),
        preview_id: None,
        project_id: Some("proj-reuse".into()),
        clear_errors: false,
        new_tab: true,
    });
    assert!(third.ok);
    let tab3 = third.preview_id.clone().unwrap();
    // Make tab1 the remembered active tab for proj-reuse, then switch UI focus to another project.
    let _ = mgr.handle_agent_request(PreviewAgentRequest::Open {
        url: format!("http://127.0.0.1:{port}/form"),
        preview_id: Some(tab1.clone()),
        project_id: Some("proj-reuse".into()),
        clear_errors: false,
        new_tab: false,
    });
    mgr.set_active_project("proj-other");
    // Closing inactive tab3 in background proj-reuse must NOT flip active away from tab1.
    let close_tab3 = mgr.handle_agent_request_for_project(
        PreviewAgentRequest::Close {
            preview_id: Some(tab3),
            all: false,
        },
        Some("proj-reuse"),
        None,
    );
    assert!(close_tab3.ok);
    assert_eq!(
        close_tab3.data.as_ref().unwrap()["openTabs"]
            .as_array()
            .unwrap()
            .len(),
        2,
        "single close must report remaining openTabs"
    );
    let status_bg = mgr.handle_agent_request_for_project(
        PreviewAgentRequest::Status {
            preview_id: None,
            clear_errors: false,
        },
        Some("proj-reuse"),
        None,
    );
    assert_eq!(status_bg.preview_id.as_deref(), Some(tab1.as_str()));

    // 6. Untargeted single Close skips handoff tab2 and closes a normal tab (tab4),
    //    then Close { all: true } closes tab1 while keeping tab2 (handoff).
    let fourth = mgr.handle_agent_request_for_project(
        PreviewAgentRequest::Open {
            url: format!("http://127.0.0.1:{port}/whoami"),
            preview_id: None,
            project_id: Some("proj-reuse".into()),
            clear_errors: false,
            new_tab: true,
        },
        Some("proj-reuse"),
        None,
    );
    assert!(fourth.ok);
    let tab4 = fourth.preview_id.clone().unwrap();
    let close_untargeted = mgr.handle_agent_request_for_project(
        PreviewAgentRequest::Close {
            preview_id: None,
            all: false,
        },
        Some("proj-reuse"),
        None,
    );
    assert!(close_untargeted.ok);
    assert_eq!(close_untargeted.preview_id.as_deref(), Some(tab4.as_str()));
    assert!(
        mgr.session_by_id(&tab2).is_some(),
        "untargeted Close must not close active handoff tab2"
    );

    let close_all = mgr.handle_agent_request_for_project(
        PreviewAgentRequest::Close {
            preview_id: None,
            all: true,
        },
        Some("proj-reuse"),
        None,
    );
    assert!(close_all.ok);
    let close_all_data = close_all.data.as_ref().unwrap();
    assert_eq!(close_all_data["closed"], true);
    assert_eq!(close_all_data["closedIds"], serde_json::json!([tab1]));
    let remaining = close_all_data["openTabs"].as_array().unwrap();
    assert_eq!(remaining.len(), 1);
    assert_eq!(remaining[0]["previewId"].as_str(), Some(tab2.as_str()));
    assert_eq!(remaining[0]["handoff"], true);

    // Untargeted Close when ONLY a handoff tab remains must refuse instead of destroying it.
    let close_only_handoff = mgr.handle_agent_request_for_project(
        PreviewAgentRequest::Close {
            preview_id: None,
            all: false,
        },
        Some("proj-reuse"),
        None,
    );
    assert!(
        !close_only_handoff.ok,
        "untargeted Close must refuse when only active handoff tab(s) remain"
    );
    assert!(mgr.session_by_id(&tab2).is_some());

    // Reject ambiguous preview_id + all on Close.
    let bad_close = mgr.handle_agent_request_for_project(
        PreviewAgentRequest::Close {
            preview_id: Some(tab2.clone()),
            all: true,
        },
        Some("proj-reuse"),
        None,
    );
    assert!(!bad_close.ok);

    // 7. Reject ambiguous preview_id + new_tab combination.
    let bad = mgr.handle_agent_request(PreviewAgentRequest::Open {
        url: format!("http://127.0.0.1:{port}/"),
        preview_id: Some(tab1.clone()),
        project_id: Some("proj-reuse".into()),
        clear_errors: false,
        new_tab: true,
    });
    assert!(!bad.ok);

    drop(mgr);
    drop(srv);
    let _ = std::fs::remove_dir_all(&dir);
}
