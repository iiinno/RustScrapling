//! HTTP-backed crawler adapter: JSON, NDJSON, CSV or XML, streamed page by page.

use std::fs::File;
use std::io::{self, BufWriter, Write};
use std::path::PathBuf;
use std::sync::Arc;

use clap::{Args, ValueEnum};
use rustscrapling_http::{HttpClient, HttpOptions};
use rustscrapling_spider::{
    crawl, CrawlItem, CrawlSpec, CrawlTemplate, FetchFuture, FetchPage, Fetcher,
};
use serde_json::json;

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
    #[command(flatten)]
    pub limitbreak: crate::limitbreak::LimitBreakArgs,
}

struct HttpBackend {
    client: HttpClient,
    warc: Option<Arc<rustscrapling_extract::WarcWriter>>,
}

impl Fetcher for HttpBackend {
    fn fetch<'a>(&'a self, url: &'a str) -> FetchFuture<'a> {
        Box::pin(async move {
            let response = self
                .client
                .get(url)
                .await
                .map_err(|e| format!("{}: {}", e.kind.as_str(), e.message))?;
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
            Ok(FetchPage {
                headers: Default::default(),
                status: response.status,
                url: response.final_url,
                content_type,
                body,
            })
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
        Box::new(BufWriter::new(
            File::create(&path).map_err(|e| format!("writing {}: {e}", path.display()))?,
        ))
    } else {
        Box::new(BufWriter::new(io::stdout()))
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
        CrawlFormat::Csv => writer.write_all(b"url,depth,status,error,links,content\r\n"),
        CrawlFormat::Ndjson => Ok(()),
    }
    .map_err(|e| format!("writing crawl header: {e}"))?;
    // Open the archive before crawling so a bad path fails fast.
    let warc = match &args.warc {
        Some(path) => Some(Arc::new(rustscrapling_extract::WarcWriter::create(path)?)),
        None => None,
    };
    let summary = runtime.block_on(crawl(
        &spec,
        Arc::new(HttpBackend { client, warc }),
        |result| {
            let mut body = result.body.clone();
            if markdown_output && result.error.is_none() && result.status.is_some_and(|s| s < 400) {
                if let Some(html) = body.as_deref() {
                    body = rustscrapling_extract::extract(
                        html,
                        rustscrapling_extract::ExtractOptions {
                            page_url: Some(&result.url),
                            ..Default::default()
                        },
                    )
                    .ok()
                    .map(|page| page.markdown);
                }
            }
            write_record(
                &mut writer,
                args.format,
                &mut first,
                result,
                body.as_deref(),
            )
            .map_err(|e| format!("writing crawl output: {e}"))
        },
    ))?;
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

fn write_record(
    writer: &mut dyn Write,
    format: CrawlFormat,
    first: &mut bool,
    item: &CrawlItem,
    content: Option<&str>,
) -> io::Result<()> {
    let value = json!({
        "schema_version": 1,
        "url": item.url,
        "depth": item.depth,
        "status": item.status,
        "links": item.links,
        "error": item.error,
        "content": content,
    });
    match format {
        CrawlFormat::Ndjson => writeln!(writer, "{value}"),
        CrawlFormat::Json => {
            if !*first {
                writer.write_all(b",\n")?;
            }
            *first = false;
            write!(writer, "{value}")
        }
        CrawlFormat::Csv => writeln!(
            writer,
            "{},{},{},{},{},{}",
            csv_cell(&item.url),
            item.depth,
            item.status.map(|s| s.to_string()).unwrap_or_default(),
            csv_cell(item.error.as_deref().unwrap_or_default()),
            csv_cell(&item.links.join(" ")),
            csv_cell(content.unwrap_or_default())
        ),
        CrawlFormat::Xml => {
            writeln!(writer, "<item><url>{}</url><depth>{}</depth><status>{}</status><error>{}</error><content>{}</content>",
                xml_text(&item.url),
                item.depth,
                item.status.map(|s| s.to_string()).unwrap_or_default(),
                xml_text(item.error.as_deref().unwrap_or_default()),
                xml_text(content.unwrap_or_default()))?;
            for link in &item.links {
                writeln!(writer, "<link>{}</link>", xml_text(link))?;
            }
            writer.write_all(b"</item>\n")
        }
    }
}

/// Always quote cells so embedded commas, CRLF and quotes cannot change
/// column boundaries. Doubled quotes are RFC 4180-compatible.
fn csv_cell(value: &str) -> String {
    format!("\"{}\"", value.replace('"', "\"\""))
}

fn xml_text(value: &str) -> String {
    let mut escaped = String::new();
    for c in value.chars() {
        match c {
            '&' => escaped.push_str("&amp;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            '"' => escaped.push_str("&quot;"),
            '\'' => escaped.push_str("&apos;"),
            '\t' | '\n' | '\r' => escaped.push(c),
            c if c >= '\u{20}' && c != '\u{fffe}' && c != '\u{ffff}' => escaped.push(c),
            _ => {}
        }
    }
    escaped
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
}
