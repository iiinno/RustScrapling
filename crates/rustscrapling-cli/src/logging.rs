//! Upstream `scrapling.core.utils._utils` logging helpers (Plan G-01):
//! `setup_logger`, `set_logger` and `reset_logger`.
//!
//! Upstream configures one process-wide `logging.Logger` named "scrapling"
//! (level INFO, `[%(asctime)s] %(levelname)s: %(message)s` on stderr) and
//! keeps the logger that `log` proxies to in a `ContextVar`, so a temporary
//! logger can be installed and restored through the returned token. The port
//! keeps the same shape with the standard library only: a fixed process-wide
//! default, a thread-local override (the analogue of the context variable) and
//! a token that restores the previous level.
//!
//! `asctime` is rendered in the process's local time zone, like upstream's
//! `time.localtime` (`TZ`/`/etc/localtime`, or the Windows setting); see
//! [`timestamp`].

use std::cell::Cell;
use std::fmt::{Display, Formatter};
use std::time::{SystemTime, UNIX_EPOCH};

/// The levels upstream's `--loglevel` choice accepts (case-insensitive);
/// Python's `fatal` is an alias of `critical`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Level {
    Debug,
    Info,
    Warning,
    Error,
    Critical,
}

impl Level {
    /// `setup_logger()` sets the logger to INFO.
    pub const DEFAULT: Level = Level::Info;

    pub const fn severity(self) -> u8 {
        match self {
            Level::Debug => 10,
            Level::Info => 20,
            Level::Warning => 30,
            Level::Error => 40,
            Level::Critical => 50,
        }
    }

    /// The `%(levelname)s` of a record.
    pub const fn name(self) -> &'static str {
        match self {
            Level::Debug => "DEBUG",
            Level::Info => "INFO",
            Level::Warning => "WARNING",
            Level::Error => "ERROR",
            Level::Critical => "CRITICAL",
        }
    }

    fn from_severity(severity: u8) -> Level {
        match severity {
            0..=10 => Level::Debug,
            20 => Level::Info,
            30 => Level::Warning,
            40 => Level::Error,
            _ => Level::Critical,
        }
    }

    /// Case-insensitive lookup of the names click's `Choice` accepts.
    pub fn from_name(raw: &str) -> Option<Level> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "debug" => Some(Level::Debug),
            "info" => Some(Level::Info),
            "warning" => Some(Level::Warning),
            "error" => Some(Level::Error),
            "critical" | "fatal" => Some(Level::Critical),
            _ => None,
        }
    }
}

impl Display for Level {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Level::Debug => "debug",
            Level::Info => "info",
            Level::Warning => "warning",
            Level::Error => "error",
            Level::Critical => "critical",
        })
    }
}

/// `--loglevel` value parser, with click's choice list in the error.
pub fn parse_level(raw: &str) -> Result<Level, String> {
    Level::from_name(raw).ok_or_else(|| {
        format!("'{raw}' is not one of 'debug', 'info', 'warning', 'error', 'critical', 'fatal'")
    })
}

thread_local! {
    /// The `ContextVar` upstream keeps the current logger in.
    static SCOPED: Cell<Option<Level>> = const { Cell::new(None) };
}

/// The process-wide logger. Configured once, like upstream's `lru_cache(1)`.
#[derive(Clone, Copy, Debug)]
pub struct Logger;

/// Upstream `setup_logger()`: configure and return the process-wide logger.
/// Repeated calls return the same configuration.
pub fn setup_logger() -> Logger {
    Logger
}

impl Logger {
    /// Whether a record at `level` would be emitted now.
    pub fn enabled(&self, level: Level) -> bool {
        level.severity() >= current_level().severity()
    }

    /// Emit one record (`log.info(...)` and friends).
    pub fn log(&self, level: Level, message: impl Display) {
        if !self.enabled(level) {
            return;
        }
        eprintln!(
            "{}",
            format_line(&timestamp(SystemTime::now()), level, &message.to_string())
        );
    }
}

