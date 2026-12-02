//! Upstream `Spider.__init__`'s logger (G-01 `Spider.__init__`).
//!
//! Upstream builds one logger per spider and attaches three handlers to it:
//!
//! * `LogCounterHandler`, which counts records per level (the counting lives in
//!   `TemplateBase::record_log`, because Rust has no `logging.Handler`),
//! * a `StreamHandler` (stderr),
//! * a `FileHandler` when `log_file` is set; its parent directories are
//!   created first.
//!
//! All handlers share
//! `logging_format = "[%(asctime)s]:({spider_name}) %(levelname)s: %(message)s"`
//! and `logging_date_format = "%Y-%m-%d %H:%M:%S"`, and the logger's level is
//! `logging_level` (default `logging.DEBUG`). Records below that level are
//! dropped, like `Logger.log` does.
//!
//! `asctime` is rendered in the process's local time zone, like upstream's
//! `time.localtime`; [`crate::logging::format_timestamp`] asks the C library for
//! the broken-down local time (`localtime_r`/`localtime_s`) and only falls back
//! to its own UTC arithmetic when no C localtime exists or it rejects the
//! timestamp. The CLI's `setup_logger` renders its `asctime` from the same
//! helpers ([`CivilTime`], [`local_fields`], [`civil_from_days`]) instead of
//! keeping a second copy.
//!
//! A write failure is not fatal, like upstream's `Handler.handleError`: the
//! crawl keeps running instead of failing on a logging problem. Configuration
//! errors (unknown placeholder, unreadable log file) are typed and reported
//! from [`SpiderLogger::new`], so a broken `logging_format` never silently
//! loses records.

use std::fmt::{Display, Formatter, Write as _};
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

/// Upstream `Spider.logging_format`.
pub const DEFAULT_LOGGING_FORMAT: &str = "[%(asctime)s]:({spider_name}) %(levelname)s: %(message)s";
/// Upstream `Spider.logging_date_format`.
pub const DEFAULT_DATE_FORMAT: &str = "%Y-%m-%d %H:%M:%S";

/// A Python logging level, as `Spider.logging_level` names it.
///
/// Upstream stores `logging.DEBUG` (10) and friends; the names and their
/// severities are identical, so a configuration can use either.
#[derive(Clone, Copy, Debug, Default, Eq, Ord, PartialEq, PartialOrd)]
pub enum SpiderLogLevel {
    /// `logging.DEBUG`; upstream's default for `Spider.logging_level`.
    #[default]
    Debug,
    /// `logging.INFO`.
    Info,
    /// `logging.WARNING`.
    Warning,
    /// `logging.ERROR`.
    Error,
    /// `logging.CRITICAL` (Python's `FATAL` alias).
    Critical,
}

impl SpiderLogLevel {
    /// `record.levelno`.
    pub const fn severity(self) -> u8 {
        match self {
            Self::Debug => 10,
            Self::Info => 20,
            Self::Warning => 30,
            Self::Error => 40,
            Self::Critical => 50,
        }
    }

    /// `%(levelname)s`.
    pub const fn name(self) -> &'static str {
        match self {
            Self::Debug => "DEBUG",
            Self::Info => "INFO",
            Self::Warning => "WARNING",
            Self::Error => "ERROR",
            Self::Critical => "CRITICAL",
        }
    }

    /// The key `LogCounterHandler.get_counts()` uses.
    pub const fn key(self) -> &'static str {
        match self {
            Self::Debug => "debug",
            Self::Info => "info",
            Self::Warning => "warning",
            Self::Error => "error",
            Self::Critical => "critical",
        }
    }

    /// The standard level a raw `levelno` falls into, chosen the way
    /// `LogCounterHandler.emit` buckets a record: `>= 50` critical, `>= 40`
    /// error, `>= 30` warning, `>= 20` info, everything else debug.
    pub const fn from_severity(severity: u8) -> Self {
        match severity {
            0..=19 => Self::Debug,
            20..=29 => Self::Info,
            30..=39 => Self::Warning,
            40..=49 => Self::Error,
            _ => Self::Critical,
        }
    }

    /// Case-insensitive level name, with Python's `FATAL` alias.
    pub fn from_name(raw: &str) -> Option<Self> {
        let trimmed = raw.trim();
        if trimmed.eq_ignore_ascii_case("debug") {
            Some(Self::Debug)
        } else if trimmed.eq_ignore_ascii_case("info") {
            Some(Self::Info)
        } else if trimmed.eq_ignore_ascii_case("warning") {
            Some(Self::Warning)
        } else if trimmed.eq_ignore_ascii_case("error") {
            Some(Self::Error)
        } else if trimmed.eq_ignore_ascii_case("critical") || trimmed.eq_ignore_ascii_case("fatal")
        {
            Some(Self::Critical)
        } else {
            None
        }
    }
}

