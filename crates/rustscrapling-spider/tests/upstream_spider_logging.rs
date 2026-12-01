//! Upstream `Spider.__init__`'s logger and checkpoint interval, checked through
//! the spider-side entry points.
//!
//! Upstream's constructor builds `logging.getLogger("scrapling.spiders.{name}")`
//! with `logging_level` (default `DEBUG`), a console `StreamHandler`, an
//! optional `FileHandler` at `log_file` (parent directories created), and the
//! format `"[%(asctime)s]:({spider_name}) %(levelname)s: %(message)s"`. It also
//! stores `interval` (default 300 s) for the engine's periodic checkpoint.
//! `TemplateBase::new` is the constructor here, so these tests drive it rather
//! than the logger alone.

use std::path::PathBuf;

use rustscrapling_spider::{
    CrawlSpec, LogFormat, SpiderLogLevel, SpiderLogger, TemplateBase, DEFAULT_DATE_FORMAT,
    DEFAULT_LOGGING_FORMAT,
};

fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "rustscrapling-spider-logging-{tag}-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    dir
}

fn spec(log_file: Option<PathBuf>) -> CrawlSpec {
    CrawlSpec {
        start_urls: vec!["https://example.com/".to_string()],
        log_file,
        ..CrawlSpec::default()
    }
}

/// `Spider.__init__`: the logger exists with upstream's name, level and format,
/// and no file handler until `log_file` is set.
#[test]
fn the_spider_logger_uses_the_upstream_name_level_and_format() {
    let base = TemplateBase::new("demo", spec(None)).unwrap();
    let logger = base.logger();
    assert_eq!(logger.name(), "demo");
    assert_eq!(logger.level(), SpiderLogLevel::Debug);
    assert_eq!(logger.level(), SpiderLogLevel::from_name("debug").unwrap());
    assert_eq!(logger.format().template(), DEFAULT_LOGGING_FORMAT);
    assert_eq!(logger.format().date_format(), DEFAULT_DATE_FORMAT);
    assert!(logger.log_file().is_none());
    assert!(logger.enabled(SpiderLogLevel::Debug));
}

/// `log_file`: the parent directories are created and every record is appended
/// there, formatted and counted like `LogCounterHandler` counts them.
#[test]
fn log_file_handler_appends_records_and_the_counter_counts_levels() {
    let dir = temp_dir("file");
    let path = dir.join("nested").join("spider.log");
    let base = TemplateBase::new("demo", spec(Some(path.clone()))).unwrap();
    assert_eq!(base.logger().log_file(), Some(path.as_path()));

    base.log(SpiderLogLevel::Info, "Spider initialized");
    base.warn("No Sitemaps found in https://example.com/");
    // Below the logger level: dropped before the handlers see it.
    let quiet = TemplateBase::new(
        "quiet",
        CrawlSpec {
            logging_level: SpiderLogLevel::Warning,
            log_file: Some(dir.join("quiet.log")),
            ..spec(None)
        },
    )
    .unwrap();
    quiet.log(SpiderLogLevel::Debug, "dropped");

    let written = std::fs::read_to_string(&path).expect("log file");
    let lines: Vec<&str> = written.lines().collect();
    assert_eq!(lines.len(), 2, "{written}");
    assert!(
        lines[0].contains("]:(demo) INFO: Spider initialized"),
        "{written}"
    );
    assert!(
        lines[1].contains("]:(demo) WARNING: No Sitemaps found in https://example.com/"),
        "{written}"
    );
    // The record starts with `[asctime]`, like the upstream formatter.
    assert!(lines[0].starts_with('['), "{written}");
    assert!(
        lines[0].len() > "[]:(demo) INFO: Spider initialized".len(),
        "{written}"
    );
    // `LogCounterHandler` sees the same records; the warning list keeps the text.
    assert_eq!(base.log_levels_counter().get("info").copied(), Some(1));
    assert_eq!(base.log_levels_counter().get("warning").copied(), Some(1));
    assert_eq!(
        base.warnings(),
        vec!["No Sitemaps found in https://example.com/".to_string()]
    );
    assert!(std::fs::read_to_string(dir.join("quiet.log"))
        .expect("quiet log file")
        .is_empty());

    let _ = std::fs::remove_dir_all(&dir);
}

