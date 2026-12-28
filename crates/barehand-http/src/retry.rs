//! Retry classification and polite waits for congested networks.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use barehand_core::time::days_from_civil;

/// A bounded exponential-backoff policy.
#[derive(Debug, Clone, Copy)]
pub struct RetryPolicy {
    /// Total attempts, including the first. A value of 1 disables retries.
    pub max_attempts: u32,
    /// Wait before the second attempt.
    pub base_delay: Duration,
    /// Upper bound on any computed wait.
    pub max_delay: Duration,
    /// Upper bound on a server's `Retry-After`.
    pub retry_after_cap: Duration,
    /// Whether to add jitter to exponential waits.
    pub jitter: bool,
}

impl Default for RetryPolicy {
    fn default() -> Self {
        Self {
            max_attempts: 8,
            base_delay: Duration::from_millis(700),
            max_delay: Duration::from_secs(60),
            retry_after_cap: Duration::from_secs(300),
            jitter: true,
        }
    }
}

impl RetryPolicy {
    /// The wait before retry number `retry_index` (0 for the first retry), or None when another
    /// attempt is not allowed. `retry_after` is the provider header, already parsed.
    pub fn delay(&self, retry_index: u32, retry_after: Option<Duration>) -> Option<Duration> {
        if retry_index >= self.max_attempts.saturating_sub(1) {
            return None;
        }
        if let Some(server) = retry_after {
            return Some(server.min(self.retry_after_cap));
        }
        let shift = retry_index.min(20);
        let base_ms = self.base_delay.as_millis().min(u128::from(u64::MAX)) as u64;
        let factor = 1u64 << shift;
        let exponential = base_ms
            .saturating_mul(factor)
            .min(self.max_delay.as_millis().min(u128::from(u64::MAX)) as u64);
        let wait = if self.jitter {
            // 50%..100% of the exponential wait, seeded by the clock. The exact value is not
            // security-sensitive; it exists so a fleet of retries does not synchronise.
            let seed = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos() as u64)
                .unwrap_or(0);
            let frac = (seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407) >> 32) & 0xFFFF;
            let half = 50 + ((frac * 50) / 0xFFFF);
            exponential / 100 * half + exponential % 100 * half / 100
        } else {
            exponential
        };
        Some(Duration::from_millis(wait))
    }
}

/// Whether an HTTP status is worth retrying.
pub fn is_retryable_status(status: u16) -> bool {
    matches!(status, 408 | 409 | 425 | 429) || (500..600).contains(&status)
}

/// Parse a `Retry-After` header: either whole seconds or an HTTP-date. Returns `None` for a missing,
/// malformed or past value. Valid delays saturate at one year.
pub fn parse_retry_after(value: &str, now_unix: u64) -> Option<Duration> {
    let value = value.trim();
    if value.is_empty() {
        return None;
    }
    if value.bytes().all(|b| b.is_ascii_digit()) {
        // Decimal overflow is necessarily above the cap, but leading zeroes don't
        // change a short delay (or turn a zero into the maximum backoff).
        let seconds = value.parse::<u64>().unwrap_or(u64::MAX);
        return Some(Duration::from_secs(seconds.min(86_400 * 365)));
    }
    if value.len() > 64 {
        return None;
    }
    let at = parse_http_date(value)?;
    if at <= now_unix {
        return None;
    }
    Some(Duration::from_secs(at.saturating_sub(now_unix).min(86_400 * 365)))
}

fn parse_http_date(value: &str) -> Option<u64> {
    // IMF-fixdate, RFC 850, asctime. Fixed-size arrays bound malformed-field work and avoid
    // allocating collections for a single congestion hint.
    if let Some(rest) = value.split_once(", ").map(|(_, rest)| rest) {
        if let Some([day, month, year, time, "GMT"]) = fields(rest.split_whitespace()) {
            let (hour, minute, second) = parse_hms(time)?;
            return civil_seconds(
                year.parse().ok()?,
                month_number(month)?,
                day.parse().ok()?,
                hour,
                minute,
                second,
            );
        }
        if let Some([date, time, "GMT"]) = fields(rest.split_whitespace()) {
            let [day, month, year] = fields(date.split('-'))?;
            let mut year_value: i64 = year.parse().ok()?;
            if year.len() == 2 {
                year_value += if year_value >= 70 { 1900 } else { 2000 };
            }
            let (hour, minute, second) = parse_hms(time)?;
            return civil_seconds(
                year_value,
                month_number(month)?,
                day.parse().ok()?,
                hour,
                minute,
                second,
            );
        }
    }
    let [weekday, month, day, time, year] = fields(value.split_whitespace())?;
    if weekday.len() != 3 {
        return None;
    }
    let (hour, minute, second) = parse_hms(time)?;
    civil_seconds(
        year.parse().ok()?,
        month_number(month)?,
        day.parse().ok()?,
        hour,
        minute,
        second,
    )
}

fn fields<'a, const N: usize>(mut parts: impl Iterator<Item = &'a str>) -> Option<[&'a str; N]> {
    let mut result = [""; N];
    for field in &mut result {
        *field = parts.next()?;
    }
    parts.next().is_none().then_some(result)
}

fn parse_hms(text: &str) -> Option<(u32, u32, u32)> {
    let mut parts = text.split(':');
    let hour: u32 = parts.next()?.parse().ok()?;
    let minute: u32 = parts.next()?.parse().ok()?;
    let second: u32 = parts.next()?.parse().ok()?;
    if parts.next().is_some() || hour > 23 || minute > 59 || second > 60 {
        return None;
    }
    Some((hour, minute, second))
}

