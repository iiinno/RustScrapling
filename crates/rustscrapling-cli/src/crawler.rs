//! HTTP-backed crawler adapter: JSON, NDJSON, CSV or XML, streamed page by page.

use std::collections::HashSet;
use std::fs::File;
use std::io::{self, BufWriter, Write};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use clap::{Args, ValueEnum};
use rustscrapling_http::{HttpClient, HttpOptions};
use rustscrapling_spider::{
    crawl, CrawlItem, CrawlSpec, CrawlTemplate, FetchFuture, FetchPage, Fetcher,
};
use serde_json::json;
use url::Url;

#[derive(Copy, Clone, Debug, Default, ValueEnum)]
pub enum CrawlFormat {
    Json,
    #[default]
    Ndjson,
    Csv,
    Xml,
}

#[derive(Debug, Args)]
pub struct CrawlArgs {
    /// TOML specification of seeds, bounds, robots policy and crawldir.
    pub spec: PathBuf,
    /// Write streamed NDJSON to this file instead of stdout.
    #[arg(long)]
    pub out: Option<PathBuf>,
    /// Emit sanitized article Markdown rather than source HTML in the body field.
    #[arg(long)]
    pub markdown: bool,
    /// Streaming output encoding. NDJSON is the default.
    #[arg(long, value_enum, default_value_t = CrawlFormat::Ndjson)]
    pub format: CrawlFormat,
    /// Optional WARC/1.1 archive path (.warc or .warc.gz) for deterministic replay (§4.1).
    #[arg(long)]
    pub warc: Option<PathBuf>,
    /// Suppress Crawl-delay/Request-rate notices and per-page progress updates on stderr.
    #[arg(short, long)]
    pub quiet: bool,
    #[command(flatten)]
    pub limitbreak: crate::limitbreak::LimitBreakArgs,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct RobotsPacingNotice {
    crawl_delay: Option<Duration>,
    request_rate: Option<(String, Duration)>,
    minimum_delay: Duration,
}

struct HttpBackend {
    client: HttpClient,
    warc: Option<Arc<rustscrapling_extract::WarcWriter>>,
    obey_robots: bool,
    quiet: bool,
    spec_delay: Duration,
    planned_pages: Option<usize>,
    notified_origins: Mutex<HashSet<String>>,
    rate_limiter: rustscrapling_fetch::HostRateController,
    plugins: Option<Arc<rustscrapling_fetch::PluginRegistry>>,
}

fn discover_fetch_handler_plugins() -> Option<Arc<rustscrapling_fetch::PluginRegistry>> {
    let registry = rustscrapling_fetch::PluginRegistry::discover_default().ok()?;
    if registry.plugins_with_capability("fetch_handler").is_empty() {
        None
    } else {
        Some(Arc::new(registry))
    }
}

async fn invoke_crawl_handler(
    registry: Arc<rustscrapling_fetch::PluginRegistry>,
    plugin_id: String,
    url: String,
) -> Result<FetchPage, String> {
    tokio::task::spawn_blocking(move || {
        let Some(plugin) = registry.find_plugin(&plugin_id) else {
            return Err(format!("fetch_handler plugin '{plugin_id}' not found"));
        };
        let output = registry
            .invoke_fetch_handler(plugin, &url, "crawl", None)
            .map_err(|e| e.to_string())?;
        Ok(FetchPage {
            headers: Default::default(),
            status: output.status,
            url: output.url,
            content_type: "text/markdown; charset=utf-8".to_owned(),
            body: output.markdown,
        })
    })
    .await
    .map_err(|e| format!("fetch_handler join error: {e}"))?
}

impl HttpBackend {
    async fn fetch_http(
        &self,
        url: &str,
        parsed: Option<&Url>,
        is_robots: bool,
    ) -> Result<FetchPage, String> {
        let host = parsed.and_then(|p| p.host_str());
        let _permit = if !is_robots {
            if let Some(h) = host {
                let snap = self.rate_limiter.snapshot(h);
                let budget = snap.interval.saturating_mul(2).max(Duration::from_secs(60));
                let deadline = Instant::now() + budget;
                Some(self.rate_limiter.acquire(h, deadline).await.map_err(|e| {
                    format!(
                        "rate_limited: crawl delay budget exceeded ({:?})",
                        e.required_wait
                    )
                })?)
            } else {
                None
            }
        } else {
            None
        };

        let response = self
            .client
            .get(url)
            .await
            .map_err(|e| format!("{}: {}", e.kind.as_str(), e.message))?;

        if !is_robots {
            if let Some(h) = host {
                if response.status == 429 || response.status == 503 {
                    let retry_after = rustscrapling_fetch::parse_retry_after(&response.headers);
                    self.rate_limiter.record_rate_limited(h, retry_after);
                } else if response.status < 400 {
                    self.rate_limiter.record_success(h);
                }
            }
        }

        let content_type = response
            .headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case("content-type"))
            .map(|(_, v)| v.clone())
            .unwrap_or_default();
        if let Some(warc) = &self.warc {
            let now_ms = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis() as u64)
                .unwrap_or(0);
            let rec = rustscrapling_extract::WarcRecord::new(
                response.final_url.clone(),
                now_ms,
                response.status,
                response.headers.clone(),
                response.body.clone(),
            );
            // A page missing from the archive must not look archived.
            warc.append(&rec)
                .map_err(|e| format!("warc_write_failed: {e}"))?;
        }
        let body = rustscrapling_fetch::ContentInput::from(&response)
            .decode_source()
            .map_err(|error| format!("{}: {}", error.kind.as_str(), error.message))?;
        if self.obey_robots && is_robots && (200..300).contains(&response.status) {
            if let Some(parsed) = parsed {
                let pacing = parse_robots_pacing(&body);
                if let Some(h) = host {
                    if !pacing.minimum_delay.is_zero() {
                        self.rate_limiter.set_crawl_delay(h, pacing.minimum_delay);
                    } else {
                        self.rate_limiter
                            .apply_robots_txt(h, &body, "rustscrapling");
                    }
                }
                if !self.quiet {
                    let origin = parsed.origin().ascii_serialization();
                    let should_notify = self
                        .notified_origins
                        .lock()
                        .map(|mut set| set.insert(origin.clone()))
                        .unwrap_or(false);
                    if should_notify && !pacing.minimum_delay.is_zero() {
                        let applied_delay = pacing.minimum_delay.max(self.spec_delay);
                        let line = format_robots_delay_notice(
                            &origin,
                            &pacing,
                            applied_delay,
                            self.planned_pages,
                        );
                        eprintln!("{line}");
                        let _ = io::stderr().flush();
                    }
                }
            }
        }
        Ok(FetchPage {
            headers: Default::default(),
            status: response.status,
            url: response.final_url,
            content_type,
            body,
        })
    }
}