/// The level in force on this thread: the scoped override, else the default.
fn current_level() -> Level {
    SCOPED
        .with(Cell::get)
        .unwrap_or_else(|| Level::from_severity(Level::DEFAULT.severity()))
}

/// Token returned by [`set_logger`]; [`reset_logger`] restores what it replaced.
#[derive(Clone, Copy, Debug)]
pub struct LoggerToken {
    previous: Option<Level>,
}

/// Upstream `set_logger(logger)`: install a scoped level for this thread and
/// return the token that restores the previous one.
pub fn set_logger(level: Level) -> LoggerToken {
    setup_logger();
    LoggerToken {
        previous: SCOPED.with(|cell| cell.replace(Some(level))),
    }
}

/// Upstream `reset_logger(token)`: restore the level `set_logger` replaced.
pub fn reset_logger(token: LoggerToken) {
    SCOPED.with(|cell| cell.set(token.previous));
}

/// Emit a record through the process-wide logger.
pub fn log(level: Level, message: impl Display) {
    setup_logger().log(level, message);
}

/// Upstream's `Formatter(fmt="[%(asctime)s] %(levelname)s: %(message)s",
/// datefmt="%Y-%m-%d %H:%M:%S")`.
fn format_line(timestamp: &str, level: Level, message: &str) -> String {
    format!("[{timestamp}] {}: {message}", level.name())
}

/// `%Y-%m-%d %H:%M:%S` for a Unix timestamp, in the local time zone.
///
/// `logging.Formatter` renders `asctime` by formatting `record.created` with
/// `time.localtime`, so upstream's timestamp follows `TZ`/`/etc/localtime` on
/// Unix and the Windows time-zone setting. This port asks the C library for the
/// same broken-down local time (`localtime_r`/`localtime_s`) instead of
/// carrying a time-zone database, and only falls back to its own UTC
/// arithmetic when no C localtime exists or it rejects the timestamp.
fn timestamp(now: SystemTime) -> String {
    let seconds = now
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or(0);
    match local_fields(seconds) {
        Some(fields) => format_civil(fields),
        // No C localtime for this target, or it rejected the timestamp: keep
        // the UTC rendering rather than dropping the timestamp altogether.
        None => {
            let seconds = i64::try_from(seconds).unwrap_or(i64::MAX);
            let (days, rest) = (seconds.div_euclid(86_400), seconds.rem_euclid(86_400));
            let (year, month, day) = civil_from_days(days);
            format_civil((
                year,
                month,
                day,
                rest / 3_600,
                (rest % 3_600) / 60,
                rest % 60,
            ))
        }
    }
}

/// The `y, m, d, h, min, s` fields the `datefmt` prints.
type CivilTime = (i64, i64, i64, i64, i64, i64);

/// Upstream's `datefmt="%Y-%m-%d %H:%M:%S"`.
fn format_civil((year, month, day, hour, minute, second): CivilTime) -> String {
    format!("{year:04}-{month:02}-{day:02} {hour:02}:{minute:02}:{second:02}")
}

/// The local broken-down time the C library reports for `seconds`, as
/// `(year, month, day, hour, minute, second)`.
#[cfg(any(unix, windows))]
fn local_fields(seconds: u64) -> Option<CivilTime> {
    let tm = local_tm(seconds)?;
    Some((
        i64::from(tm.tm_year) + 1900,
        i64::from(tm.tm_mon) + 1,
        i64::from(tm.tm_mday),
        i64::from(tm.tm_hour),
        i64::from(tm.tm_min),
        i64::from(tm.tm_sec),
    ))
}

/// Targets with no C localtime keep the UTC rendering (see [`timestamp`]).
#[cfg(not(any(unix, windows)))]
fn local_fields(_seconds: u64) -> Option<CivilTime> {
    None
}

