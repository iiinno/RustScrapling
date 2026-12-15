//! Zero-allocation RFC 9110 / RFC 7231 `Retry-After` parser and jittered
//! exponential backoff calculator.
//!
//! Supports both `delay-seconds` (`Retry-After: 120`) and all three HTTP-date
//! formats mandated by RFC 9110 §5.6.7 / RFC 7231 §7.1.1.1:
//! - IMF-fixdate: `Sun, 06 Nov 1994 08:49:37 GMT`
//! - Obsolete RFC 850: `Sunday, 06-Nov-94 08:49:37 GMT`
//! - ANSI C `asctime()`: `Sun Nov  6 08:49:37 1994`
//!
//! All parsing operates directly on `&[u8]` without heap allocations.

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use wreq::header::{HeaderMap, RETRY_AFTER};

/// Parsed representation of an HTTP `Retry-After` header value.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RetryAfterValue {
    /// Non-negative integer delta in seconds (`Retry-After: 120`).
    DeltaSeconds(u64),
    /// Absolute UTC Unix timestamp in seconds parsed from an HTTP-date.
    HttpDateUnix(u64),
}

impl RetryAfterValue {
    /// Convert this parsed value into a relative wait duration given the
    /// current UTC Unix timestamp (`now_unix`).
    ///
    /// Past HTTP-dates saturate to [`Duration::ZERO`].
    #[inline]
    pub fn to_duration(self, now_unix: u64) -> Duration {
        match self {
            Self::DeltaSeconds(secs) => Duration::from_secs(secs),
            Self::HttpDateUnix(target) => Duration::from_secs(target.saturating_sub(now_unix)),
        }
    }
}

/// Policy governing jittered exponential backoff and `Retry-After` clamping.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RetryBackoffPolicy {
    /// Initial backoff duration for attempt 1 (e.g., 50ms).
    pub base_delay: Duration,
    /// Upper bound for computed exponential backoff (without `Retry-After`).
    pub max_delay: Duration,
    /// Upper bound applied to server-supplied `Retry-After` values so a
    /// misconfigured or hostile server cannot stall a worker indefinitely.
    pub max_retry_after: Duration,
    /// Symmetric jitter fraction in `[0.0, 1.0]` applied to exponential
    /// backoff (e.g. `0.25` produces delays in `[0.75 * d, 1.0 * d]` to avoid
    /// synchronized retry storms while staying strictly within `max_delay`).
    pub jitter_ratio: f64,
}

impl Default for RetryBackoffPolicy {
    fn default() -> Self {
        Self {
            base_delay: Duration::from_millis(50),
            max_delay: Duration::from_secs(30),
            max_retry_after: Duration::from_secs(60),
            jitter_ratio: 0.25,
        }
    }
}

impl RetryBackoffPolicy {
    /// Compute the delay before retrying after `attempt` (1-indexed), honoring
    /// an optional server-supplied `retry_after` duration when present.
    #[inline]
    pub fn compute_delay(&self, attempt: u32, retry_after: Option<Duration>) -> Duration {
        self.compute_delay_with_seed(attempt, retry_after, next_jitter_u64())
    }

    /// Deterministic variant of [`Self::compute_delay`] for reproducible tests
    /// and benchmarks.
    #[inline]
    pub fn compute_delay_with_seed(
        &self,
        attempt: u32,
        retry_after: Option<Duration>,
        seed: u64,
    ) -> Duration {
        if let Some(server_delay) = retry_after {
            let clamped = server_delay.min(self.max_retry_after);
            // Add a tiny positive spread (up to 5% capped at 250ms) when the
            // server requests a non-zero wait so concurrent workers do not wake
            // up on the exact same millisecond.
            if clamped.is_zero() || self.jitter_ratio <= 0.0 {
                return clamped;
            }
            let spread_ms = ((clamped.as_millis() as u64) / 20).min(250);
            if spread_ms == 0 {
                return clamped;
            }
            let extra_ms = splitmix64(seed) % (spread_ms + 1);
            return clamped
                .saturating_add(Duration::from_millis(extra_ms))
                .min(self.max_retry_after);
        }

        let shift = attempt.saturating_sub(1).min(20);
        let base_us = self.base_delay.as_micros().min(u64::MAX as u128) as u64;
        let max_us = self.max_delay.as_micros().min(u64::MAX as u128) as u64;
        let exp_us = base_us.saturating_mul(1u64 << shift).min(max_us);
        if exp_us == 0 {
            return Duration::ZERO;
        }
        let ratio = self.jitter_ratio.clamp(0.0, 1.0);
        if ratio == 0.0 {
            return Duration::from_micros(exp_us);
        }
        // Equal-style jitter within [(1 - ratio) * exp_us, exp_us].
        let jitter_span = ((exp_us as f64) * ratio) as u64;
        if jitter_span == 0 {
            return Duration::from_micros(exp_us);
        }
        let floor_us = exp_us.saturating_sub(jitter_span);
        let offset = splitmix64(seed) % (jitter_span.saturating_add(1));
        Duration::from_micros(floor_us.saturating_add(offset))
    }
}