impl Fetcher for HttpBackend {
    fn fetch<'a>(&'a self, url: &'a str) -> FetchFuture<'a> {
        Box::pin(async move {
            let parsed = Url::parse(url).ok();
            let is_robots = parsed
                .as_ref()
                .is_some_and(|p| p.path() == "/robots.txt" && p.query().is_none());

            if !is_robots {
                if let Some(registry) = &self.plugins {
                    match registry.match_fetch_handler(url) {
                        Err(err) => return Err(err.to_string()),
                        Ok(Some(plugin)) => {
                            let plugin_id = plugin.id.clone();
                            let when = plugin.effective_when();
                            match when {
                                rustscrapling_fetch::FetchHandlerWhen::Always => {
                                    return invoke_crawl_handler(
                                        Arc::clone(registry),
                                        plugin_id,
                                        url.to_owned(),
                                    )
                                    .await;
                                }
                                rustscrapling_fetch::FetchHandlerWhen::Prefer => {
                                    if let Ok(page) = invoke_crawl_handler(
                                        Arc::clone(registry),
                                        plugin_id,
                                        url.to_owned(),
                                    )
                                    .await
                                    {
                                        return Ok(page);
                                    }
                                    return self.fetch_http(url, parsed.as_ref(), false).await;
                                }
                                rustscrapling_fetch::FetchHandlerWhen::Fallback => {
                                    return match self.fetch_http(url, parsed.as_ref(), false).await
                                    {
                                        Ok(page) => Ok(page),
                                        Err(_) => {
                                            invoke_crawl_handler(
                                                Arc::clone(registry),
                                                plugin_id,
                                                url.to_owned(),
                                            )
                                            .await
                                        }
                                    };
                                }
                            }
                        }
                        Ok(None) => {}
                    }
                }
            }

            self.fetch_http(url, parsed.as_ref(), is_robots).await
        })
    }
}

