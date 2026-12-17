//! Bounded HTTP 429 / 5xx / network / SSE retry backoff and `Retry-After` parsing.

use std::collections::BTreeMap;
use std::time::{SystemTime, UNIX_EPOCH};

pub const RETRY_STATUSES: [u16; 11] = [408, 409, 429, 500, 502, 503, 504, 520, 522, 524, 529];
pub const RATE_LIMIT_BACKOFF_MS: [u64; 5] = [1_000, 2_000, 4_000, 8_000, 15_000];
pub const RETRY_AFTER_CAP_S: u64 = 10;
pub const RATE_LIMIT_RETRY_AFTER_CAP_S: u64 = 60;
const SERVER_RETRY_JITTER_MAX_MS: f64 = 500.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RetryDelay {
    pub delay_ms: u64,
    pub from_server: bool,
}

fn lookup_header<'a>(headers: &'a BTreeMap<String, String>, name: &str) -> Option<&'a str> {
    headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(name))
        .map(|(_, v)| v.as_str())
}

fn is_leap_year(year: i64) -> bool {
    (year % 4 == 0 && year % 100 != 0) || (year % 400 == 0)
}

fn days_in_month(year: i64, month: u32) -> u32 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if is_leap_year(year) {
                29
            } else {
                28
            }
        }
        _ => 0,
    }
}

fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let y = if month <= 2 { year - 1 } else { year };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = (y - era * 400) as u64;
    let m_adj = if month > 2 { month - 3 } else { month + 9 } as u64;
    let doy = (153 * m_adj + 2) / 5 + (day as u64) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + (doe as i64) - 719_468
}

/// Parse an RFC 7231 IMF-fixdate (e.g. `Wed, 21 Oct 2015 07:28:00 GMT`) into Unix seconds.
pub fn parse_http_date_unix_secs(raw: &str) -> Option<u64> {
    let trimmed = raw.trim();
    let after_day = trimmed.split_once(',').map(|(_, rest)| rest.trim())?;
    let parts: Vec<&str> = after_day.split_whitespace().collect();
    if parts.len() != 5 || !parts[4].eq_ignore_ascii_case("gmt") {
        return None;
    }
    let day: u32 = parts[0].parse().ok()?;
    let month: u32 = match parts[1].to_ascii_lowercase().as_str() {
        "jan" => 1,
        "feb" => 2,
        "mar" => 3,
        "apr" => 4,
        "may" => 5,
        "jun" => 6,
        "jul" => 7,
        "aug" => 8,
        "sep" => 9,
        "oct" => 10,
        "nov" => 11,
        "dec" => 12,
        _ => return None,
    };
    let year: i64 = parts[2].parse().ok()?;
    let mut hms = parts[3].split(':');
    let hour: u32 = hms.next()?.parse().ok()?;
    let min: u32 = hms.next()?.parse().ok()?;
    let sec: u32 = hms.next()?.parse().ok()?;
    if hms.next().is_some()
        || !(1970..=9999).contains(&year)
        || day < 1
        || day > days_in_month(year, month)
        || hour > 23
        || min > 59
        || sec > 60
    {
        return None;
    }
    let days = days_from_civil(year, month, day);
    if days < 0 {
        return None;
    }
    let total = (days as u64)
        .checked_mul(86_400)?
        .checked_add(u64::from(hour) * 3_600 + u64::from(min) * 60 + u64::from(sec))?;
    Some(total)
}