/// Current UTC Unix timestamp in seconds.
#[inline]
pub fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

/// Parse an HTTP `Retry-After` header byte slice with zero heap allocations.
///
/// Accepts both `delay-seconds` and RFC 9110 / RFC 7231 HTTP-date values.
/// Returns `None` if the header value is malformed or empty.
#[inline]
pub fn parse_retry_after_bytes(raw: &[u8], now_unix: u64) -> Option<Duration> {
    parse_retry_after_value(raw, now_unix).map(|v| v.to_duration(now_unix))
}

/// Parse an HTTP `Retry-After` string slice with zero heap allocations.
#[inline]
pub fn parse_retry_after(raw: &str, now_unix: u64) -> Option<Duration> {
    parse_retry_after_bytes(raw.as_bytes(), now_unix)
}

/// Extract and parse `Retry-After` directly from a `wreq::header::HeaderMap`
/// without allocating.
#[inline]
pub fn parse_retry_after_from_headers(headers: &HeaderMap, now_unix: u64) -> Option<Duration> {
    let value = headers.get(RETRY_AFTER)?;
    parse_retry_after_bytes(value.as_bytes(), now_unix)
}

/// Extract and parse `Retry-After` from `(name, value)` response header pairs
/// without allocating.
#[inline]
pub fn parse_retry_after_from_pairs(
    headers: &[(String, String)],
    now_unix: u64,
) -> Option<Duration> {
    for (name, value) in headers {
        if name.eq_ignore_ascii_case("retry-after") {
            return parse_retry_after_bytes(value.as_bytes(), now_unix);
        }
    }
    None
}

/// Parse a `Retry-After` header into its typed [`RetryAfterValue`] without
/// allocating.
#[inline]
pub fn parse_retry_after_value(raw: &[u8], now_unix: u64) -> Option<RetryAfterValue> {
    let trimmed = trim_ascii_ows(raw);
    if trimmed.is_empty() {
        return None;
    }
    // Fast path: delta-seconds starts with an ASCII digit.
    if trimmed[0].is_ascii_digit() {
        return parse_u64_ascii(trimmed).map(RetryAfterValue::DeltaSeconds);
    }
    parse_http_date_unix(trimmed, now_unix).map(RetryAfterValue::HttpDateUnix)
}

/// Parse an RFC 9110 §5.6.7 / RFC 7231 §7.1.1.1 HTTP-date byte slice into a
/// UTC Unix timestamp (seconds since 1970-01-01T00:00:00Z) with zero
/// allocations.
pub fn parse_http_date_unix(raw: &[u8], now_unix: u64) -> Option<u64> {
    let bytes = trim_ascii_ows(raw);
    if bytes.len() < 24 || bytes.len() > 40 {
        return None;
    }

    // Format 1 (preferred): IMF-fixdate
    //   "Sun, 06 Nov 1994 08:49:37 GMT" (29 bytes)
    if bytes.len() == 29 && bytes[3] == b',' && bytes[4] == b' ' {
        return parse_imf_fixdate(bytes);
    }

    // Format 2: Obsolete RFC 850
    //   "Sunday, 06-Nov-94 08:49:37 GMT"
    if let Some(comma) = bytes.iter().position(|&b| b == b',') {
        if comma >= 3 {
            let rest = trim_ascii_ows(&bytes[comma + 1..]);
            // Try IMF-fixdate with relaxed spacing or RFC 850.
            if rest.len() == 24 && rest[2] == b' ' && rest[6] == b' ' {
                return parse_imf_body(rest);
            }
            return parse_rfc850_body(rest, now_unix);
        }
        return None;
    }

    // Format 3: ANSI C asctime()
    //   "Sun Nov  6 08:49:37 1994" (24 bytes)
    parse_asctime(bytes)
}