impl Display for SpiderLogLevel {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.key())
    }
}

impl serde::Serialize for SpiderLogLevel {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.key())
    }
}

impl<'de> serde::Deserialize<'de> for SpiderLogLevel {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(serde::Deserialize)]
        #[serde(untagged)]
        enum Repr {
            Name(String),
            Severity(u8),
        }
        match <Repr as serde::Deserialize>::deserialize(deserializer)? {
            Repr::Name(name) => Self::from_name(&name).ok_or_else(|| {
                <D::Error as serde::de::Error>::custom(format!(
                    "'{name}' is not one of 'debug', 'info', 'warning', 'error', 'critical', 'fatal'"
                ))
            }),
            Repr::Severity(severity) => Ok(Self::from_severity(severity)),
        }
    }
}

/// One piece of a parsed `logging_format`, so rendering cannot fail after
/// [`LogFormat::new`] validated the template.
#[derive(Clone, Debug, Eq, PartialEq)]
enum RecordPiece {
    Literal(String),
    Asctime,
    LevelName,
    Message,
    Name,
}

/// One piece of a parsed `logging_date_format` (the `strftime` directives the
/// upstream default uses).
#[derive(Clone, Debug, Eq, PartialEq)]
enum DatePiece {
    Literal(String),
    Year,
    Month,
    Day,
    Hour,
    Minute,
    Second,
}

/// Upstream `logging.Formatter(fmt=..., datefmt=...)`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LogFormat {
    template: String,
    date_format: String,
    record: Vec<RecordPiece>,
    date: Vec<DatePiece>,
}

impl Default for LogFormat {
    fn default() -> Self {
        Self::new(DEFAULT_LOGGING_FORMAT, DEFAULT_DATE_FORMAT).expect("the upstream defaults parse")
    }
}

impl LogFormat {
    /// Parse `logging_format` and `logging_date_format`.
    ///
    /// Upstream resolves `logging_format.format(spider_name=...)` and hands the
    /// result to `logging.Formatter`, which raises on an unknown `%` field, so
    /// a bad template fails at construction here too.
    pub fn new(
        template: impl Into<String>,
        date_format: impl Into<String>,
    ) -> Result<Self, String> {
        let template = template.into();
        let date_format = date_format.into();
        let record = parse_template(&template)?;
        let date = parse_date_format(&date_format)?;
        Ok(Self {
            template,
            date_format,
            record,
            date,
        })
    }

    /// The configured `logging_format`.
    pub fn template(&self) -> &str {
        &self.template
    }

    /// The configured `logging_date_format`.
    pub fn date_format(&self) -> &str {
        &self.date_format
    }

    /// `logging.Formatter.format(record)`.
    pub fn render(
        &self,
        spider_name: &str,
        level: SpiderLogLevel,
        message: &str,
        at: SystemTime,
    ) -> String {
        let asctime = self.format_timestamp(at);
        let mut out = String::with_capacity(self.template.len() + message.len() + 24);
        for piece in &self.record {
            match piece {
                RecordPiece::Literal(text) => out.push_str(text),
                RecordPiece::Asctime => out.push_str(&asctime),
                RecordPiece::LevelName => out.push_str(level.name()),
                RecordPiece::Message => out.push_str(message),
                RecordPiece::Name => out.push_str(spider_name),
            }
        }
        out
    }