pub fn run(args: CrawlArgs) -> Result<(), String> {
    let lb = args.limitbreak.resolve()?;
    let mut spec = CrawlSpec::from_file(&args.spec)?;
    if let Some(runtime) = &lb {
        let profile = runtime.profile_spec();
        if let Some(concurrency) = profile.concurrency {
            spec.concurrency = concurrency.max(1);
        }
        if let Some(delay_ms) = profile.delay_ms {
            spec.delay_ms = delay_ms;
        }
        if let Some(auto_throttle) = profile.auto_throttle {
            spec.auto_throttle = auto_throttle;
        }
        if let Some(obey_robots) = runtime.effective_obey_robots() {
            spec.obey_robots = obey_robots;
        }
    }
    let markdown_output = args.markdown || spec.template == CrawlTemplate::Content;
    let mut writer: Box<dyn Write> = if let Some(path) = args.out {
        Box::new(BufWriter::with_capacity(
            64 * 1024,
            File::create(&path).map_err(|e| format!("writing {}: {e}", path.display()))?,
        ))
    } else {
        Box::new(BufWriter::with_capacity(64 * 1024, io::stdout()))
    };
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| format!("initializing crawler runtime: {e}"))?;
    let mut options = HttpOptions::default();
    crate::policy::guard_http(&mut options);
    let client = HttpClient::new(options).map_err(|e| format!("initializing HTTP client: {e}"))?;
    // Keep a handle for the opt-in network trace summary
    // (`RUSTSCRAPLING_HTTP_TRACE`); the backend is the one that fetches.
    let trace_client = client.clone();
    let mut first = true;
    match args.format {
        CrawlFormat::Json => writer.write_all(b"[\n"),
        CrawlFormat::Xml => writer.write_all(
            b"<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<crawl schema_version=\"1\">\n",
        ),
        CrawlFormat::Csv => writer
            .write_all(b"url,depth,status,error,links,content\r\n")
            .and_then(|()| writer.flush()),
        CrawlFormat::Ndjson => Ok(()),
    }
    .map_err(|e| format!("writing crawl header: {e}"))?;
    // Open the archive before crawling so a bad path fails fast.
    let warc = match &args.warc {
        Some(path) => Some(Arc::new(rustscrapling_extract::WarcWriter::create(path)?)),
        None => None,
    };
    let planned_pages = planned_max_pages(&spec);
    let rate_limiter =
        rustscrapling_fetch::HostRateController::new(rustscrapling_fetch::AimdConfig {
            max_concurrency: spec.concurrency.max(1),
            base_interval: Duration::from_millis(spec.delay_ms),
            ..rustscrapling_fetch::AimdConfig::default()
        });
    let backend = Arc::new(HttpBackend {
        client,
        warc,
        obey_robots: spec.obey_robots,
        quiet: args.quiet,
        spec_delay: Duration::from_millis(spec.delay_ms),
        planned_pages,
        notified_origins: Mutex::new(HashSet::new()),
        rate_limiter,
        plugins: discover_fetch_handler_plugins(),
    });
    let crawl_started = Instant::now();
    let mut fetched_pages = 0usize;
    let summary = runtime.block_on(crawl(&spec, backend, |result| {
        fetched_pages += 1;
        let extracted_md = if markdown_output
            && result.error.is_none()
            && result.status.is_some_and(|s| s < 400)
        {
            result.body.as_deref().and_then(|html| {
                rustscrapling_extract::extract(
                    html,
                    rustscrapling_extract::ExtractOptions {
                        page_url: Some(&result.url),
                        ..Default::default()
                    },
                )
                .ok()
                .map(|page| page.markdown)
            })
        } else {
            None
        };
        let content = if markdown_output
            && result.error.is_none()
            && result.status.is_some_and(|s| s < 400)
        {
            extracted_md.as_deref()
        } else {
            result.body.as_deref()
        };
        write_record(&mut writer, args.format, &mut first, result, content)
            .map_err(|e| format!("writing crawl output: {e}"))?;
        if !args.quiet {
            eprintln!(
                "{}",
                format_progress_line(
                    fetched_pages,
                    planned_pages,
                    crawl_started.elapsed(),
                    result
                )
            );
            let _ = io::stderr().flush();
        }
        Ok(())
    }))?;
    match args.format {
        CrawlFormat::Json => writer.write_all(b"\n]\n"),
        CrawlFormat::Xml => writer.write_all(b"</crawl>\n"),
        CrawlFormat::Ndjson | CrawlFormat::Csv => Ok(()),
    }
    .map_err(|e| format!("closing crawl output: {e}"))?;
    writer
        .flush()
        .map_err(|e| format!("flushing crawl output: {e}"))?;
    let mut report = json!({
        "schema_version": 1,
        "summary": summary,
        "limitbreak": crate::limitbreak::status_json(lb.as_deref()),
    });
    if let Some(trace) = trace_client.trace_summary() {
        report["http_trace"] = trace;
    }
    eprintln!("{report}");
    Ok(())
}