fn current_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Retry delay and provenance (`from_server: true` when derived from `Retry-After` headers).
pub fn retry_delay_at(
    status: u16,
    headers: &BTreeMap<String, String>,
    attempt: usize,
    now_unix_secs: u64,
) -> Option<RetryDelay> {
    let should_retry =
        lookup_header(headers, "x-should-retry").map(|s| s.trim().to_ascii_lowercase());
    if should_retry.as_deref() == Some("false") {
        return None;
    }
    if should_retry.as_deref() != Some("true") && !RETRY_STATUSES.contains(&status) {
        return None;
    }
    let is_rate_or_overload = status == 429 || status == 529;
    let max_attempts = if is_rate_or_overload {
        RATE_LIMIT_BACKOFF_MS.len()
    } else {
        2
    };
    if attempt >= max_attempts {
        return None;
    }
    let cap_s = if is_rate_or_overload {
        RATE_LIMIT_RETRY_AFTER_CAP_S
    } else {
        RETRY_AFTER_CAP_S
    };
    let cap_ms = cap_s.saturating_mul(1_000);

    if let Some(raw_ms) = lookup_header(headers, "retry-after-ms")
        && let Ok(ms) = raw_ms.trim().parse::<f64>()
        && ms.is_finite()
        && ms >= 0.0
    {
        let clamped = (ms.ceil() as u64).min(cap_ms);
        return Some(RetryDelay {
            delay_ms: clamped,
            from_server: true,
        });
    }
    if let Some(raw_ra) = lookup_header(headers, "retry-after") {
        let trimmed = raw_ra.trim();
        if let Ok(secs) = trimmed.parse::<f64>()
            && secs.is_finite()
            && secs >= 0.0
        {
            let ms = (secs * 1_000.0).ceil();
            let clamped = if ms >= cap_ms as f64 {
                cap_ms
            } else {
                ms as u64
            };
            return Some(RetryDelay {
                delay_ms: clamped,
                from_server: true,
            });
        }
        if let Some(target_unix) = parse_http_date_unix_secs(trimmed) {
            let delta_s = target_unix.saturating_sub(now_unix_secs).min(cap_s);
            return Some(RetryDelay {
                delay_ms: delta_s.saturating_mul(1_000),
                from_server: true,
            });
        }
    }

    let delay_ms = if is_rate_or_overload {
        RATE_LIMIT_BACKOFF_MS[attempt]
    } else if attempt == 0 {
        1_000
    } else {
        2_000
    };
    Some(RetryDelay {
        delay_ms,
        from_server: false,
    })
}

/// Retry delay and provenance using the current wall clock for HTTP-date `Retry-After` headers.
pub fn retry_delay(
    status: u16,
    headers: &BTreeMap<String, String>,
    attempt: usize,
) -> Option<RetryDelay> {
    retry_delay_at(status, headers, attempt, current_unix_secs())
}

/// Milliseconds to wait before retrying `attempt`, or `None` when the status/attempt must not retry.
pub fn retry_after_ms(
    status: u16,
    headers: &BTreeMap<String, String>,
    attempt: usize,
) -> Option<u64> {
    retry_delay(status, headers, attempt).map(|d| d.delay_ms)
}

/// Apply bounded negative jitter (up to -25%) for local backoff sleeps (`unit_random` in `0.0..=1.0`).
pub fn jitter_retry_delay_ms(ms: u64, unit_random: f64) -> u64 {
    if ms == 0 || !unit_random.is_finite() {
        return ms;
    }
    let r = unit_random.clamp(0.0, 1.0);
    ((ms as f64) * (1.0 - r * 0.25)).round().max(1.0) as u64
}