    /// `%(asctime)s`, formatted with `logging_date_format`.
    pub fn format_timestamp(&self, at: SystemTime) -> String {
        format_date(&self.date, at)
    }
}

/// Render `date_format` for `at` after validating the directives separately.
pub fn format_timestamp(date_format: &str, at: SystemTime) -> Result<String, String> {
    Ok(format_date(&parse_date_format(date_format)?, at))
}

fn parse_template(template: &str) -> Result<Vec<RecordPiece>, String> {
    let mut pieces = Vec::new();
    let mut literal = String::new();
    let mut rest = template;
    while let Some(character) = rest.chars().next() {
        match character {
            '%' => {
                if !rest[1..].starts_with('(') {
                    return Err(format!(
                        "unsupported logging_format: '%' must start a %(field)s placeholder in {template:?}"
                    ));
                }
                let Some(close) = rest.find(")s") else {
                    return Err(format!(
                        "unsupported logging_format: unterminated placeholder in {template:?}"
                    ));
                };
                let field = &rest[2..close];
                if !literal.is_empty() {
                    pieces.push(RecordPiece::Literal(std::mem::take(&mut literal)));
                }
                pieces.push(match field {
                    "asctime" => RecordPiece::Asctime,
                    "levelname" => RecordPiece::LevelName,
                    "message" => RecordPiece::Message,
                    "name" => RecordPiece::Name,
                    other => {
                        return Err(format!(
                            "unsupported logging_format field '%({other})s' in {template:?}"
                        ))
                    }
                });
                rest = &rest[close + 2..];
            }
            '{' => {
                let Some(close) = rest.find('}') else {
                    return Err(format!(
                        "unsupported logging_format: unterminated '{{' in {template:?}"
                    ));
                };
                let field = &rest[1..close];
                if field != "spider_name" {
                    return Err(format!(
                        "unsupported logging_format field '{{{field}}}' in {template:?}"
                    ));
                }
                if !literal.is_empty() {
                    pieces.push(RecordPiece::Literal(std::mem::take(&mut literal)));
                }
                pieces.push(RecordPiece::Name);
                rest = &rest[close + 1..];
            }
            '}' => {
                return Err(format!(
                    "unsupported logging_format: unmatched '}}' in {template:?}"
                ))
            }
            _ => {
                literal.push(character);
                rest = &rest[character.len_utf8()..];
            }
        }
    }
    if !literal.is_empty() {
        pieces.push(RecordPiece::Literal(literal));
    }
    Ok(pieces)
}

fn parse_date_format(format: &str) -> Result<Vec<DatePiece>, String> {
    let mut pieces = Vec::new();
    let mut literal = String::new();
    let mut rest = format;
    while let Some(character) = rest.chars().next() {
        if character == '%' {
            let Some(directive) = rest[1..].chars().next() else {
                return Err(format!(
                    "unsupported logging_date_format: trailing '%' in {format:?}"
                ));
            };
            if !literal.is_empty() {
                pieces.push(DatePiece::Literal(std::mem::take(&mut literal)));
            }
            pieces.push(match directive {
                'Y' => DatePiece::Year,
                'm' => DatePiece::Month,
                'd' => DatePiece::Day,
                'H' => DatePiece::Hour,
                'M' => DatePiece::Minute,
                'S' => DatePiece::Second,
                '%' => DatePiece::Literal("%".into()),
                other => {
                    return Err(format!(
                        "unsupported logging_date_format directive '%{other}' in {format:?}"
                    ))
                }
            });
            rest = &rest[1 + directive.len_utf8()..];
        } else {
            literal.push(character);
            rest = &rest[character.len_utf8()..];
        }
    }
    if !literal.is_empty() {
        pieces.push(DatePiece::Literal(literal));
    }
    Ok(pieces)
}