fn write_json_str(writer: &mut dyn Write, s: &str) -> io::Result<()> {
    writer.write_all(b"\"")?;
    let bytes = s.as_bytes();
    let mut start = 0usize;
    for (i, &b) in bytes.iter().enumerate() {
        let esc: &[u8] = match b {
            b'"' => b"\\\"",
            b'\\' => b"\\\\",
            0x08 => b"\\b",
            0x0c => b"\\f",
            b'\n' => b"\\n",
            b'\r' => b"\\r",
            b'\t' => b"\\t",
            0x00..=0x1f => {
                if start < i {
                    writer.write_all(&bytes[start..i])?;
                }
                const HEX: &[u8; 16] = b"0123456789abcdef";
                let buf = [
                    b'\\',
                    b'u',
                    b'0',
                    b'0',
                    HEX[(b >> 4) as usize],
                    HEX[(b & 0x0f) as usize],
                ];
                writer.write_all(&buf)?;
                start = i + 1;
                continue;
            }
            _ => continue,
        };
        if start < i {
            writer.write_all(&bytes[start..i])?;
        }
        writer.write_all(esc)?;
        start = i + 1;
    }
    if start < bytes.len() {
        writer.write_all(&bytes[start..])?;
    }
    writer.write_all(b"\"")
}

fn write_json_opt_str(writer: &mut dyn Write, value: Option<&str>) -> io::Result<()> {
    match value {
        Some(s) => write_json_str(writer, s),
        None => writer.write_all(b"null"),
    }
}

fn write_json_record(
    writer: &mut dyn Write,
    item: &CrawlItem,
    content: Option<&str>,
) -> io::Result<()> {
    writer.write_all(b"{\"schema_version\":1,\"url\":")?;
    write_json_str(writer, &item.url)?;
    write!(writer, ",\"depth\":{},\"status\":", item.depth)?;
    match item.status {
        Some(s) => write!(writer, "{s}")?,
        None => writer.write_all(b"null")?,
    }
    writer.write_all(b",\"links\":[")?;
    for (i, link) in item.links.iter().enumerate() {
        if i > 0 {
            writer.write_all(b",")?;
        }
        write_json_str(writer, link)?;
    }
    writer.write_all(b"],\"error\":")?;
    write_json_opt_str(writer, item.error.as_deref())?;
    writer.write_all(b",\"content\":")?;
    write_json_opt_str(writer, content)?;
    writer.write_all(b"}")
}

fn write_csv_cell(writer: &mut dyn Write, value: &str) -> io::Result<()> {
    writer.write_all(b"\"")?;
    write_csv_escaped_inner(writer, value)?;
    writer.write_all(b"\"")
}

fn write_csv_escaped_inner(writer: &mut dyn Write, value: &str) -> io::Result<()> {
    let bytes = value.as_bytes();
    let mut start = 0usize;
    for (i, &b) in bytes.iter().enumerate() {
        if b == b'"' {
            if start < i {
                writer.write_all(&bytes[start..i])?;
            }
            writer.write_all(b"\"\"")?;
            start = i + 1;
        }
    }
    if start < bytes.len() {
        writer.write_all(&bytes[start..])?;
    }
    Ok(())
}

fn write_csv_links(writer: &mut dyn Write, links: &[String]) -> io::Result<()> {
    writer.write_all(b"\"")?;
    for (i, link) in links.iter().enumerate() {
        if i > 0 {
            writer.write_all(b" ")?;
        }
        write_csv_escaped_inner(writer, link)?;
    }
    writer.write_all(b"\"")
}

fn write_xml_text(writer: &mut dyn Write, value: &str) -> io::Result<()> {
    let bytes = value.as_bytes();
    let mut start = 0usize;
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        if b < 0x80 {
            let esc: Option<&[u8]> = match b {
                b'&' => Some(b"&amp;"),
                b'<' => Some(b"&lt;"),
                b'>' => Some(b"&gt;"),
                b'"' => Some(b"&quot;"),
                b'\'' => Some(b"&apos;"),
                b'\t' | b'\n' | b'\r' | 0x20..=0x7f => None,
                _ => Some(b""), // strip disallowed XML 1.0 control chars
            };
            if let Some(rep) = esc {
                if start < i {
                    writer.write_all(&bytes[start..i])?;
                }
                if !rep.is_empty() {
                    writer.write_all(rep)?;
                }
                start = i + 1;
            }
            i += 1;
        } else {
            // Check for UTF-8 encoding of U+FFFE (EF BF BE) or U+FFFF (EF BF BF).
            if b == 0xEF
                && i + 2 < bytes.len()
                && bytes[i + 1] == 0xBF
                && (bytes[i + 2] == 0xBE || bytes[i + 2] == 0xBF)
            {
                if start < i {
                    writer.write_all(&bytes[start..i])?;
                }
                i += 3;
                start = i;
            } else {
                i += 1;
            }
        }
    }
    if start < bytes.len() {
        writer.write_all(&bytes[start..])?;
    }
    Ok(())
}

