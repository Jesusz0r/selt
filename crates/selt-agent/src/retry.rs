//! Bounded HTTP 429 / 5xx / network retry backoff and `Retry-After` parsing.

use std::collections::BTreeMap;

pub const RETRY_STATUSES: [u16; 7] = [408, 409, 429, 529, 500, 502, 503];
pub const RATE_LIMIT_BACKOFF_MS: [u64; 5] = [1_000, 2_000, 4_000, 8_000, 15_000];
pub const RETRY_AFTER_CAP_S: u64 = 10;
pub const RATE_LIMIT_RETRY_AFTER_CAP_S: u64 = 30;

fn lookup_header<'a>(headers: &'a BTreeMap<String, String>, name: &str) -> Option<&'a str> {
    headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(name))
        .map(|(_, v)| v.as_str())
}

/// Milliseconds to wait before retrying `attempt`, or `None` when the status/attempt must not retry.
pub fn retry_after_ms(
    status: u16,
    headers: &BTreeMap<String, String>,
    attempt: usize,
) -> Option<u64> {
    let should_retry =
        lookup_header(headers, "x-should-retry").map(|s| s.trim().to_ascii_lowercase());
    if should_retry.as_deref() == Some("false") {
        return None;
    }
    if should_retry.as_deref() != Some("true") && !RETRY_STATUSES.contains(&status) {
        return None;
    }
    let max_attempts = if status == 429 {
        RATE_LIMIT_BACKOFF_MS.len()
    } else {
        2
    };
    if attempt >= max_attempts {
        return None;
    }
    let cap_s = if status == 429 {
        RATE_LIMIT_RETRY_AFTER_CAP_S
    } else {
        RETRY_AFTER_CAP_S
    };
    if let Some(raw_ms) = lookup_header(headers, "retry-after-ms")
        && let Ok(ms) = raw_ms.trim().parse::<f64>()
        && ms.is_finite()
        && ms >= 0.0
        && ms <= (cap_s * 1_000) as f64
    {
        return Some(ms.ceil() as u64);
    }
    if let Some(raw_s) = lookup_header(headers, "retry-after")
        && let Ok(secs) = raw_s.trim().parse::<u64>()
        && secs <= cap_s
    {
        return Some(secs * 1_000);
    }
    if status == 429 {
        Some(RATE_LIMIT_BACKOFF_MS[attempt])
    } else if attempt == 0 {
        Some(1_000)
    } else {
        Some(2_000)
    }
}

/// Apply bounded negative jitter (up to -25%) for live retry sleeps (`unit_random` in `0.0..=1.0`).
pub fn jitter_retry_delay_ms(ms: u64, unit_random: f64) -> u64 {
    if ms == 0 || !unit_random.is_finite() {
        return ms;
    }
    let r = unit_random.clamp(0.0, 1.0);
    ((ms as f64) * (1.0 - r * 0.25)).round().max(1.0) as u64
}

pub fn is_retryable_network_error(msg: &str) -> bool {
    let lower = msg.to_ascii_lowercase();
    if lower.contains("aborted") || lower.contains("cancelled") {
        return false;
    }
    [
        "econnreset",
        "econnrefused",
        "econnaborted",
        "etimedout",
        "enotfound",
        "eai_again",
        "enetunreach",
        "ehostunreach",
        "epipe",
        "timed out",
        "connection reset",
        "connection closed",
        "broken pipe",
        "unexpected eof",
        "dns",
        "io:",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
}