fn format_date(pieces: &[DatePiece], at: SystemTime) -> String {
    let (year, month, day, hour, minute, second) = civil_time(at);
    let mut out = String::with_capacity(19);
    for piece in pieces {
        match piece {
            DatePiece::Literal(text) => out.push_str(text),
            DatePiece::Year => {
                let _ = write!(out, "{year:04}");
            }
            DatePiece::Month => {
                let _ = write!(out, "{month:02}");
            }
            DatePiece::Day => {
                let _ = write!(out, "{day:02}");
            }
            DatePiece::Hour => {
                let _ = write!(out, "{hour:02}");
            }
            DatePiece::Minute => {
                let _ = write!(out, "{minute:02}");
            }
            DatePiece::Second => {
                let _ = write!(out, "{second:02}");
            }
        }
    }
    out
}

/// The `y, m, d, h, min, s` fields the date format prints.
pub type CivilTime = (i64, i64, i64, i64, i64, i64);

/// `time.localtime(record.created)` for `at`.
fn civil_time(at: SystemTime) -> CivilTime {
    let seconds = at
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or(0);
    match local_fields(seconds) {
        Some(fields) => fields,
        // No C localtime for this target, or it rejected the timestamp: keep
        // the UTC rendering rather than dropping the timestamp altogether.
        None => {
            let seconds = i64::try_from(seconds).unwrap_or(i64::MAX);
            let (days, rest) = (seconds.div_euclid(86_400), seconds.rem_euclid(86_400));
            let (year, month, day) = civil_from_days(days);
            (
                year,
                month,
                day,
                rest / 3_600,
                (rest % 3_600) / 60,
                rest % 60,
            )
        }
    }
}