/// Parse `"Sun, 06 Nov 1994 08:49:37 GMT"`.
#[inline]
fn parse_imf_fixdate(b: &[u8]) -> Option<u64> {
    if !is_day_name3(&b[0..3]) {
        return None;
    }
    parse_imf_body(&b[5..])
}

/// Parse `"06 Nov 1994 08:49:37 GMT"` (24 bytes).
#[inline]
fn parse_imf_body(b: &[u8]) -> Option<u64> {
    if b.len() != 24
        || b[2] != b' '
        || b[6] != b' '
        || b[11] != b' '
        || b[14] != b':'
        || b[17] != b':'
        || b[20] != b' '
        || !eq_ascii_ci(&b[21..24], b"GMT")
    {
        return None;
    }
    let day = parse_2digits(b[0], b[1])?;
    let month = parse_month3(&b[3..6])?;
    let year = parse_4digits(&b[7..11])?;
    let hour = parse_2digits(b[12], b[13])?;
    let minute = parse_2digits(b[15], b[16])?;
    let second = parse_2digits(b[18], b[19])?;
    civil_to_unix(year, month, day, hour, minute, second)
}

/// Parse `"06-Nov-94 08:49:37 GMT"` (22 bytes) using RFC 9110 §5.6.7 two-digit
/// year resolution relative to `now_unix`.
#[inline]
fn parse_rfc850_body(b: &[u8], now_unix: u64) -> Option<u64> {
    if b.len() != 22
        || b[2] != b'-'
        || b[6] != b'-'
        || b[9] != b' '
        || b[12] != b':'
        || b[15] != b':'
        || b[18] != b' '
        || !eq_ascii_ci(&b[19..22], b"GMT")
    {
        return None;
    }
    let day = parse_2digits(b[0], b[1])?;
    let month = parse_month3(&b[3..6])?;
    let yy = parse_2digits(b[7], b[8])? as i32;
    let current_year = year_from_unix(now_unix);
    let century = (current_year / 100) * 100;
    let mut year = century + yy;
    // RFC 9110 §5.6.7: if the interpreted year appears to be more than 50 years
    // in the future, use the most recent year in the past with the same last
    // two digits.
    if year > current_year + 50 {
        year -= 100;
    } else if year < current_year - 50 {
        year += 100;
    }
    let hour = parse_2digits(b[10], b[11])?;
    let minute = parse_2digits(b[13], b[14])?;
    let second = parse_2digits(b[16], b[17])?;
    civil_to_unix(year, month, day, hour, minute, second)
}

/// Parse `"Sun Nov  6 08:49:37 1994"` (24 bytes).
#[inline]
fn parse_asctime(b: &[u8]) -> Option<u64> {
    if b.len() != 24
        || !is_day_name3(&b[0..3])
        || b[3] != b' '
        || b[7] != b' '
        || b[10] != b' '
        || b[13] != b':'
        || b[16] != b':'
        || b[19] != b' '
    {
        return None;
    }
    let month = parse_month3(&b[4..7])?;
    let day = if b[8] == b' ' {
        parse_1digit(b[9])?
    } else {
        parse_2digits(b[8], b[9])?
    };
    let hour = parse_2digits(b[11], b[12])?;
    let minute = parse_2digits(b[14], b[15])?;
    let second = parse_2digits(b[17], b[18])?;
    let year = parse_4digits(&b[20..24])?;
    civil_to_unix(year, month, day, hour, minute, second)
}

#[inline]
fn trim_ascii_ows(mut b: &[u8]) -> &[u8] {
    while let Some(&first) = b.first() {
        if first == b' ' || first == b'\t' {
            b = &b[1..];
        } else {
            break;
        }
    }
    while let Some(&last) = b.last() {
        if last == b' ' || last == b'\t' {
            b = &b[..b.len() - 1];
        } else {
            break;
        }
    }
    b
}

#[inline]
fn parse_u64_ascii(b: &[u8]) -> Option<u64> {
    if b.is_empty() {
        return None;
    }
    let mut acc: u64 = 0;
    for &c in b {
        if !c.is_ascii_digit() {
            return None;
        }
        acc = acc.checked_mul(10)?.checked_add((c - b'0') as u64)?;
    }
    Some(acc)
}

