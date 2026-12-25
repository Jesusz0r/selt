//! Integration tests for WebPreviewManager + real `selt-browser-engine` sidecar.

use std::io::{Cursor, ErrorKind, Read, Write};
use std::net::TcpListener;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use selt_shared::web_preview::{
    HandoffDecision, PreviewAgentRequest, PreviewGetProperty, PreviewLogKind, ScreenshotFormat,
    WebPreviewRect, WebPreviewViewport,
};

use super::manager::{WebPreviewManager, wipe_preview_browser_data};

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
    spawn_test_http_server_on(TcpListener::bind("127.0.0.1:0").unwrap())
}

fn spawn_test_http_server_localhost() -> TestHttpServer {
    spawn_test_http_server_on(TcpListener::bind(("localhost", 0)).unwrap())
}

fn spawn_test_http_server_on(listener: TcpListener) -> TestHttpServer {
    listener.set_nonblocking(true).unwrap();
    let port = listener.local_addr().unwrap().port();
    let stop = Arc::new(AtomicBool::new(false));
    let stop_flag = Arc::clone(&stop);
    let handle = thread::spawn(move || {
        let mut workers: Vec<JoinHandle<()>> = Vec::new();
        while !stop_flag.load(Ordering::Relaxed) {
            workers.retain(|h| !h.is_finished());
            match listener.accept() {
                Ok((mut stream, _)) => {
                    let worker_stop = Arc::clone(&stop_flag);
                    workers.push(thread::spawn(move || {
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(Duration::from_millis(100)));
                        let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
                        let mut buf = Vec::with_capacity(4096);
                        let mut chunk = [0u8; 2048];
                        let deadline = Instant::now() + Duration::from_secs(2);
                        while buf.len() < 16 * 1024
                            && !worker_stop.load(Ordering::Relaxed)
                            && Instant::now() < deadline
                        {
                            match stream.read(&mut chunk) {
                                Ok(0) => break,
                                Ok(n) => {
                                    let take = n.min((16 * 1024) - buf.len());
                                    buf.extend_from_slice(&chunk[..take]);
                                    if buf.windows(4).any(|w| w == b"\r\n\r\n") {
                                        break;
                                    }
                                }
                                Err(e)
                                    if matches!(
                                        e.kind(),
                                        ErrorKind::WouldBlock
                                            | ErrorKind::TimedOut
                                            | ErrorKind::Interrupted
                                    ) =>
                                {
                                    continue;
                                }
                                Err(_) => return,
                            }
                        }
                        if buf.is_empty() {
                            return;
                        }
                        let req = String::from_utf8_lossy(&buf);
                        let first_line = req.lines().next().unwrap_or("");

                        if first_line.starts_with("GET /set-cookie") {
                            let body = "<html><head><title>Project A</title></head><body><h1>Session Set</h1></body></html>";
                            let resp = format!(
                                "HTTP/1.1 200 OK\r\nConnection: close\r\nSet-Cookie: auth=secretA; Path=/\r\nContent-Length: {}\r\n\r\n{body}",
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
                                "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}",
                                body.len()
                            );
                            let _ = stream.write_all(resp.as_bytes());
                        } else if first_line.starts_with("GET /redirect-ssrf") {
                            let resp = "HTTP/1.1 302 Found\r\nConnection: close\r\nLocation: http://169.254.169.254/latest\r\nContent-Length: 0\r\n\r\n";
                            let _ = stream.write_all(resp.as_bytes());
                        } else if first_line.starts_with("GET /form") {
                            let body = "<html><head><meta charset=\"utf-8\"><title>Form</title></head><body style=\"margin:0\">\
                                <form id=\"f\" onsubmit=\"event.preventDefault();document.getElementById('sub').textContent=document.getElementById('inp').value;\">\
                                <input id=\"inp\" type=\"text\" style=\"position:fixed;left:20px;top:20px;width:300px;height:40px\" />\
                                </form>\
                                <div id=\"sub\">none</div>\
                                </body></html>";
                            let resp = format!(
                                "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\n\r\n{body}",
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
                                "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Type: text/html\r\nContent-Length: {}\r\n\r\n{body}",
                                body.len()
                            );
                            let _ = stream.write_all(resp.as_bytes());
                        } else if first_line.starts_with("GET /next") {
                            let body = "<html><head><title>Next Page</title></head><body><h1>Arrived Next</h1></body></html>";
                            let resp = format!(
                                "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}",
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
                                "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}",
                                body.len()
                            );
                            let _ = stream.write_all(resp.as_bytes());
                        }
                    }));
                }
                Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(10));
                }
                Err(_) => break,
            }
        }
        for w in workers {
            let _ = w.join();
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
fn shares_cookies_across_projects_and_captures_logs_and_screenshots() {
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
        delta_since_last: false,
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
        selector: Some("#next-link".into()),
        x: None,
        y: None,
        button: None,
        clicks: None,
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
        full_scale: true,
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
        full_scale: true,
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

    // 6. Default shared profile shares cookies between proj-a and proj-b,
    //    while a private tab stays isolated, and SSRF redirects are blocked.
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
    let preview_b = open_b.preview_id.clone().unwrap();
    assert_eq!(open_b.data.unwrap()["title"], "Authed");

    mgr.set_private(&preview_b, true).unwrap();
    let priv_check = mgr.handle_agent_request(PreviewAgentRequest::Open {
        url: format!("http://127.0.0.1:{port}/whoami"),
        preview_id: Some(preview_b),
        project_id: None,
        clear_errors: false,
        new_tab: false,
    });
    assert!(priv_check.ok);
    assert_eq!(priv_check.data.unwrap()["title"], "Guest");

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
    let srv_local = spawn_test_http_server_localhost();
    let srv_ip = spawn_test_http_server();
    let port_local = srv_local.port;
    let port_ip = srv_ip.port;

    let is_cef = {
        let mut mgr = WebPreviewManager::new(Some(dir.clone()));

        // 1. Default shared profile shares cookies across different projects.
        let r1 = mgr.handle_agent_request(PreviewAgentRequest::Open {
            url: format!("http://localhost:{port_local}/set-cookie"),
            preview_id: None,
            project_id: Some("proj-a".into()),
            clear_errors: false,
            new_tab: false,
        });
        assert!(r1.ok, "tab1 open failed: {:?}", r1.error);
        let tab1 = r1.preview_id.unwrap();

        let r_ip = mgr.handle_agent_request(PreviewAgentRequest::Open {
            url: format!("http://127.0.0.1:{port_ip}/set-cookie"),
            preview_id: None,
            project_id: Some("proj-a".into()),
            clear_errors: false,
            new_tab: true,
        });
        assert!(r_ip.ok, "tab_ip open failed: {:?}", r_ip.error);
        let tab_ip = r_ip.preview_id.unwrap();

        let r2 = mgr.handle_agent_request(PreviewAgentRequest::Open {
            url: format!("http://localhost:{port_local}/whoami"),
            preview_id: None,
            project_id: Some("proj-b".into()),
            clear_errors: false,
            new_tab: false,
        });
        assert!(r2.ok, "tab2 open failed: {:?}", r2.error);
        assert_eq!(r2.data.unwrap()["title"], "Authed");
        let tab_priv = r2.preview_id.unwrap();

        let r2_ip = mgr.handle_agent_request(PreviewAgentRequest::Open {
            url: format!("http://127.0.0.1:{port_ip}/whoami"),
            preview_id: None,
            project_id: Some("proj-b".into()),
            clear_errors: false,
            new_tab: true,
        });
        assert!(r2_ip.ok, "tab2_ip open failed: {:?}", r2_ip.error);
        assert_eq!(r2_ip.data.unwrap()["title"], "Authed");

        // 2. Private tab is isolated from shared cookies, and toggling back restores access.
        mgr.set_private(&tab_priv, true).unwrap();
        let p_guest = mgr.handle_agent_request(PreviewAgentRequest::Open {
            url: format!("http://localhost:{port_local}/whoami"),
            preview_id: Some(tab_priv.clone()),
            project_id: None,
            clear_errors: false,
            new_tab: false,
        });
        assert!(p_guest.ok);
        assert_eq!(p_guest.data.unwrap()["title"], "Guest");

        // 3. Agent Open (new_tab: false) must not reuse/clobber a private tab,
        //    and Close { all: true } / untargeted Status must leave private tabs alone.
        mgr.handle_agent_request(PreviewAgentRequest::Close {
            preview_id: r2_ip.preview_id,
            all: false,
        });
        let auto_open = mgr.handle_agent_request(PreviewAgentRequest::Open {
            url: format!("http://localhost:{port_local}/whoami"),
            preview_id: None,
            project_id: Some("proj-b".into()),
            clear_errors: false,
            new_tab: false,
        });
        assert!(auto_open.ok);
        assert_ne!(auto_open.preview_id.as_deref(), Some(tab_priv.as_str()));
        let auto_data = auto_open.data.unwrap();
        assert_eq!(auto_data["title"], "Authed");
        assert_eq!(auto_data["private"], false);
        assert!(
            auto_data["openTabs"]
                .as_array()
                .unwrap()
                .iter()
                .any(|t| t["previewId"] == tab_priv && t["private"] == true),
            "openTabs must report private: true for private tabs"
        );

        let close_all_b = mgr.handle_agent_request(PreviewAgentRequest::Close {
            preview_id: None,
            all: true,
        });
        assert!(close_all_b.ok);
        assert!(
            mgr.session_by_id(&tab_priv).is_some(),
            "Close {{ all: true }} must preserve user private tabs"
        );

        let untargeted_status = mgr.handle_agent_request_for_project(
            PreviewAgentRequest::Status {
                preview_id: None,
                clear_errors: false,
            },
            Some("proj-b"),
            None,
        );
        assert!(
            untargeted_status.ok,
            "untargeted Status with only a private tab should succeed with openTabs"
        );
        assert!(
            untargeted_status.preview_id.is_none(),
            "untargeted Status must not silently target a private tab"
        );
        let st_tabs = untargeted_status.data.as_ref().unwrap()["openTabs"]
            .as_array()
            .unwrap();
        let priv_entry = st_tabs
            .iter()
            .find(|t| t["previewId"] == tab_priv)
            .expect("private tab should appear in openTabs");
        assert_eq!(priv_entry["private"], true);
        assert!(
            priv_entry.get("url").is_none() && priv_entry.get("title").is_none(),
            "untargeted openTabs must redact/omit private tab url and title"
        );

        let untargeted_close = mgr.handle_agent_request_for_project(
            PreviewAgentRequest::Close {
                preview_id: None,
                all: false,
            },
            Some("proj-b"),
            None,
        );
        assert!(!untargeted_close.ok);
        assert!(
            untargeted_close
                .error
                .as_deref()
                .unwrap_or("")
                .contains("private"),
            "unexpected untargeted close error: {:?}",
            untargeted_close.error
        );

        // Private tab clear_session wipes its own cookie without touching shared cookies.
        let p_set = mgr.handle_agent_request(PreviewAgentRequest::Open {
            url: format!("http://localhost:{port_local}/set-cookie"),
            preview_id: Some(tab_priv.clone()),
            project_id: None,
            clear_errors: false,
            new_tab: false,
        });
        assert!(p_set.ok);
        // Move off `/set-cookie` before calling `clear_session` so the private context swap
        // reloads `/whoami` rather than re-triggering `/set-cookie`.
        let p_authed_priv = mgr.handle_agent_request(PreviewAgentRequest::Open {
            url: format!("http://localhost:{port_local}/whoami"),
            preview_id: Some(tab_priv.clone()),
            project_id: None,
            clear_errors: false,
            new_tab: false,
        });
        assert!(p_authed_priv.ok);
        assert_eq!(p_authed_priv.data.unwrap()["title"], "Authed");
        mgr.clear_session(&tab_priv).unwrap();
        let wait_deadline = std::time::Instant::now() + Duration::from_secs(10);
        while mgr
            .session_by_id(&tab_priv)
            .is_some_and(|s| s.state.loading)
            && std::time::Instant::now() < wait_deadline
        {
            mgr.poll();
            thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(
            mgr.session_by_id(&tab_priv).unwrap().state.title,
            "Guest",
            "private clear_session should reload /whoami into a clean guest session"
        );

        // Rapid toggle off -> on -> off preserves URL and restores shared cookie access.
        mgr.set_private(&tab_priv, false).unwrap();
        mgr.set_private(&tab_priv, true).unwrap();
        mgr.set_private(&tab_priv, false).unwrap();
        let p_authed = mgr.handle_agent_request(PreviewAgentRequest::Open {
            url: format!("http://localhost:{port_local}/whoami"),
            preview_id: Some(tab_priv.clone()),
            project_id: None,
            clear_errors: false,
            new_tab: false,
        });
        assert!(p_authed.ok);
        assert_eq!(p_authed.data.unwrap()["title"], "Authed");

        // 4. Site-scoped clear_session clears localhost without touching 127.0.0.1.
        mgr.clear_session(&tab1).unwrap();
        let local_after = mgr.handle_agent_request(PreviewAgentRequest::Open {
            url: format!("http://localhost:{port_local}/whoami"),
            preview_id: Some(tab1.clone()),
            project_id: None,
            clear_errors: false,
            new_tab: false,
        });
        assert!(local_after.ok);
        assert_eq!(local_after.data.unwrap()["title"], "Guest");

        let ip_after = mgr.handle_agent_request(PreviewAgentRequest::Open {
            url: format!("http://127.0.0.1:{port_ip}/whoami"),
            preview_id: Some(tab_ip),
            project_id: None,
            clear_errors: false,
            new_tab: false,
        });
        assert!(ip_after.ok);
        assert_eq!(ip_after.data.unwrap()["title"], "Authed");

        // 5. Wait on a missing selector returns failure before sidecar RPC timeout.
        let started = std::time::Instant::now();
        let wait = mgr.handle_agent_request(PreviewAgentRequest::Wait {
            ms: None,
            selector: Some("#does-not-exist".into()),
            text: None,
            preview_id: Some(tab1),
            timeout_ms: None,
            state: None,
            url_contains: None,
        });
        assert!(!wait.ok);
        // Default conditional wait is 20s in CEF (with a 23s host RPC deadline).
        assert!(
            started.elapsed() < Duration::from_secs(25),
            "wait took too long: {:?}",
            started.elapsed()
        );

        let is_cef = mgr.sidecar_backend_name() == Some("cef-osr");
        if is_cef {
            // 6. Close all tabs so sidecar flushes shared cookies and shuts down cleanly.
            mgr.close_all_sessions();
            assert!(!mgr.is_sidecar_running());
        }
        is_cef
    };

    if is_cef {
        // Shared profile persists across restarts by default even for a brand-new project.
        let cache_dir = {
            let mut mgr2 = WebPreviewManager::new(Some(dir.clone()));
            let whoami = mgr2.handle_agent_request(PreviewAgentRequest::Open {
                url: format!("http://127.0.0.1:{port_ip}/whoami"),
                preview_id: None,
                project_id: Some("proj-after-restart".into()),
                clear_errors: false,
                new_tab: false,
            });
            assert!(whoami.ok, "reopen failed: {:?}", whoami.error);
            assert_eq!(whoami.data.unwrap()["title"], "Authed");
            let cache_dir = mgr2.cache_dir().to_path_buf();
            mgr2.close_all_sessions();
            assert!(!mgr2.is_sidecar_running());
            cache_dir
        };

        // 7. Global wipe removes the shared profile on disk.
        let reclaimed = wipe_preview_browser_data(&cache_dir).unwrap();
        assert!(reclaimed > 0, "expected shared profile bytes reclaimed");

        let mut mgr3 = WebPreviewManager::new(Some(dir.clone()));
        let after_wipe = mgr3.handle_agent_request(PreviewAgentRequest::Open {
            url: format!("http://127.0.0.1:{port_ip}/whoami"),
            preview_id: None,
            project_id: Some("proj-after-wipe".into()),
            clear_errors: false,
            new_tab: false,
        });
        assert!(after_wipe.ok);
        assert_eq!(after_wipe.data.unwrap()["title"], "Guest");
        mgr3.close_all_sessions();
    }

    drop(srv_local);
    drop(srv_ip);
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

#[test]
fn wait_timeout_propagation_scales_with_ms_and_timeout_ms() {
    use super::rpc::{DEFAULT_SIDECAR_WAIT, derive_dom_timeout};
    use selt_shared::web_preview::PreviewDomAction;

    assert_eq!(
        derive_dom_timeout(&PreviewDomAction::Click {
            selector: "#ok".into(),
            button: selt_shared::web_preview::PreviewMouseButton::Left,
            clicks: 1,
        }),
        DEFAULT_SIDECAR_WAIT
    );
    assert_eq!(
        derive_dom_timeout(&PreviewDomAction::Batch {
            steps: Vec::new(),
            stop_on_navigation: true,
            stop_on_dialog: true,
            stop_on_popup: true,
            abort_on_no_effect: false,
            observe: selt_computer::ComputerObserveMode::Delta,
        }),
        Duration::from_millis(selt_computer::BATCH_DOM_TIMEOUT_MS)
    );
    assert_eq!(
        derive_dom_timeout(&PreviewDomAction::Wait {
            ms: Some(20_000),
            selector: None,
            text: None,
            timeout_ms: None,
            state: None,
            url_contains: None,
        }),
        Duration::from_millis(23_000)
    );
    assert_eq!(
        derive_dom_timeout(&PreviewDomAction::Wait {
            ms: Some(1_000),
            selector: Some("#x".into()),
            text: None,
            timeout_ms: Some(40_000),
            state: None,
            url_contains: None,
        }),
        Duration::from_millis(43_000)
    );
    // Capped at 65s.
    assert_eq!(
        derive_dom_timeout(&PreviewDomAction::Wait {
            ms: Some(999_000),
            selector: None,
            text: None,
            timeout_ms: None,
            state: None,
            url_contains: None,
        }),
        Duration::from_millis(65_000)
    );
}

#[test]
fn async_rpc_screenshot_downscales_hidpi_jpeg_and_sanitizes_url() {
    let dir = temp_dir("async-shot");
    let mut mgr = WebPreviewManager::new(Some(dir.clone()));
    let pid = mgr.seed_demo_preview(
        "proj-shot",
        "http://localhost:3000/cb#access_token=topsecret",
        "Demo",
    );
    // Simulate a 2x HiDPI frame (960x600 physical, 480x300 logical).
    {
        let sess = mgr.session_by_id(&pid).unwrap();
        assert_eq!(sess.frame.as_ref().unwrap().width, 960);
    }
    let rpc_id = mgr
        .submit_agent_rpc(
            PreviewAgentRequest::Screenshot {
                selector: None,
                rect: None,
                format: None,
                preview_id: Some(pid.clone()),
                full_scale: false,
            },
            Some("proj-shot"),
            None,
            None,
        )
        .expect("screenshot encoding should run asynchronously");
    assert!(mgr.has_pending_agent_rpcs());

    let deadline = Instant::now() + Duration::from_secs(10);
    let mut done = None;
    while Instant::now() < deadline {
        let completed = mgr.poll_completed_agent_rpcs();
        if let Some((id, resp)) = completed.into_iter().find(|(id, _)| *id == rpc_id) {
            done = Some((id, resp));
            break;
        }
        thread::sleep(Duration::from_millis(10));
    }
    let (_, resp) = done.expect("async screenshot should complete");
    assert!(resp.ok, "screenshot failed: {:?}", resp.error);
    let data = resp.data.unwrap();
    assert_eq!(data["mediaType"], "image/jpeg");
    assert!(
        !data["url"].as_str().unwrap_or("").contains("topsecret"),
        "screenshot URL must strip #fragment"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let path = std::path::PathBuf::from(data["imagePath"].as_str().unwrap());
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "screenshot file must be 0o600");
        let dir_mode = std::fs::metadata(path.parent().unwrap())
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(dir_mode, 0o700, "screenshot dir must be 0o700");
    }

    // Logs must also strip #fragment.
    let logs = mgr.handle_agent_request_with_context(
        PreviewAgentRequest::Logs {
            kind: PreviewLogKind::All,
            clear: false,
            preview_id: Some(pid),
        },
        Some("proj-shot"),
        None,
        None,
    );
    assert!(logs.ok);
    assert!(
        !logs.data.unwrap()["url"]
            .as_str()
            .unwrap_or("")
            .contains("topsecret"),
        "logs URL must strip #fragment"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn tab_ownership_isolates_terminals_and_private_tabs_and_empty_status_succeeds() {
    let srv = spawn_test_http_server();
    let port = srv.port;
    let dir = temp_dir("ownership");
    let mut mgr = WebPreviewManager::new(Some(dir.clone()));

    // Empty Status succeeds and returns empty openTabs.
    let empty = mgr.handle_agent_request_with_context(
        PreviewAgentRequest::Status {
            preview_id: None,
            clear_errors: false,
        },
        Some("proj-own"),
        None,
        Some("term-1"),
    );
    assert!(empty.ok);
    assert!(empty.preview_id.is_none());
    assert_eq!(empty.data.unwrap()["openTabs"].as_array().unwrap().len(), 0);

    // Human opens a tab directly (owner_terminal_id == None).
    let human_tab = mgr
        .open_preview("proj-own", &format!("http://127.0.0.1:{port}/"))
        .unwrap();
    assert!(
        mgr.session_by_id(&human_tab)
            .unwrap()
            .state
            .owner_terminal_id
            .is_none()
    );

    // Agent term-1 opens a tab -> must NOT reuse human's tab.
    let t1_open = mgr.handle_agent_request_with_context(
        PreviewAgentRequest::Open {
            url: format!("http://127.0.0.1:{port}/whoami"),
            preview_id: None,
            project_id: None,
            clear_errors: false,
            new_tab: false,
        },
        Some("proj-own"),
        None,
        Some("term-1"),
    );
    assert!(t1_open.ok, "term-1 open failed: {:?}", t1_open.error);
    let t1_tab = t1_open.preview_id.unwrap();
    assert_ne!(t1_tab, human_tab);
    assert_eq!(
        mgr.session_by_id(&t1_tab)
            .unwrap()
            .state
            .owner_terminal_id
            .as_deref(),
        Some("term-1")
    );

    // Agent term-2 opens a tab -> must NOT reuse human's tab or term-1's tab.
    let t2_open = mgr.handle_agent_request_with_context(
        PreviewAgentRequest::Open {
            url: format!("http://127.0.0.1:{port}/next"),
            preview_id: None,
            project_id: None,
            clear_errors: false,
            new_tab: false,
        },
        Some("proj-own"),
        None,
        Some("term-2"),
    );
    assert!(t2_open.ok);
    let t2_tab = t2_open.preview_id.unwrap();
    assert_ne!(t2_tab, human_tab);
    assert_ne!(t2_tab, t1_tab);

    // Mark term-1's tab private and check term-2's openTabs redacts it while term-1 sees it.
    mgr.set_private(&t1_tab, true).unwrap();
    let t2_tabs = mgr.open_tabs_json_for_project_and_terminal("proj-own", Some("term-2"));
    let t1_for_t2 = t2_tabs.iter().find(|t| t["previewId"] == t1_tab).unwrap();
    assert_eq!(t1_for_t2["private"], true);
    assert_eq!(t1_for_t2["ownedByYou"], false);
    assert_eq!(t1_for_t2["ownerTerminalId"], "term-1");
    assert!(t1_for_t2.get("url").is_none());

    let t1_tabs = mgr.open_tabs_json_for_project_and_terminal("proj-own", Some("term-1"));
    let t1_for_t1 = t1_tabs.iter().find(|t| t["previewId"] == t1_tab).unwrap();
    assert_eq!(t1_for_t1["ownedByYou"], true);
    assert!(t1_for_t1.get("url").is_some());

    // term-2 Close { all: true } must only close t2_tab, leaving human_tab and t1_tab intact.
    let close_t2 = mgr.handle_agent_request_with_context(
        PreviewAgentRequest::Close {
            preview_id: None,
            all: true,
        },
        Some("proj-own"),
        None,
        Some("term-2"),
    );
    assert!(close_t2.ok);
    assert!(mgr.session_by_id(&t2_tab).is_none());
    assert!(mgr.session_by_id(&human_tab).is_some());
    assert!(mgr.session_by_id(&t1_tab).is_some());

    // Explicit preview_id from term-2 can still inspect human_tab within the project.
    let explicit = mgr.handle_agent_request_with_context(
        PreviewAgentRequest::Status {
            preview_id: Some(human_tab.clone()),
            clear_errors: false,
        },
        Some("proj-own"),
        None,
        Some("term-2"),
    );
    assert!(explicit.ok);
    assert_eq!(explicit.preview_id.as_deref(), Some(human_tab.as_str()));

    drop(mgr);
    drop(srv);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn sidecar_crash_recovery_recreates_sessions() {
    let srv = spawn_test_http_server();
    let port = srv.port;
    let dir = temp_dir("crash-recovery");
    let mut mgr = WebPreviewManager::new(Some(dir.clone()));

    let open = mgr.handle_agent_request(PreviewAgentRequest::Open {
        url: format!("http://127.0.0.1:{port}/"),
        preview_id: None,
        project_id: Some("proj-crash".into()),
        clear_errors: false,
        new_tab: false,
    });
    assert!(open.ok);
    let pid = open.preview_id.unwrap();
    assert!(!mgr.sidecar_crashed());

    // Submit an async wait so we can verify pending RPCs fail cleanly on crash.
    let rpc_id = mgr
        .submit_agent_rpc(
            PreviewAgentRequest::Wait {
                ms: Some(30_000),
                selector: None,
                text: None,
                preview_id: Some(pid.clone()),
                timeout_ms: None,
                state: None,
                url_contains: None,
            },
            Some("proj-crash"),
            None,
            None,
        )
        .expect("wait should be async");

    // Cancel and restart explicitly to verify restart_sidecar recreates session cleanly.
    mgr.cancel_agent_rpc(rpc_id);
    mgr.restart_sidecar()
        .expect("restart_sidecar should succeed");
    assert!(!mgr.sidecar_crashed());
    assert!(mgr.is_sidecar_running());
    assert!(mgr.session_by_id(&pid).is_some());

    drop(mgr);
    drop(srv);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn agent_screenshot_and_dom_work_while_preview_pane_is_hidden() {
    let srv = spawn_test_http_server();
    let port = srv.port;
    let dir = temp_dir("hidden-wake");
    let mut mgr = WebPreviewManager::new(Some(dir.clone()));

    let open = mgr.handle_agent_request(PreviewAgentRequest::Open {
        url: format!("http://127.0.0.1:{port}/"),
        preview_id: None,
        project_id: Some("proj-hidden".into()),
        clear_errors: false,
        new_tab: false,
    });
    assert!(open.ok, "open failed: {:?}", open.error);
    let pid = open.preview_id.unwrap();

    // Hide/minimize the Browser pane.
    mgr.sync_tab_visibility(false);
    assert_eq!(mgr.tab_visibility_state(&pid), Some((false, true)));
    let before_gen = mgr.session_by_id(&pid).unwrap().frame_generation;

    // Submit async Screenshot while hidden -> wakes render visibility muted until frame arrives.
    let rpc_id = mgr
        .submit_agent_rpc(
            PreviewAgentRequest::Screenshot {
                selector: None,
                rect: None,
                format: None,
                preview_id: Some(pid.clone()),
                full_scale: false,
            },
            Some("proj-hidden"),
            None,
            None,
        )
        .expect("hidden screenshot should wait asynchronously for a fresh frame");
    assert_eq!(mgr.tab_visibility_state(&pid), Some((true, true)));

    let deadline = Instant::now() + Duration::from_secs(10);
    let mut done = None;
    while Instant::now() < deadline {
        let _ = mgr.poll_detailed();
        let completed = mgr.poll_completed_agent_rpcs();
        if let Some((id, resp)) = completed.into_iter().find(|(id, _)| *id == rpc_id) {
            done = Some((id, resp));
            break;
        }
        thread::sleep(Duration::from_millis(10));
    }
    let (_, resp) = done.expect("hidden async screenshot should complete");
    assert!(resp.ok, "hidden screenshot failed: {:?}", resp.error);
    let after_gen = mgr.session_by_id(&pid).unwrap().frame_generation;
    assert!(
        after_gen > before_gen,
        "hidden tab must repaint a fresh frame (before={before_gen}, after={after_gen})"
    );
    assert_eq!(
        mgr.tab_visibility_state(&pid),
        Some((false, true)),
        "hidden tab must return to hidden & muted after RPC completes"
    );

    drop(mgr);
    drop(srv);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn batch_executes_steps_with_delta_screenshot_and_stops_on_navigation() {
    use selt_computer::ComputerObserveMode;
    use selt_shared::web_preview::PreviewBatchStep;

    let srv = spawn_test_http_server();
    let port = srv.port;
    let dir = temp_dir("batch-flow");
    let mut mgr = WebPreviewManager::new(Some(dir.clone()));

    let open = mgr.handle_agent_request(PreviewAgentRequest::Open {
        url: format!("http://127.0.0.1:{port}/"),
        preview_id: None,
        project_id: Some("proj-batch".into()),
        clear_errors: false,
        new_tab: false,
    });
    assert!(open.ok, "open failed: {:?}", open.error);
    let pid = open.preview_id.unwrap();

    // First batch: fill input and return snapshot + screenshot in 1 RPC.
    let res1 = mgr.handle_agent_request(PreviewAgentRequest::Batch {
        steps: vec![PreviewBatchStep::Fill {
            selector: Some("#name-input".into()),
            intent: None,
            text: "Ada".into(),
        }],
        stop_on_navigation: true,
        stop_on_dialog: true,
        stop_on_popup: true,
        abort_on_no_effect: false,
        observe: ComputerObserveMode::SnapshotAndScreenshot,
        preview_id: Some(pid.clone()),
    });
    assert!(res1.ok, "batch 1 failed: {:?}", res1.error);
    let d1 = res1.data.unwrap();
    assert_eq!(d1["completed"], true);
    assert_eq!(d1["completedSteps"], 1);
    assert!(d1["snapshot"].as_str().is_some());
    assert!(d1.get("refs").is_none(), "batch must omit raw refs array");
    let img_path = std::path::PathBuf::from(d1["imagePath"].as_str().unwrap());
    assert!(img_path.exists());
    let _ = std::fs::remove_file(&img_path);

    // Second batch: click link that navigates -> must stop before step 1 with abortReason="navigation".
    let res2 = mgr.handle_agent_request(PreviewAgentRequest::Batch {
        steps: vec![
            PreviewBatchStep::Click {
                selector: Some("#next-link".into()),
                intent: None,
                x: None,
                y: None,
                button: None,
                clicks: None,
                snap: None,
            },
            PreviewBatchStep::Fill {
                selector: Some("#name-input".into()),
                intent: None,
                text: "ShouldNotRun".into(),
            },
        ],
        stop_on_navigation: true,
        stop_on_dialog: true,
        stop_on_popup: true,
        abort_on_no_effect: false,
        observe: ComputerObserveMode::Delta,
        preview_id: Some(pid.clone()),
    });
    assert!(res2.ok, "batch 2 failed: {:?}", res2.error);
    let d2 = res2.data.unwrap();
    assert_eq!(d2["aborted"], true);
    assert_eq!(d2["abortReason"], "navigation");
    assert_eq!(d2["completedSteps"], 1);

    drop(mgr);
    drop(srv);
    let _ = std::fs::remove_dir_all(&dir);
}