/// `localtime_r`: the same zone lookup CPython's `time.localtime` performs.
#[cfg(unix)]
fn local_tm(seconds: u64) -> Option<libc::tm> {
    let clock = libc::time_t::try_from(seconds).ok()?;
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    // SAFETY: `clock` is a live `time_t`; `tm` points at writable storage of
    // the right type, and `localtime_r` only writes through that pointer (it is
    // the reentrant form, so it keeps no global state of ours).
    let filled = unsafe { libc::localtime_r(&clock, &mut tm) };
    (!filled.is_null()).then_some(tm)
}

/// `localtime_s`: the Windows equivalent, with the MSVC argument order.
#[cfg(windows)]
fn local_tm(seconds: u64) -> Option<libc::tm> {
    let clock = libc::time_t::try_from(seconds).ok()?;
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    // SAFETY: as on Unix; `localtime_s` validates the destination buffer and
    // returns a non-zero errno instead of writing on failure.
    let err = unsafe { libc::localtime_s(&mut tm, &clock) };
    (err == 0).then_some(tm)
}

/// Howard Hinnant's `civil_from_days`: days since 1970-01-01 to a proleptic
/// Gregorian date.
fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    (if month <= 2 { y + 1 } else { y }, month, day)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    /// Upstream `setup_logger()` sets INFO and adds its handler only once, so
    /// repeated calls leave the same configuration in place.
    #[test]
    fn setup_logger_defaults_to_info_and_is_idempotent() {
        let first = setup_logger();
        assert!(first.enabled(Level::Info));
        assert!(first.enabled(Level::Warning));
        assert!(!first.enabled(Level::Debug));
        // A scoped level installed afterwards is not undone by re-configuring.
        let token = set_logger(Level::Error);
        setup_logger();
        assert_eq!(current_level(), Level::Error);
        assert!(!first.enabled(Level::Warning));
        reset_logger(token);
        assert_eq!(current_level(), Level::Info);
    }

    /// Upstream `set_logger(logger)` returns a token and `reset_logger(token)`
    /// restores the previous logger, including for nested installs.
    #[test]
    fn set_logger_and_reset_logger_restore_the_previous_level() {
        assert_eq!(current_level(), Level::Info);
        let outer = set_logger(Level::Debug);
        assert_eq!(current_level(), Level::Debug);
        let inner = set_logger(Level::Critical);
        assert_eq!(current_level(), Level::Critical);
        reset_logger(inner);
        assert_eq!(current_level(), Level::Debug);
        reset_logger(outer);
        assert_eq!(current_level(), Level::Info);
    }

    /// Upstream's format string and date format, and the accepted choice
    /// names (case-insensitive, `fatal` aliasing `critical`).
    #[test]
    fn records_use_the_upstream_formatter_and_level_names() {
        assert_eq!(
            format_line("2023-11-14 22:13:20", Level::Warning, "No match found"),
            "[2023-11-14 22:13:20] WARNING: No match found"
        );
        assert_eq!(
            format_civil((2023, 11, 14, 22, 13, 20)),
            "2023-11-14 22:13:20"
        );
        assert_eq!(format_civil((1970, 1, 1, 0, 0, 0)), "1970-01-01 00:00:00");
        assert_eq!(Level::from_name("FATAL"), Some(Level::Critical));
        assert_eq!(Level::from_name("Debug"), Some(Level::Debug));
        assert_eq!(Level::from_name("verbose"), None);
        assert!(parse_level("warning").is_ok());
        assert!(parse_level("warn").is_err());
        assert_eq!(Level::Critical.severity(), 50);
        assert_eq!(Level::Critical.to_string(), "critical");
    }

    /// `asctime` is built from the C library's broken-down *local* time, not
    /// from UTC arithmetic: on any machine whose zone is not UTC the two differ.
    /// The zone values themselves are pinned in `tests/upstream_cli_parity.rs`,
    /// which gives the child process its own `TZ`.
    #[cfg(any(unix, windows))]
    #[test]
    fn timestamp_is_rendered_from_the_local_time_zone() {
        let instant = UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        let fields = local_fields(1_700_000_000).expect("localtime rejected the timestamp");
        assert_eq!(timestamp(instant), format_civil(fields));
    }
}