/// A `logging_format` or `logging_date_format` upstream's `Formatter` would
/// reject fails at construction, with the reason.
#[test]
fn an_unusable_format_is_refused_at_construction() {
    let unsupported = CrawlSpec {
        logging_format: "%(process)d %(message)s".to_string(),
        ..spec(None)
    };
    // `TemplateBase` is not `Debug`, so the error is taken out by hand.
    let error = match TemplateBase::new("demo", unsupported) {
        Ok(_) => panic!("an unsupported logging_format must be refused"),
        Err(error) => error,
    };
    assert!(error.contains("logging_format"), "{error}");

    let bad_date = CrawlSpec {
        logging_date_format: "%Y-%m-%d %z".to_string(),
        ..spec(None)
    };
    let error = match TemplateBase::new("demo", bad_date) {
        Ok(_) => panic!("an unsupported logging_date_format must be refused"),
        Err(error) => error,
    };
    assert!(error.contains("logging_date_format"), "{error}");

    // An unreadable log file is reported instead of losing records silently.
    let dir = temp_dir("unreadable");
    std::fs::create_dir_all(&dir).unwrap();
    let error = match TemplateBase::new("demo", spec(Some(dir.clone()))) {
        Ok(_) => panic!("an unreadable log_file must be refused"),
        Err(error) => error,
    };
    assert!(error.contains("log file"), "{error}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// The format is configurable the way upstream allows: a subset of `%` fields
/// plus `{spider_name}`, and the `strftime` directives of the default date.
#[test]
fn configured_formats_are_honoured() {
    let base = TemplateBase::new(
        "demo",
        CrawlSpec {
            logging_format: "[%(name)s] %(levelname)s %(message)s".to_string(),
            logging_date_format: "%Y/%m/%d %H:%M:%S".to_string(),
            ..spec(None)
        },
    )
    .unwrap();
    assert_eq!(
        base.logger().format().template(),
        "[%(name)s] %(levelname)s %(message)s"
    );
    assert_eq!(base.logger().format().date_format(), "%Y/%m/%d %H:%M:%S");

    // `LogFormat` renders the configured template; a `%` and `{}` in the
    // message stay literal.
    let format = LogFormat::new("%(message)s", DEFAULT_DATE_FORMAT).unwrap();
    assert_eq!(
        format.render(
            "demo",
            SpiderLogLevel::Error,
            "100% {done}",
            std::time::SystemTime::now()
        ),
        "100% {done}"
    );
    // A logger can be built directly too, without a spider.
    let logger =
        SpiderLogger::new("demo", SpiderLogLevel::Info, LogFormat::default(), None).unwrap();
    assert_eq!(logger.name(), "demo");
    assert!(logger.enabled(SpiderLogLevel::Info));
    assert!(!logger.enabled(SpiderLogLevel::Debug));
    assert!(logger
        .format()
        .render(
            "demo",
            SpiderLogLevel::Info,
            "x",
            std::time::SystemTime::now()
        )
        .contains(":(demo) INFO: x"));
}

/// `Spider.__init__(interval=300.0)`: the interval is stored on the
/// specification and does not change the checkpoint identity.
#[test]
fn the_checkpoint_interval_is_configurable_and_defaults_to_300() {
    let base = TemplateBase::new("demo", spec(None)).unwrap();
    assert_eq!(base.spec().checkpoint_interval_secs, 300.0);

    let configured = TemplateBase::new(
        "demo",
        CrawlSpec {
            checkpoint_interval_secs: 5.0,
            ..spec(None)
        },
    )
    .unwrap();
    assert_eq!(configured.spec().checkpoint_interval_secs, 5.0);
    let disabled = CrawlSpec {
        checkpoint_interval_secs: 0.0,
        ..spec(None)
    };
    assert!(TemplateBase::new("demo", disabled).is_ok());
}
