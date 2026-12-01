//! The UTC timestamp shape upstream reports for `datetime.isoformat()`.

use std::time::UNIX_EPOCH;

/// Upstream `SessionEntry.created_at` (`scrapling/core/ai/server.py`) is
/// `datetime.now(timezone.utc).isoformat()`: an ISO 8601 UTC timestamp with
/// microsecond precision. The crate no longer depends on `chrono`, so the same
/// shape is formatted straight from the system clock.
pub(super) fn rfc3339_micros_now() -> String {
    rfc3339_micros(std::time::SystemTime::now())
}

pub(super) fn rfc3339_micros(at: std::time::SystemTime) -> String {
    let since = at.duration_since(UNIX_EPOCH).unwrap_or_default();
    let days = i64::try_from(since.as_secs() / 86_400).unwrap_or(i64::MAX);
    let seconds_of_day = since.as_secs() % 86_400;
    let (year, month, day) = civil_from_days(days);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}.{:06}+00:00",
        seconds_of_day / 3_600,
        (seconds_of_day % 3_600) / 60,
        seconds_of_day % 60,
        since.subsec_micros()
    )
}

/// Howard Hinnant's `civil_from_days`: turn days since 1970-01-01 into a
/// proleptic Gregorian date, without a calendar dependency.
pub(super) fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let shifted = days + 719_468;
    let era = if shifted >= 0 {
        shifted
    } else {
        shifted - 146_096
    } / 146_097;
    let day_of_era = shifted - era * 146_097;
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_index = (5 * day_of_year + 2) / 153;
    let day = u32::try_from(day_of_year - (153 * month_index + 2) / 5 + 1).unwrap_or(1);
    let month = u32::try_from(if month_index < 10 {
        month_index + 3
    } else {
        month_index - 9
    })
    .unwrap_or(1);
    let year = year_of_era + era * 400 + i64::from(month <= 2);
    (year, month, day)
}