/// Apply jitter respecting server `Retry-After`: positive `+0..500ms` for server delays,
/// negative `-0..25%` for local exponential backoff delays.
pub fn jitter_retry_delay(delay: RetryDelay, unit_random: f64) -> u64 {
    if delay.from_server {
        let r = if unit_random.is_finite() {
            unit_random.clamp(0.0, 1.0)
        } else {
            0.0
        };
        delay
            .delay_ms
            .saturating_add((r * SERVER_RETRY_JITTER_MAX_MS).round() as u64)
    } else {
        jitter_retry_delay_ms(delay.delay_ms, unit_random)
    }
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

/// Detect transient in-band SSE provider errors safe to retry when no output has been streamed yet.
pub fn is_retryable_stream_error(msg: &str) -> bool {
    let lower = msg.to_ascii_lowercase();
    if lower.contains("aborted") || lower.contains("cancelled") {
        return false;
    }
    if is_retryable_network_error(&lower) {
        return true;
    }
    [
        "overloaded_error",
        "overloaded",
        "rate_limit_error",
        "rate_limit_exceeded",
        "api_error",
        "server_error",
        "internal_error",
        "service_unavailable",
        "too many requests",
        "temporarily unavailable",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
}

/// Map a retryable in-band SSE error message to an equivalent HTTP retry schedule status.
pub fn stream_error_retry_status(msg: &str) -> u16 {
    let lower = msg.to_ascii_lowercase();
    if lower.contains("rate_limit") || lower.contains("too many requests") {
        429
    } else if lower.contains("overloaded") {
        529
    } else {
        503
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retry_after_parses_float_http_date_clamps_cap_and_respects_529_schedule() {
        assert_eq!(
            parse_http_date_unix_secs("Wed, 21 Oct 2015 07:28:00 GMT"),
            Some(1_445_412_480)
        );
        let mut h = BTreeMap::new();
        h.insert("Retry-After".into(), "1.5".into());
        assert_eq!(
            retry_delay(429, &h, 0),
            Some(RetryDelay {
                delay_ms: 1_500,
                from_server: true
            })
        );

        // Values above 60s clamp to 60_000ms instead of falling back to 1s.
        h.insert("Retry-After".into(), "120".into());
        assert_eq!(
            retry_delay(429, &h, 0),
            Some(RetryDelay {
                delay_ms: 60_000,
                from_server: true
            })
        );

        // HTTP-date Retry-After parses relative to now_unix_secs.
        h.insert("Retry-After".into(), "Wed, 21 Oct 2015 07:28:30 GMT".into());
        assert_eq!(
            retry_delay_at(429, &h, 0, 1_445_412_480),
            Some(RetryDelay {
                delay_ms: 30_000,
                from_server: true
            })
        );

        // 529 gets 5-attempt schedule; 504/520/522/524 are retryable.
        let empty = BTreeMap::new();
        assert_eq!(retry_after_ms(529, &empty, 4), Some(15_000));
        assert_eq!(retry_after_ms(529, &empty, 5), None);
        for status in [504u16, 520, 522, 524] {
            assert_eq!(retry_after_ms(status, &empty, 0), Some(1_000));
        }

        // Server Retry-After gets positive jitter (+0..=500ms), never negative.
        assert_eq!(
            jitter_retry_delay(
                RetryDelay {
                    delay_ms: 5_000,
                    from_server: true
                },
                1.0
            ),
            5_500
        );
        assert_eq!(
            jitter_retry_delay(
                RetryDelay {
                    delay_ms: 5_000,
                    from_server: true
                },
                0.0
            ),
            5_000
        );
        assert_eq!(
            jitter_retry_delay(
                RetryDelay {
                    delay_ms: 1_000,
                    from_server: false
                },
                1.0
            ),
            750
        );

        assert!(is_retryable_stream_error("overloaded_error: Overloaded"));
        assert!(is_retryable_stream_error("rate_limit_error: slow down"));
        assert!(is_retryable_stream_error("api_error: internal"));
        assert!(is_retryable_stream_error("server_error: try again"));
        assert!(!is_retryable_stream_error("request aborted"));
        assert!(!is_retryable_stream_error(
            "invalid_request_error: bad schema"
        ));
    }

    #[test]
    fn parse_http_date_enforces_year_bounds_and_calendar_days() {
        // Out-of-range years are rejected.
        assert_eq!(
            parse_http_date_unix_secs("Wed, 31 Dec 1969 23:59:59 GMT"),
            None
        );
        assert_eq!(
            parse_http_date_unix_secs("Sat, 01 Jan 10000 00:00:00 GMT"),
            None
        );
        assert_eq!(
            parse_http_date_unix_secs("Sat, 01 Jan 999999999 00:00:00 GMT"),
            None
        );
        assert!(parse_http_date_unix_secs("Fri, 31 Dec 9999 23:59:59 GMT").is_some());

        // Month lengths and leap-year rules are enforced.
        assert_eq!(
            parse_http_date_unix_secs("Wed, 31 Apr 2025 00:00:00 GMT"),
            None
        );
        assert_eq!(
            parse_http_date_unix_secs("Wed, 29 Feb 2023 00:00:00 GMT"),
            None
        );
        assert_eq!(
            parse_http_date_unix_secs("Mon, 29 Feb 2100 00:00:00 GMT"),
            None
        );
        assert!(parse_http_date_unix_secs("Thu, 29 Feb 2024 00:00:00 GMT").is_some());
        assert!(parse_http_date_unix_secs("Tue, 29 Feb 2000 00:00:00 GMT").is_some());
    }
}