fn civil_seconds(year: i64, month: u32, day: u32, hour: u32, minute: u32, second: u32) -> Option<u64> {
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) || !(1970..=9999).contains(&year) {
        return None;
    }
    let leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
    let last_day = match month {
        2 => {
            if leap {
                29
            } else {
                28
            }
        }
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    };
    if day > last_day {
        return None;
    }
    let days = days_from_civil(year, month, day);
    if days < 0 {
        return None;
    }
    Some(days as u64 * 86_400 + hour as u64 * 3600 + minute as u64 * 60 + second as u64)
}

fn month_number(name: &str) -> Option<u32> {
    let index = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ]
    .iter()
    .position(|m| name.eq_ignore_ascii_case(m))?;
    Some(index as u32 + 1)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retry_after_seconds_are_bounded() {
        assert_eq!(parse_retry_after("17", 0), Some(Duration::from_secs(17)));
        assert_eq!(parse_retry_after("0", 0), Some(Duration::from_secs(0)));
        assert_eq!(
            parse_retry_after("0000000000000000000000017", 0),
            Some(Duration::from_secs(17))
        );
        assert_eq!(parse_retry_after("00000000000000000", 0), Some(Duration::ZERO));
        assert_eq!(parse_retry_after("1e21", 0), None);
        assert_eq!(parse_retry_after("-4", 0), None);
        assert_eq!(
            parse_retry_after("999999999999999999999999999", 0),
            Some(Duration::from_secs(86_400 * 365))
        );
    }

    #[test]
    fn retry_after_http_dates_are_understood() {
        let now = 784_111_777; // Sun, 06 Nov 1994 08:49:37 GMT
        assert_eq!(
            parse_retry_after("Sun, 06 Nov 1994 08:49:37 GMT", now - 10),
            Some(Duration::from_secs(10))
        );
        assert_eq!(parse_retry_after("Sun, 06 Nov 1994 08:49:37 GMT", now + 10), None);
        assert_eq!(
            parse_retry_after("Sunday, 06-Nov-94 08:49:37 GMT", now - 1),
            Some(Duration::from_secs(1))
        );
        assert_eq!(
            parse_retry_after("Sun Nov  6 08:49:37 1994", now - 1),
            Some(Duration::from_secs(1))
        );
    }

    #[test]
    fn retryable_statuses_cover_congestion_and_overload() {
        for status in [408, 409, 425, 429, 500, 502, 503, 504, 529] {
            assert!(is_retryable_status(status), "{status}");
        }
        for status in [200, 400, 401, 403, 404, 422] {
            assert!(!is_retryable_status(status), "{status}");
        }
    }

    #[test]
    fn backoff_is_bounded_and_respects_retry_after() {
        let policy = RetryPolicy {
            max_attempts: 5,
            base_delay: Duration::from_secs(1),
            max_delay: Duration::from_secs(5),
            retry_after_cap: Duration::from_secs(30),
            jitter: false,
        };
        assert_eq!(policy.delay(0, None), Some(Duration::from_secs(1)));
        assert_eq!(policy.delay(1, None), Some(Duration::from_secs(2)));
        assert_eq!(policy.delay(2, None), Some(Duration::from_secs(4)));
        assert_eq!(policy.delay(3, None), Some(Duration::from_secs(5)));
        assert_eq!(policy.delay(4, None), None);
        assert_eq!(
            policy.delay(3, Some(Duration::from_secs(120))),
            Some(Duration::from_secs(30))
        );
    }

    #[test]
    fn jitter_stays_in_its_band() {
        let policy = RetryPolicy {
            jitter: true,
            base_delay: Duration::from_millis(1000),
            max_delay: Duration::from_secs(60),
            max_attempts: 10,
            retry_after_cap: Duration::from_secs(300),
        };
        for _ in 0..20 {
            let delay = policy.delay(2, None).unwrap();
            assert!(delay >= Duration::from_secs(2), "{delay:?}");
            assert!(delay <= Duration::from_secs(4), "{delay:?}");
        }
    }
    #[test]
    fn extreme_retry_indices_and_durations_do_not_overflow() {
        let policy = RetryPolicy {
            max_attempts: u32::MAX,
            base_delay: Duration::MAX,
            max_delay: Duration::MAX,
            jitter: false,
            ..RetryPolicy::default()
        };
        assert_eq!(policy.delay(u32::MAX, None), None);
        assert_eq!(policy.delay(0, None), Some(Duration::from_millis(u64::MAX)));
        let zero = RetryPolicy {
            max_delay: Duration::ZERO,
            ..policy
        };
        assert_eq!(zero.delay(0, None), Some(Duration::ZERO));
    }

    #[test]
    fn retry_after_rejects_impossible_calendar_dates_and_oversized_fields() {
        for value in [
            "Sun, 31 Feb 2026 08:49:37 GMT",
            "Sun, 31 Apr 2026 08:49:37 GMT",
            "Sun, 29 Feb 2100 08:49:37 GMT",
            "Sun, 06 Nov 2026 24:49:37 GMT",
        ] {
            assert_eq!(parse_retry_after(value, 0), None, "{value}");
        }
        assert!(parse_retry_after("Sun, 29 Feb 2024 08:49:37 GMT", 0).is_some());
        assert_eq!(parse_retry_after(&"Sun, ".repeat(10_000), 0), None);
    }
}