#[inline]
fn parse_1digit(c: u8) -> Option<u8> {
    if c.is_ascii_digit() {
        Some(c - b'0')
    } else {
        None
    }
}

#[inline]
fn parse_2digits(a: u8, b: u8) -> Option<u8> {
    if a.is_ascii_digit() && b.is_ascii_digit() {
        Some((a - b'0') * 10 + (b - b'0'))
    } else {
        None
    }
}

#[inline]
fn parse_4digits(b: &[u8]) -> Option<i32> {
    if b.len() != 4 || !b.iter().all(u8::is_ascii_digit) {
        return None;
    }
    let y = ((b[0] - b'0') as i32) * 1000
        + ((b[1] - b'0') as i32) * 100
        + ((b[2] - b'0') as i32) * 10
        + ((b[3] - b'0') as i32);
    Some(y)
}

#[inline]
fn eq_ascii_ci(a: &[u8], b: &[u8]) -> bool {
    a.eq_ignore_ascii_case(b)
}

#[inline]
fn is_day_name3(b: &[u8]) -> bool {
    if b.len() != 3 {
        return false;
    }
    let lower = [
        b[0].to_ascii_lowercase(),
        b[1].to_ascii_lowercase(),
        b[2].to_ascii_lowercase(),
    ];
    matches!(
        &lower,
        b"mon" | b"tue" | b"wed" | b"thu" | b"fri" | b"sat" | b"sun"
    )
}

#[inline]
fn parse_month3(b: &[u8]) -> Option<u8> {
    if b.len() != 3 {
        return None;
    }
    let lower = [
        b[0].to_ascii_lowercase(),
        b[1].to_ascii_lowercase(),
        b[2].to_ascii_lowercase(),
    ];
    match &lower {
        b"jan" => Some(1),
        b"feb" => Some(2),
        b"mar" => Some(3),
        b"apr" => Some(4),
        b"may" => Some(5),
        b"jun" => Some(6),
        b"jul" => Some(7),
        b"aug" => Some(8),
        b"sep" => Some(9),
        b"oct" => Some(10),
        b"nov" => Some(11),
        b"dec" => Some(12),
        _ => None,
    }
}

#[inline]
fn is_leap_year(year: i32) -> bool {
    (year % 4 == 0 && year % 100 != 0) || (year % 400 == 0)
}