/// The local broken-down time the C library reports for `seconds`.
#[cfg(any(unix, windows))]
pub fn local_fields(seconds: u64) -> Option<CivilTime> {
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

/// Targets with no C localtime keep the UTC rendering (see [`civil_time`]).
#[cfg(not(any(unix, windows)))]
pub fn local_fields(_seconds: u64) -> Option<CivilTime> {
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
/// Gregorian date, used when the C library has no localtime for `at`.
pub fn civil_from_days(days: i64) -> (i64, i64, i64) {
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

/// Upstream `Spider.logger`: console and (optionally) file handlers with the
/// spider's format and level.
pub struct SpiderLogger {
    name: String,
    level: SpiderLogLevel,
    format: LogFormat,
    /// The `StreamHandler`'s stream. A lock gives `log` interior mutability;
    /// `log_at` holds it only while one record is written.
    console: Mutex<Box<dyn Write + Send + Sync>>,
    file: Option<Mutex<File>>,
    log_file: Option<PathBuf>,
}

impl std::fmt::Debug for SpiderLogger {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("SpiderLogger")
            .field("name", &self.name)
            .field("level", &self.level)
            .field("format", &self.format)
            .field("log_file", &self.log_file)
            .finish_non_exhaustive()
    }
}

impl SpiderLogger {
    /// Build the logger for `name`.
    ///
    /// Upstream creates the `log_file` parent directories and opens the file in
    /// append mode; an unreadable file raises from `FileHandler`, so it is a
    /// typed error here rather than a crawl that silently loses records.
    pub fn new(
        name: impl Into<String>,
        level: SpiderLogLevel,
        format: LogFormat,
        log_file: Option<&Path>,
    ) -> Result<Self, String> {
        let name = name.into();
        let file = match log_file {
            Some(path) => {
                if let Some(parent) = path.parent() {
                    if !parent.as_os_str().is_empty() {
                        std::fs::create_dir_all(parent).map_err(|error| {
                            format!("creating log directory {}: {error}", parent.display())
                        })?;
                    }
                }
                let file = OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(path)
                    .map_err(|error| format!("opening log file {}: {error}", path.display()))?;
                Some(Mutex::new(file))
            }
            None => None,
        };
        Ok(Self {
            name,
            level,
            format,
            console: Mutex::new(Box::new(std::io::stderr())),
            file,
            log_file: log_file.map(Path::to_path_buf),
        })
    }

    /// Replace the console handler's writer, for embedders and tests that
    /// capture the stream instead of writing to stderr.
    pub fn with_console(mut self, console: Box<dyn Write + Send + Sync>) -> Self {
        self.console = Mutex::new(console);
        self
    }

    /// `%(name)s` and the `{spider_name}` of the format.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// `logging_level`.
    pub fn level(&self) -> SpiderLogLevel {
        self.level
    }

    /// `log_file`, when the file handler is attached.
    pub fn log_file(&self) -> Option<&Path> {
        self.log_file.as_deref()
    }

    /// `self.format` (upstream `logging_format` + `logging_date_format`).
    pub fn format(&self) -> &LogFormat {
        &self.format
    }

    /// `logger.isEnabledFor(level)`.
    pub fn enabled(&self, level: SpiderLogLevel) -> bool {
        level.severity() >= self.level.severity()
    }

    /// `logger.log(level, message)`: console and file handlers, if the level
    /// passes. Write failures are not fatal (upstream `Handler.handleError`).
    pub fn log(&self, level: SpiderLogLevel, message: impl Display) {
        self.log_at(level, message, SystemTime::now());
    }

    /// [`SpiderLogger::log`] with an explicit record time, for deterministic
    /// tests of `%(asctime)s`.
    pub fn log_at(&self, level: SpiderLogLevel, message: impl Display, at: SystemTime) {
        if !self.enabled(level) {
            return;
        }
        let record = self
            .format
            .render(&self.name, level, &message.to_string(), at);
        let mut line = record;
        line.push('\n');
        if let Ok(mut console) = self.console.lock() {
            let _ = console.write_all(line.as_bytes());
            let _ = console.flush();
        }
        if let Some(file) = &self.file {
            if let Ok(mut file) = file.lock() {
                let _ = file.write_all(line.as_bytes());
                let _ = file.flush();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::time::Duration;

    /// A writer the test can read back, standing in for stderr.
    #[derive(Clone, Default)]
    struct Capture(Arc<Mutex<Vec<u8>>>);

    impl Capture {
        fn text(&self) -> String {
            String::from_utf8(self.0.lock().unwrap().clone()).unwrap()
        }
    }

    impl Write for Capture {
        fn write(&mut self, buffer: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buffer);
            Ok(buffer.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    fn at(seconds: u64) -> SystemTime {
        UNIX_EPOCH + Duration::from_secs(seconds)
    }

    /// Upstream `Spider.logging_format` with `{spider_name}` resolved by
    /// `logging_format.format(spider_name=self.name)`.
    #[test]
    fn the_upstream_format_renders_name_time_level_and_message() {
        let format = LogFormat::default();
        let seconds = 1_700_000_000;
        let (year, month, day, hour, minute, second) = civil_time(at(seconds));
        let rendered = format.render(
            "demo",
            SpiderLogLevel::Warning,
            "Spider initialized",
            at(seconds),
        );
        assert_eq!(
            rendered,
            format!(
                "[{year:04}-{month:02}-{day:02} {hour:02}:{minute:02}:{second:02}]:(demo) WARNING: Spider initialized"
            )
        );
        // `%` and `{` in the message stay literal.
        assert_eq!(
            format.render("demo", SpiderLogLevel::Info, "100% {done}", at(seconds)),
            format!(
                "[{year:04}-{month:02}-{day:02} {hour:02}:{minute:02}:{second:02}]:(demo) INFO: 100% {{done}}"
            )
        );
    }

    /// A template or date format upstream's `logging.Formatter` would reject is
    /// a typed error instead of a logger that silently drops records.
    #[test]
    fn unsupported_placeholders_are_refused() {
        assert!(LogFormat::new("[%(asctime)s] %(process)d", DEFAULT_DATE_FORMAT).is_err());
        assert!(LogFormat::new("({spider}) %(message)s", DEFAULT_DATE_FORMAT).is_err());
        assert!(LogFormat::new("%(message)s", "%Y-%m-%d %z").is_err());
        assert!(LogFormat::new("%(message)s", "%Y-%m-%d %").is_err());
        // The supported subset keeps working.
        let format = LogFormat::new("%(name)s %(levelname)s %(message)s", "%Y/%m/%d %%").unwrap();
        let rendered = format.render("demo", SpiderLogLevel::Error, "boom", at(1_700_000_000));
        assert!(rendered.starts_with("demo ERROR boom"), "{rendered}");
        assert!(!rendered.contains("%%"), "{rendered}");
    }

    /// `logging_level` filtering: default DEBUG, and a higher level drops the
    /// records below it before any handler sees them.
    #[test]
    fn the_logger_level_filters_records_before_the_handlers() {
        let console = Capture::default();
        let logger = SpiderLogger::new(
            "demo",
            SpiderLogLevel::default(),
            LogFormat::default(),
            None,
        )
        .unwrap()
        .with_console(Box::new(console.clone()));
        assert_eq!(logger.level(), SpiderLogLevel::Debug);
        assert!(logger.enabled(SpiderLogLevel::Debug));
        logger.log_at(SpiderLogLevel::Debug, "kept", at(1_700_000_000));
        assert!(
            console.text().contains(":(demo) DEBUG: kept"),
            "{}",
            console.text()
        );

        let quiet = Capture::default();
        let logger = SpiderLogger::new("demo", SpiderLogLevel::Warning, LogFormat::default(), None)
            .unwrap()
            .with_console(Box::new(quiet.clone()));
        assert!(!logger.enabled(SpiderLogLevel::Info));
        logger.log_at(SpiderLogLevel::Info, "dropped", at(1_700_000_000));
        assert!(quiet.text().is_empty());
        logger.log_at(SpiderLogLevel::Warning, "kept", at(1_700_000_000));
        assert!(quiet.text().contains(":(demo) WARNING: kept"));
    }

    /// Upstream `FileHandler`: the same formatted record, appended to
    /// `log_file`, with the parent directory created first.
    #[test]
    fn the_file_handler_appends_the_same_record() {
        let dir =
            std::env::temp_dir().join(format!("rustscrapling-spider-log-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("nested").join("spider.log");
        let console = Capture::default();
        let logger = SpiderLogger::new(
            "demo",
            SpiderLogLevel::default(),
            LogFormat::default(),
            Some(path.as_path()),
        )
        .unwrap()
        .with_console(Box::new(console.clone()));
        assert_eq!(logger.log_file(), Some(path.as_path()));
        logger.log_at(SpiderLogLevel::Info, "first", at(1_700_000_000));
        logger.log_at(SpiderLogLevel::Warning, "second", at(1_700_000_001));
        let written = std::fs::read_to_string(&path).expect("log file");
        assert_eq!(written.lines().count(), 2, "{written}");
        assert!(written.contains(":(demo) INFO: first"), "{written}");
        assert!(written.contains(":(demo) WARNING: second"), "{written}");
        // The console handler saw the same records.
        assert_eq!(console.text(), written);

        // A second logger appends instead of truncating (upstream mode 'a').
        let reopened = SpiderLogger::new(
            "demo",
            SpiderLogLevel::default(),
            LogFormat::default(),
            Some(path.as_path()),
        )
        .unwrap();
        drop(reopened);
        let unchanged = std::fs::read_to_string(&path).expect("log file");
        assert_eq!(unchanged, written);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The level names and their severities match Python's `logging` module,
    /// including the `FATAL` alias and `LogCounterHandler`'s mapping.
    #[test]
    fn level_names_and_severities_match_python_logging() {
        assert_eq!(
            SpiderLogLevel::from_name("FATAL"),
            Some(SpiderLogLevel::Critical)
        );
        assert_eq!(
            SpiderLogLevel::from_name("Warning"),
            Some(SpiderLogLevel::Warning)
        );
        assert_eq!(SpiderLogLevel::from_name("verbose"), None);
        assert_eq!(SpiderLogLevel::Critical.severity(), 50);
        assert_eq!(SpiderLogLevel::from_severity(15), SpiderLogLevel::Debug);
        assert_eq!(SpiderLogLevel::from_severity(20), SpiderLogLevel::Info);
        assert_eq!(SpiderLogLevel::from_severity(35), SpiderLogLevel::Warning);
        assert_eq!(SpiderLogLevel::from_severity(60), SpiderLogLevel::Critical);
        assert_eq!(SpiderLogLevel::Warning.key(), "warning");
        assert_eq!(SpiderLogLevel::Warning.to_string(), "warning");
        assert_eq!(SpiderLogLevel::Warning.name(), "WARNING");
    }
}