fn write_record(
    writer: &mut dyn Write,
    format: CrawlFormat,
    first: &mut bool,
    item: &CrawlItem,
    content: Option<&str>,
) -> io::Result<()> {
    match format {
        CrawlFormat::Ndjson => {
            write_json_record(writer, item, content)?;
            writer.write_all(b"\n")?;
            writer.flush()
        }
        CrawlFormat::Json => {
            if !*first {
                writer.write_all(b",\n")?;
            }
            *first = false;
            write_json_record(writer, item, content)
        }
        CrawlFormat::Csv => {
            write_csv_cell(writer, &item.url)?;
            write!(writer, ",{},", item.depth)?;
            if let Some(status) = item.status {
                write!(writer, "{status}")?;
            }
            writer.write_all(b",")?;
            write_csv_cell(writer, item.error.as_deref().unwrap_or_default())?;
            writer.write_all(b",")?;
            write_csv_links(writer, &item.links)?;
            writer.write_all(b",")?;
            write_csv_cell(writer, content.unwrap_or_default())?;
            writer.write_all(b"\n")?;
            writer.flush()
        }
        CrawlFormat::Xml => {
            writer.write_all(b"<item><url>")?;
            write_xml_text(writer, &item.url)?;
            write!(writer, "</url><depth>{}</depth><status>", item.depth)?;
            if let Some(status) = item.status {
                write!(writer, "{status}")?;
            }
            writer.write_all(b"</status><error>")?;
            write_xml_text(writer, item.error.as_deref().unwrap_or_default())?;
            writer.write_all(b"</error><content>")?;
            write_xml_text(writer, content.unwrap_or_default())?;
            writer.write_all(b"</content>\n")?;
            for link in &item.links {
                writer.write_all(b"<link>")?;
                write_xml_text(writer, link)?;
                writer.write_all(b"</link>\n")?;
            }
            writer.write_all(b"</item>\n")
        }
    }
}

fn planned_max_pages(spec: &CrawlSpec) -> Option<usize> {
    if spec.max_pages == 0 {
        return None;
    }
    if spec.max_depth == 0 {
        Some(spec.start_urls.len().min(spec.max_pages))
    } else {
        Some(spec.max_pages)
    }
}

fn robots_seconds(value: &str) -> Option<Duration> {
    let seconds = value.trim().parse::<f64>().ok()?;
    (seconds.is_finite() && (0.0..=86_400.0).contains(&seconds))
        .then(|| Duration::from_secs_f64(seconds))
}

fn robots_request_rate(value: &str) -> Option<Duration> {
    let (requests, seconds) = value.trim().split_once('/')?;
    let requests = requests.trim().parse::<u32>().ok()?;
    let period = robots_seconds(seconds)?;
    if requests == 0 {
        return None;
    }
    let nanos = period.as_nanos().div_ceil(u128::from(requests));
    Some(Duration::from_nanos(nanos.min(u64::MAX as u128) as u64))
}

#[inline]
fn merge_pacing(target: &mut RobotsPacingNotice, group: &RobotsPacingNotice) {
    if let Some(delay) = group.crawl_delay {
        target.crawl_delay = Some(target.crawl_delay.map_or(delay, |p| p.max(delay)));
    }
    if let Some((raw, delay)) = &group.request_rate {
        let replace = target
            .request_rate
            .as_ref()
            .is_none_or(|(_, prev)| *delay >= *prev);
        if replace {
            target.request_rate = Some((raw.clone(), *delay));
        }
    }
    target.minimum_delay = target.minimum_delay.max(group.minimum_delay);
}

