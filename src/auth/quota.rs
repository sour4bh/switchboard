//! Learning an account's remaining capacity from response headers.
//!
//! Anthropic reports rate-limit state on every response, so switchboard learns
//! quota passively — no polling, no extra requests. Subscription (OAuth) traffic
//! reports the 5-hour and 7-day windows Claude Max is metered on; API-key traffic
//! reports the per-minute request/token limits instead, which are not useful for
//! account selection and are ignored.

use http::HeaderMap;

use crate::auth::pool::{Quota, Window};

/// Fallback exhaustion window when a 429 carries no `retry-after`. Long enough
/// not to hammer a limited account, short enough to recover within a session.
pub const DEFAULT_BACKOFF_SEC: f64 = 300.0;

fn header_f64(headers: &HeaderMap, name: &str) -> Option<f64> {
    headers.get(name)?.to_str().ok()?.trim().parse().ok()
}

/// Parse an RFC 3339 timestamp to unix seconds without pulling in a date crate.
/// Anthropic emits `2026-07-25T12:34:56Z`.
fn parse_rfc3339(s: &str) -> Option<f64> {
    let s = s.trim();
    let bytes = s.as_bytes();
    if bytes.len() < 20 || bytes[4] != b'-' || bytes[7] != b'-' || bytes[10] != b'T' {
        return None;
    }
    let num = |range: std::ops::Range<usize>| -> Option<i64> { s.get(range)?.parse().ok() };
    let (y, mo, d) = (num(0..4)?, num(5..7)?, num(8..10)?);
    let (h, mi, sec) = (num(11..13)?, num(14..16)?, num(17..19)?);

    // Days since the unix epoch, via the standard civil-date algorithm.
    let y_adj = if mo <= 2 { y - 1 } else { y };
    let era = if y_adj >= 0 { y_adj } else { y_adj - 399 } / 400;
    let yoe = y_adj - era * 400;
    let mp = (mo + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;

    Some((days * 86_400 + h * 3_600 + mi * 60 + sec) as f64)
}

/// One window's `*-limit` / `*-remaining` / `*-reset` header trio.
fn window(headers: &HeaderMap, prefix: &str) -> Option<Window> {
    let limit = header_f64(headers, &format!("{prefix}-limit"))?;
    let remaining = header_f64(headers, &format!("{prefix}-remaining"))?;
    if limit <= 0.0 {
        return None;
    }
    let resets_at = headers
        .get(format!("{prefix}-reset"))
        .and_then(|v| v.to_str().ok())
        .and_then(parse_rfc3339)?;
    Some(Window {
        utilization: (1.0 - remaining / limit).clamp(0.0, 1.0),
        resets_at,
    })
}

/// Extract subscription quota from a response's headers, if it carried any.
///
/// Returns `None` when the response says nothing about the metered windows, so
/// callers can leave an account's existing quota alone rather than clobbering it
/// with zeros.
pub fn from_headers(headers: &HeaderMap) -> Option<Quota> {
    let quota = Quota {
        five_hour: window(headers, "anthropic-ratelimit-unified-5h"),
        seven_day: window(headers, "anthropic-ratelimit-unified-7d")
            // Some responses name the long window without a period suffix.
            .or_else(|| window(headers, "anthropic-ratelimit-unified")),
    };
    (quota.five_hour.is_some() || quota.seven_day.is_some()).then_some(quota)
}

/// When an account rate-limited now should be retried, honoring `retry-after`
/// (delta-seconds) when present.
pub fn retry_at(headers: &HeaderMap, now: f64) -> f64 {
    let delay = header_f64(headers, "retry-after")
        .filter(|d| *d >= 0.0)
        .unwrap_or(DEFAULT_BACKOFF_SEC);
    now + delay
}

#[cfg(test)]
mod tests {
    use super::*;
    use http::HeaderValue;

    fn headers(pairs: &[(&str, &str)]) -> HeaderMap {
        let mut h = HeaderMap::new();
        for (k, v) in pairs {
            h.insert(
                http::HeaderName::from_bytes(k.as_bytes()).unwrap(),
                HeaderValue::from_str(v).unwrap(),
            );
        }
        h
    }

    #[test]
    fn parses_rfc3339_against_known_epochs() {
        assert_eq!(parse_rfc3339("1970-01-01T00:00:00Z"), Some(0.0));
        assert_eq!(parse_rfc3339("2000-01-01T00:00:00Z"), Some(946_684_800.0));
        assert_eq!(parse_rfc3339("2026-07-25T00:00:00Z"), Some(1_784_937_600.0));
        // Leap day must not shift the count.
        assert_eq!(parse_rfc3339("2024-02-29T12:00:00Z"), Some(1_709_208_000.0));
    }

    #[test]
    fn rejects_malformed_timestamps() {
        for bad in [
            "",
            "nonsense",
            "2026/07/25T00:00:00Z",
            "2026-07-25",
            "abcd-ef-ghTij:kl:mnZ",
        ] {
            assert_eq!(parse_rfc3339(bad), None, "{bad}");
        }
    }

    #[test]
    fn reads_both_metered_windows() {
        let h = headers(&[
            ("anthropic-ratelimit-unified-5h-limit", "1000"),
            ("anthropic-ratelimit-unified-5h-remaining", "250"),
            (
                "anthropic-ratelimit-unified-5h-reset",
                "2026-07-25T00:00:00Z",
            ),
            ("anthropic-ratelimit-unified-7d-limit", "10000"),
            ("anthropic-ratelimit-unified-7d-remaining", "9000"),
            (
                "anthropic-ratelimit-unified-7d-reset",
                "2026-07-31T00:00:00Z",
            ),
        ]);
        let q = from_headers(&h).unwrap();
        assert_eq!(q.five_hour.unwrap().utilization, 0.75);
        assert_eq!(q.five_hour.unwrap().resets_at, 1_784_937_600.0);
        // Computed as 1 - 9000/10000, so compare with tolerance rather than
        // asserting an exact binary float.
        assert!((q.seven_day.unwrap().utilization - 0.1).abs() < 1e-9);
        // The tightest window drives selection.
        assert_eq!(q.utilization(1_784_000_000.0), 0.75);
    }

    #[test]
    fn absent_headers_yield_none_so_existing_quota_is_kept() {
        assert!(from_headers(&HeaderMap::new()).is_none());
        // API-key rate-limit headers are a different family and are ignored.
        let h = headers(&[
            ("anthropic-ratelimit-requests-limit", "50"),
            ("anthropic-ratelimit-requests-remaining", "49"),
        ]);
        assert!(from_headers(&h).is_none());
    }

    #[test]
    fn partial_trio_is_ignored() {
        // A limit with no reset time cannot be scored.
        let h = headers(&[
            ("anthropic-ratelimit-unified-5h-limit", "1000"),
            ("anthropic-ratelimit-unified-5h-remaining", "10"),
        ]);
        assert!(from_headers(&h).is_none());
    }

    #[test]
    fn zero_limit_does_not_divide_by_zero() {
        let h = headers(&[
            ("anthropic-ratelimit-unified-5h-limit", "0"),
            ("anthropic-ratelimit-unified-5h-remaining", "0"),
            (
                "anthropic-ratelimit-unified-5h-reset",
                "2026-07-25T00:00:00Z",
            ),
        ]);
        assert!(from_headers(&h).is_none());
    }

    #[test]
    fn utilization_is_clamped() {
        // A remaining count above the limit would otherwise go negative.
        let h = headers(&[
            ("anthropic-ratelimit-unified-5h-limit", "100"),
            ("anthropic-ratelimit-unified-5h-remaining", "150"),
            (
                "anthropic-ratelimit-unified-5h-reset",
                "2026-07-25T00:00:00Z",
            ),
        ]);
        assert_eq!(
            from_headers(&h).unwrap().five_hour.unwrap().utilization,
            0.0
        );
    }

    #[test]
    fn retry_after_is_honored_with_a_default_fallback() {
        assert_eq!(retry_at(&headers(&[("retry-after", "30")]), 1000.0), 1030.0);
        assert_eq!(
            retry_at(&HeaderMap::new(), 1000.0),
            1000.0 + DEFAULT_BACKOFF_SEC
        );
        // A nonsense or negative value falls back rather than moving backwards.
        assert_eq!(
            retry_at(&headers(&[("retry-after", "-5")]), 1000.0),
            1000.0 + DEFAULT_BACKOFF_SEC
        );
        assert_eq!(
            retry_at(&headers(&[("retry-after", "soon")]), 1000.0),
            1000.0 + DEFAULT_BACKOFF_SEC
        );
    }
}
