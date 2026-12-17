use std::io::{Read as _, Write as _};
use std::net::{SocketAddr, TcpStream};
use std::time::Duration;

use selt_runtime::companion::{
    COMPANION_PAIR_RATE_LIMIT, CompanionAttentionPayload, CompanionBindMode, CompanionCommand,
    CompanionServer, CompanionTerminalBrief,
};

fn http_call(addr: SocketAddr, req: &str) -> String {
    let mut s = TcpStream::connect(addr).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
    s.write_all(req.as_bytes()).unwrap();
    let mut buf = String::new();
    let _ = s.read_to_string(&mut buf);
    buf
}

#[test]
fn companion_enforces_single_use_pairing_rate_limit_cookie_auth_origin_and_sse() {
    let srv = CompanionServer::start(CompanionBindMode::Loopback, 0).unwrap();
    let addr = srv.addr();
    let url = srv.url();

    // Unauthenticated `/api/attention` returns 401.
    let unauth = http_call(
        addr,
        "GET /api/attention HTTP/1.1\r\nHost: localhost\r\n\r\n",
    );
    assert!(unauth.starts_with("HTTP/1.1 401"));
    assert!(unauth.contains("X-Frame-Options: DENY"));

    // Bad Origin OR missing Origin on POST returns 403 (CSRF protection).
    let bad_origin = http_call(
        addr,
        "POST /api/pair HTTP/1.1\r\nHost: localhost\r\nOrigin: https://evil.example\r\nContent-Length: 2\r\n\r\n{}",
    );
    assert!(bad_origin.starts_with("HTTP/1.1 403"));
    let missing_origin = http_call(
        addr,
        "POST /api/pair HTTP/1.1\r\nHost: localhost\r\nContent-Length: 2\r\n\r\n{}",
    );
    assert!(missing_origin.starts_with("HTTP/1.1 403"));

    // Companion index + /app.js enforce strict script-src 'self' and avoid innerHTML.
    let app_js = http_call(addr, "GET /app.js HTTP/1.1\r\nHost: localhost\r\n\r\n");
    assert!(app_js.starts_with("HTTP/1.1 200"));
    assert!(app_js.contains("script-src 'self'\r\n"));
    assert!(!app_js.contains("innerHTML"));

    // Single-use pairing succeeds once and sets HttpOnly SameSite=Strict cookie.
    let pair_info = srv.generate_pairing_code();
    let body = format!("{{\"code\":\"{}\"}}", pair_info.code);
    let pair_resp = http_call(
        addr,
        &format!(
            "POST /api/pair HTTP/1.1\r\nHost: localhost\r\nOrigin: {url}\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        ),
    );
    assert!(pair_resp.starts_with("HTTP/1.1 200"));
    assert!(pair_resp.contains("HttpOnly; SameSite=Strict"));
    let cookie_line = pair_resp
        .lines()
        .find(|l| l.to_ascii_lowercase().starts_with("set-cookie:"))
        .unwrap();
    let cookie_val = cookie_line
        .split_once(':')
        .unwrap()
        .1
        .trim()
        .split(';')
        .next()
        .unwrap()
        .to_string();

    // Reusing the single-use code fails (401), and 5 failed attempts trigger 429!
    for _ in 0..COMPANION_PAIR_RATE_LIMIT {
        let r = http_call(
            addr,
            &format!(
                "POST /api/pair HTTP/1.1\r\nHost: localhost\r\nOrigin: {url}\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            ),
        );
        assert!(r.starts_with("HTTP/1.1 401"));
    }
    let limited = http_call(
        addr,
        &format!(
            "POST /api/pair HTTP/1.1\r\nHost: localhost\r\nOrigin: {url}\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        ),
    );
    assert!(limited.starts_with("HTTP/1.1 429"));

    // Authenticated `/api/attention` & `/api/prompt` succeed.
    srv.update_attention(CompanionAttentionPayload {
        generated_at_ms: 1,
        projects: vec![],
        terminals: vec![CompanionTerminalBrief {
            terminal_id: "term-1".into(),
            project_name: "demo".into(),
            kind: "agent".into(),
            state: "working".into(),
            reason: None,
        }],
        approvals: vec![],
    });
    let att = http_call(
        addr,
        &format!("GET /api/attention HTTP/1.1\r\nHost: localhost\r\nCookie: {cookie_val}\r\n\r\n"),
    );
    assert!(att.starts_with("HTTP/1.1 200"));
    assert!(att.contains("term-1"));

    let pbody = r#"{"terminalId":"term-1","text":"run tests"}"#;
    let presp = http_call(
        addr,
        &format!(
            "POST /api/prompt HTTP/1.1\r\nHost: localhost\r\nOrigin: {url}\r\nCookie: {cookie_val}\r\nContent-Length: {}\r\n\r\n{pbody}",
            pbody.len()
        ),
    );
    assert!(presp.starts_with("HTTP/1.1 200"));
    let cmds = srv.drain_commands();
    assert_eq!(
        cmds,
        vec![CompanionCommand::SendPrompt {
            terminal_id: "term-1".into(),
            text: "run tests".into()
        }]
    );

    // SSE stream delivers `event: attention` frame.
    let mut sse = TcpStream::connect(addr).unwrap();
    sse.set_read_timeout(Some(Duration::from_millis(800)))
        .unwrap();
    sse.write_all(
        format!("GET /api/events HTTP/1.1\r\nHost: localhost\r\nCookie: {cookie_val}\r\n\r\n")
            .as_bytes(),
    )
    .unwrap();
    let mut sse_text = String::new();
    let mut sse_buf = [0u8; 2048];
    while !sse_text.contains("event: attention") {
        match sse.read(&mut sse_buf) {
            Ok(0) | Err(_) => break,
            Ok(n) => sse_text.push_str(&String::from_utf8_lossy(&sse_buf[..n])),
        }
    }
    assert!(sse_text.contains("text/event-stream"));
    assert!(sse_text.contains("event: attention"));

    assert_eq!(srv.revoke_all_sessions(), 1);
    srv.stop();
}

#[test]
fn companion_rejects_oversized_headers_and_body_without_unbounded_reads() {
    let srv = CompanionServer::start(CompanionBindMode::Loopback, 0).unwrap();
    let addr = srv.addr();

    // Oversized request line (> 4 KiB) returns 431.
    let huge_path = "a".repeat(8 * 1024);
    let r431 = http_call(
        addr,
        &format!("GET /{huge_path} HTTP/1.1\r\nHost: localhost\r\n\r\n"),
    );
    assert!(r431.starts_with("HTTP/1.1 431"), "got: {r431}");

    // Oversized header value (> 8 KiB) returns 431.
    let huge_hdr = "x".repeat(12 * 1024);
    let r431_hdr = http_call(
        addr,
        &format!("GET / HTTP/1.1\r\nHost: localhost\r\nX-Big: {huge_hdr}\r\n\r\n"),
    );
    assert!(r431_hdr.starts_with("HTTP/1.1 431"), "got: {r431_hdr}");

    // Oversized Content-Length returns 413 without allocating full body.
    let r413 = http_call(
        addr,
        &format!(
            "POST /api/pair HTTP/1.1\r\nHost: localhost\r\nOrigin: {}\r\nContent-Length: 999999999\r\n\r\n",
            srv.url()
        ),
    );
    assert!(r413.starts_with("HTTP/1.1 413"), "got: {r413}");

    // Overflowing all-digit Content-Length returns 413 (not silently coerced to 0).
    let r413_overflow = http_call(
        addr,
        &format!(
            "POST /api/pair HTTP/1.1\r\nHost: localhost\r\nOrigin: {}\r\nContent-Length: 999999999999999999999999999999\r\n\r\n",
            srv.url()
        ),
    );
    assert!(
        r413_overflow.starts_with("HTTP/1.1 413"),
        "got: {r413_overflow}"
    );

    // Non-numeric Content-Length returns 400 (not silently coerced to 0).
    let r400_bad_cl = http_call(
        addr,
        &format!(
            "POST /api/pair HTTP/1.1\r\nHost: localhost\r\nOrigin: {}\r\nContent-Length: 12abc\r\n\r\n",
            srv.url()
        ),
    );
    assert!(
        r400_bad_cl.starts_with("HTTP/1.1 400"),
        "got: {r400_bad_cl}"
    );

    let r400_neg_cl = http_call(
        addr,
        &format!(
            "POST /api/pair HTTP/1.1\r\nHost: localhost\r\nOrigin: {}\r\nContent-Length: -1\r\n\r\n",
            srv.url()
        ),
    );
    assert!(
        r400_neg_cl.starts_with("HTTP/1.1 400"),
        "got: {r400_neg_cl}"
    );

    srv.stop();
}