/// Extract `Crawl-delay` and `Request-rate` directives using the same user-agent
/// precedence (`rustscrapling` over `*`) as `rustscrapling-spider` in a single
/// allocation-free pass over lines.
fn parse_robots_pacing(source: &str) -> RobotsPacingNotice {
    let mut specific_pacing = RobotsPacingNotice::default();
    let mut wildcard_pacing = RobotsPacingNotice::default();
    let mut saw_specific = false;

    let mut current_pacing = RobotsPacingNotice::default();
    let mut current_has_agent = false;
    let mut current_matches_specific = false;
    let mut current_matches_wildcard = false;
    let mut group_has_directives = false;

    let flush_group = |current_pacing: &mut RobotsPacingNotice,
                       current_matches_specific: bool,
                       current_matches_wildcard: bool,
                       specific_pacing: &mut RobotsPacingNotice,
                       wildcard_pacing: &mut RobotsPacingNotice| {
        if current_matches_specific {
            merge_pacing(specific_pacing, current_pacing);
        }
        if current_matches_wildcard {
            merge_pacing(wildcard_pacing, current_pacing);
        }
        *current_pacing = RobotsPacingNotice::default();
    };

    for raw in source.lines() {
        let trimmed = raw.trim_start();
        if trimmed.is_empty() || trimmed.as_bytes()[0] == b'#' {
            continue;
        }
        let line = match trimmed.find('#') {
            Some(pos) => trimmed[..pos].trim_end(),
            None => trimmed.trim_end(),
        };
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        let key = name.trim_end();
        let value = value.trim();
        if key.eq_ignore_ascii_case("user-agent") {
            if group_has_directives {
                flush_group(
                    &mut current_pacing,
                    current_matches_specific,
                    current_matches_wildcard,
                    &mut specific_pacing,
                    &mut wildcard_pacing,
                );
                current_matches_specific = false;
                current_matches_wildcard = false;
                group_has_directives = false;
            }
            current_has_agent = true;
            if value.eq_ignore_ascii_case("rustscrapling") {
                current_matches_specific = true;
                saw_specific = true;
            } else if value == "*" {
                current_matches_wildcard = true;
            }
        } else if current_has_agent {
            if current_matches_specific || current_matches_wildcard {
                if key.eq_ignore_ascii_case("crawl-delay") {
                    if let Some(delay) = robots_seconds(value) {
                        current_pacing.crawl_delay = Some(
                            current_pacing
                                .crawl_delay
                                .map_or(delay, |prev| prev.max(delay)),
                        );
                        current_pacing.minimum_delay = current_pacing.minimum_delay.max(delay);
                    }
                } else if key.eq_ignore_ascii_case("request-rate") {
                    if let Some(delay) = robots_request_rate(value) {
                        let replace = current_pacing
                            .request_rate
                            .as_ref()
                            .is_none_or(|(_, prev)| delay >= *prev);
                        if replace {
                            current_pacing.request_rate = Some((value.to_owned(), delay));
                        }
                        current_pacing.minimum_delay = current_pacing.minimum_delay.max(delay);
                    }
                }
            }
            group_has_directives = true;
        }
    }
    if current_has_agent {
        flush_group(
            &mut current_pacing,
            current_matches_specific,
            current_matches_wildcard,
            &mut specific_pacing,
            &mut wildcard_pacing,
        );
    }

    if saw_specific {
        specific_pacing
    } else {
        wildcard_pacing
    }
}

fn format_duration(duration: Duration) -> String {
    let secs = duration.as_secs_f64();
    if secs >= 3600.0 {
        let total = duration.as_secs();
        let h = total / 3600;
        let m = (total % 3600) / 60;
        let s = total % 60;
        format!("{h}h{m}m{s}s")
    } else if secs >= 60.0 {
        let total = duration.as_secs();
        let m = total / 60;
        let s = total % 60;
        format!("{m}m{s}s")
    } else if (secs - secs.round()).abs() < 0.005 {
        format!("{}s", secs.round() as u64)
    } else if secs >= 1.0 {
        format!("{secs:.1}s")
    } else {
        let trimmed = format!("{secs:.3}");
        let trimmed = trimmed.trim_end_matches('0').trim_end_matches('.');
        format!("{trimmed}s")
    }
}

fn format_robots_delay_notice(
    origin: &str,
    pacing: &RobotsPacingNotice,
    applied_delay: Duration,
    planned_pages: Option<usize>,
) -> String {
    let mut directives = Vec::new();
    if let Some(delay) = pacing.crawl_delay {
        directives.push(format!("Crawl-delay={}", format_duration(delay)));
    }
    if let Some((raw, _)) = &pacing.request_rate {
        directives.push(format!("Request-rate={raw}"));
    }
    let directives_text = directives.join(", ");
    let applied_text = format_duration(applied_delay);
    match planned_pages {
        Some(max_pages) => {
            let waits = u32::try_from(max_pages.saturating_sub(1)).unwrap_or(u32::MAX);
            let eta = applied_delay.saturating_mul(waits);
            format!(
                "[crawl] notice: robots.txt for {origin} specifies {directives_text} (applied delay={applied_text}, max_pages={max_pages}, eta~{})",
                format_duration(eta)
            )
        }
        None => format!(
            "[crawl] notice: robots.txt for {origin} specifies {directives_text} (applied delay={applied_text})"
        ),
    }
}