#[inline]
fn days_in_month(year: i32, month: u8) -> u8 {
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

/// Howard Hinnant's O(1) civil-date to days-since-1970-01-01 algorithm.
#[inline]
fn days_from_civil(year: i32, month: u8, day: u8) -> i64 {
    let y = (year as i64) - i64::from(month <= 2);
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = (y - era * 400) as u64; // [0, 399]
    let m = month as u64;
    let d = day as u64;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1; // [0, 365]
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy; // [0, 146096]
    era * 146_097 + (doe as i64) - 719_468
}

/// Extract civil year from Unix timestamp using Howard Hinnant's inverse formula.
#[inline]
fn year_from_unix(unix_secs: u64) -> i32 {
    let z = (unix_secs / 86_400) as i64 + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (y + i64::from(m <= 2)) as i32
}

#[inline]
fn civil_to_unix(year: i32, month: u8, day: u8, hour: u8, minute: u8, second: u8) -> Option<u64> {
    if year < 1970 || !(1..=12).contains(&month) {
        return None;
    }
    let max_day = days_in_month(year, month);
    if day < 1 || day > max_day || hour > 23 || minute > 59 || second > 60 {
        return None;
    }
    // RFC 9110 permits leap second `60`; clamp to 59 for POSIX Unix time.
    let sec = second.min(59) as i64;
    let days = days_from_civil(year, month, day);
    if days < 0 {
        return None;
    }
    let total = days
        .checked_mul(86_400)?
        .checked_add((hour as i64) * 3_600)?
        .checked_add((minute as i64) * 60)?
        .checked_add(sec)?;
    u64::try_from(total).ok()
}

/// Fast lock-free jitter seed generator (zero heap allocations).
#[inline]
fn next_jitter_u64() -> u64 {
    static COUNTER: AtomicU64 = AtomicU64::new(0x9E37_79B9_7F4A_7C15);
    let c = COUNTER.fetch_add(0x9E37_79B9_7F4A_7C15, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .subsec_nanos() as u64;
    splitmix64(c ^ (nanos.wrapping_mul(0xBF58_476D_1CE4_E5B9)))
}

#[inline]
fn splitmix64(mut x: u64) -> u64 {
    x = x.wrapping_add(0x9E37_79B9_7F4A_7C15);
    x = (x ^ (x >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    x ^ (x >> 31)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_delta_seconds_zero_alloc() {
        assert_eq!(
            parse_retry_after("120", 1_700_000_000),
            Some(Duration::from_secs(120))
        );
        assert_eq!(
            parse_retry_after("  0\t", 1_700_000_000),
            Some(Duration::ZERO)
        );
        assert_eq!(parse_retry_after("-5", 1_700_000_000), None);
        assert_eq!(parse_retry_after("12.5", 1_700_000_000), None);
        assert_eq!(parse_retry_after("", 1_700_000_000), None);
        assert_eq!(parse_retry_after("   ", 1_700_000_000), None);
    }

    #[test]
    fn parses_imf_fixdate_rfc7231() {
        // Sun, 06 Nov 1994 08:49:37 GMT == 784111777
        assert_eq!(
            parse_http_date_unix(b"Sun, 06 Nov 1994 08:49:37 GMT", 784_111_700),
            Some(784_111_777)
        );
        assert_eq!(
            parse_retry_after("Sun, 06 Nov 1994 08:49:37 GMT", 784_111_700),
            Some(Duration::from_secs(77))
        );
        // Past date saturates to 0s (valid header, retry immediately).
        assert_eq!(
            parse_retry_after("Sun, 06 Nov 1994 08:49:37 GMT", 784_112_000),
            Some(Duration::ZERO)
        );
        // Leap day 2024-02-29T12:00:00Z == 1709208000
        assert_eq!(
            parse_http_date_unix(b"Thu, 29 Feb 2024 12:00:00 GMT", 1_709_200_000),
            Some(1_709_208_000)
        );
        // Non-leap day 2023-02-29 must be rejected.
        assert_eq!(
            parse_http_date_unix(b"Wed, 29 Feb 2023 12:00:00 GMT", 1_700_000_000),
            None
        );
    }

    #[test]
    fn parses_rfc850_and_asctime_dates() {
        // RFC 850: Sunday, 06-Nov-94 08:49:37 GMT (in 1994 -> 784111777)
        assert_eq!(
            parse_http_date_unix(b"Sunday, 06-Nov-94 08:49:37 GMT", 784_111_700),
            Some(784_111_777)
        );
        // ANSI C asctime: Sun Nov  6 08:49:37 1994
        assert_eq!(
            parse_http_date_unix(b"Sun Nov  6 08:49:37 1994", 784_111_700),
            Some(784_111_777)
        );
        // Two-digit day in asctime: Wed Dec 15 02:50:20 2026
        let ts = parse_http_date_unix(b"Tue Dec 15 02:50:20 2026", 1_797_300_000)
            .expect("valid asctime");
        assert_eq!(ts, 1_797_303_020);
    }

    #[test]
    fn backoff_policy_honors_retry_after_and_jitter_bounds() {
        let policy = RetryBackoffPolicy {
            base_delay: Duration::from_millis(100),
            max_delay: Duration::from_secs(5),
            max_retry_after: Duration::from_secs(10),
            jitter_ratio: 0.25,
        };
        // Exponential attempt 1 -> [75ms, 100ms]
        for seed in 0..64 {
            let d = policy.compute_delay_with_seed(1, None, seed);
            assert!(d >= Duration::from_millis(75) && d <= Duration::from_millis(100));
        }
        // Exponential attempt 4 -> 800ms -> [600ms, 800ms]
        for seed in 0..64 {
            let d = policy.compute_delay_with_seed(4, None, seed);
            assert!(d >= Duration::from_millis(600) && d <= Duration::from_millis(800));
        }
        // Retry-After clamped to max_retry_after
        let clamped = policy.compute_delay_with_seed(1, Some(Duration::from_secs(999)), 42);
        assert_eq!(clamped, Duration::from_secs(10));
        // Retry-After respected when below cap
        let honored = policy.compute_delay_with_seed(1, Some(Duration::from_secs(3)), 42);
        assert!(honored >= Duration::from_secs(3) && honored <= Duration::from_millis(3150));
    }
}