fn format_progress_line(
    fetched: usize,
    planned_pages: Option<usize>,
    elapsed: Duration,
    item: &CrawlItem,
) -> String {
    let count = match planned_pages {
        Some(total) => format!("{fetched}/{total}"),
        None => fetched.to_string(),
    };
    let outcome = if let Some(status) = item.status {
        format!("status={status}")
    } else if let Some(err) = &item.error {
        format!("error={err:?}")
    } else {
        "status=none".to_owned()
    };
    format!(
        "[crawl] progress: {count} {outcome} depth={} elapsed={} url={}",
        item.depth,
        format_duration(elapsed),
        item.url
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn all_crawl_encodings_remain_parseable_with_unsafe_content() {
        let item = CrawlItem {
            url: "https://example.org/?a=1&b=2".into(),
            depth: 0,
            status: Some(200),
            links: vec!["https://example.org/t?x=<a>".into()],
            error: None,
            body: None,
            callback: None,
            meta: Default::default(),
        };
        for format in [
            CrawlFormat::Ndjson,
            CrawlFormat::Json,
            CrawlFormat::Csv,
            CrawlFormat::Xml,
        ] {
            let mut bytes = Vec::new();
            let mut first = true;
            write_record(
                &mut bytes,
                format,
                &mut first,
                &item,
                Some("A,\"B\"\n<C>&hello"),
            )
            .unwrap();
            let output = String::from_utf8(bytes).unwrap();
            match format {
                CrawlFormat::Ndjson | CrawlFormat::Json => {
                    assert_eq!(
                        serde_json::from_str::<serde_json::Value>(&output).unwrap()["status"],
                        200
                    );
                }
                CrawlFormat::Csv => assert!(output.contains("\"A,\"\"B\"\"\n<C>&hello\"")),
                CrawlFormat::Xml => {
                    assert!(output.contains("&lt;C&gt;&amp;hello"));
                    assert!(output.contains("<item>"));
                }
            }
        }
    }

    struct FlushCountingWriter {
        buf: Vec<u8>,
        flushes: usize,
    }

    impl Write for FlushCountingWriter {
        fn write(&mut self, data: &[u8]) -> io::Result<usize> {
            self.buf.extend_from_slice(data);
            Ok(data.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            self.flushes += 1;
            Ok(())
        }
    }

    #[test]
    fn write_record_flushes_every_ndjson_and_csv_record() {
        let item = CrawlItem {
            url: "https://example.org/p1".into(),
            depth: 0,
            status: Some(200),
            links: Vec::new(),
            error: None,
            body: None,
            callback: None,
            meta: Default::default(),
        };
        for format in [CrawlFormat::Ndjson, CrawlFormat::Csv] {
            let mut writer = FlushCountingWriter {
                buf: Vec::new(),
                flushes: 0,
            };
            let mut first = true;
            write_record(&mut writer, format, &mut first, &item, Some("body")).unwrap();
            write_record(&mut writer, format, &mut first, &item, Some("body2")).unwrap();
            assert_eq!(
                writer.flushes, 2,
                "expected flush per record for {format:?}"
            );
        }
    }

    #[test]
    fn parse_robots_pacing_handles_crawl_delay_request_rate_and_precedence() {
        let robots = "\
User-agent: *
Crawl-delay: 10
Request-rate: 1/20

User-agent: rustscrapling
Crawl-delay: 0.25
Request-rate: 2/1
";
        let pacing = parse_robots_pacing(robots);
        assert_eq!(pacing.crawl_delay, Some(Duration::from_millis(250)));
        assert_eq!(
            pacing.request_rate,
            Some(("2/1".to_owned(), Duration::from_millis(500)))
        );
        assert_eq!(pacing.minimum_delay, Duration::from_millis(500));

        let notice = format_robots_delay_notice(
            "http://127.0.0.1:8080",
            &pacing,
            pacing.minimum_delay,
            Some(5),
        );
        assert!(notice.contains("Crawl-delay=0.25s"), "{notice}");
        assert!(notice.contains("Request-rate=2/1"), "{notice}");
        assert!(notice.contains("applied delay=0.5s"), "{notice}");
        assert!(notice.contains("max_pages=5"), "{notice}");
        assert!(notice.contains("eta~2s"), "{notice}");
    }

    #[test]
    fn http_backend_wires_robots_crawl_delay_into_host_rate_controller() {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let addr = listener.local_addr().expect("local addr");
        let server = std::thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let mut buf = [0u8; 1024];
                let _ = stream.read(&mut buf);
                let body = "User-agent: *\nCrawl-delay: 0.35\n";
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = stream.write_all(resp.as_bytes());
            }
        });

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let client = HttpClient::new(HttpOptions {
            direct: true,
            ..HttpOptions::default()
        })
        .unwrap();
        let rate_limiter = rustscrapling_fetch::HostRateController::new(
            rustscrapling_fetch::AimdConfig::default(),
        );
        let backend = HttpBackend {
            client,
            warc: None,
            obey_robots: true,
            quiet: true,
            spec_delay: Duration::ZERO,
            planned_pages: None,
            notified_origins: Mutex::new(HashSet::new()),
            rate_limiter: rate_limiter.clone(),
            plugins: None,
        };

        let url = format!("http://{addr}/robots.txt");
        let page = rt.block_on(backend.fetch(&url)).expect("fetch robots.txt");
        assert_eq!(page.status, 200);
        let snap = rate_limiter.snapshot("127.0.0.1");
        assert_eq!(snap.crawl_delay_floor, Duration::from_millis(350));
        assert!(snap.interval >= Duration::from_millis(350));
        let _ = server.join();
    }

    #[cfg(unix)]
    #[test]
    fn http_backend_dispatches_fetch_handler_for_pages_but_not_robots_txt() {
        use std::os::unix::fs::PermissionsExt;

        let dir = std::env::temp_dir().join(format!(
            "rustscrapling-crawl-handler-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let script = dir.join("handler.sh");
        std::fs::write(
            &script,
            "#!/bin/sh\ncat >/dev/null\nprintf '{\"contract_version\":1,\"ok\":true,\"data\":{\"status\":200,\"url\":\"https://handler.example/article\",\"markdown\":\"# Handled Crawl Page\\\\n\\\\nBody text.\"}}\\n'\n",
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();

        let manifest = format!(
            r#"{{"contract_version":1,"id":"crawl-test-handler","kind":"provider","version":"0.1.0","entry":"{}","capabilities":["fetch_handler"],"domain_patterns":["handler.example"],"when":"always","enabled":true,"timeout_ms":5000}}"#,
            script.display()
        );
        std::fs::write(dir.join("handler.plugin.json"), manifest).unwrap();

        let registry = Arc::new(
            rustscrapling_fetch::PluginRegistry::load_from_dir(&dir).expect("load plugin"),
        );
        let client = HttpClient::new(HttpOptions {
            direct: true,
            ..HttpOptions::default()
        })
        .unwrap();
        let backend = HttpBackend {
            client,
            warc: None,
            obey_robots: true,
            quiet: true,
            spec_delay: Duration::ZERO,
            planned_pages: None,
            notified_origins: Mutex::new(HashSet::new()),
            rate_limiter: rustscrapling_fetch::HostRateController::new(
                rustscrapling_fetch::AimdConfig::default(),
            ),
            plugins: Some(registry),
        };

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let page = rt
            .block_on(backend.fetch("https://handler.example/article"))
            .expect("handler should fulfill page fetch");
        assert_eq!(page.status, 200);
        assert_eq!(page.content_type, "text/markdown; charset=utf-8");
        assert!(page.body.contains("Handled Crawl Page"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    #[ignore]
    fn map_crawler_bench_b2_robots_pacing_and_output() {
        let mut robots = String::with_capacity(256 * 1024);
        for i in 0..2_000usize {
            robots.push_str(&format!("User-agent: bot-{i}\n"));
            robots.push_str("Disallow: /admin/\n");
            robots.push_str("Disallow: /private/\n");
            robots.push_str("Allow: /public/\n");
            robots.push_str("Crawl-delay: 2.5\n");
        }
        robots.push_str("User-agent: *\nCrawl-delay: 5\nRequest-rate: 1/10\n");
        robots.push_str("User-agent: rustscrapling\nCrawl-delay: 0.25\nRequest-rate: 4/1\n");

        let t0 = Instant::now();
        let mut acc_ms = 0u128;
        for _ in 0..50 {
            let p = parse_robots_pacing(&robots);
            acc_ms += p.minimum_delay.as_millis();
        }
        let t_robots = t0.elapsed();

        let items: Vec<CrawlItem> = (0..10_000usize)
            .map(|i| CrawlItem {
                url: format!("https://docs.example.com/articles/item-{i}?ref=nav&idx={i}"),
                depth: i % 4,
                status: Some(200),
                links: vec![
                    format!("https://docs.example.com/articles/item-{}", i + 1),
                    format!("https://docs.example.com/tags/tag-{}", i % 50),
                ],
                error: None,
                body: None,
                callback: None,
                meta: Default::default(),
            })
            .collect();
        let sample_body = "Article body with \"quotes\", <tags> & entities for benchmark testing.";

        let t1 = Instant::now();
        let mut total_bytes = 0usize;
        for format in [CrawlFormat::Ndjson, CrawlFormat::Csv, CrawlFormat::Xml] {
            let mut out = Vec::with_capacity(2 * 1024 * 1024);
            let mut first = true;
            for item in &items {
                write_record(&mut out, format, &mut first, item, Some(sample_body)).unwrap();
            }
            total_bytes += out.len();
        }
        let t_write = t1.elapsed();

        println!(
            "[BENCH-B2 crawler robots_pacing x50 (10k lines) + write_record 10k x3 formats] acc_ms={} bytes={} | robots={:.2}ms write={:.2}ms TOTAL={:.2}ms",
            acc_ms,
            total_bytes,
            t_robots.as_secs_f64() * 1000.0,
            t_write.as_secs_f64() * 1000.0,
            (t_robots + t_write).as_secs_f64() * 1000.0,
        );
        assert_eq!(acc_ms, 50 * 250);
    }
}
