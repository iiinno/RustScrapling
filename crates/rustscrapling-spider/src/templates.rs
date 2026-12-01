//! Seed discovery for the six crawler templates in Plan 7.3.
//! Feed/index pages are inputs, not scraped results. The actual page crawl
//! still runs through the same bounded scheduler, robots policy and checkpoint.

use super::{host_allowed, robots_allowed, valid_url, CrawlSpec, Fetcher};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;
use url::Url;

const MAX_FEED_BYTES: usize = 8 * 1024 * 1024;
const MAX_INDEX_PAGES: usize = 64;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CrawlTemplate {
    #[default]
    Crawl,
    Sitemap,
    XmlFeed,
    CsvFeed,
    Shopify,
    Content,
}

impl CrawlTemplate {
    pub fn follows_links(self) -> bool {
        matches!(self, Self::Crawl | Self::Content)
    }
}

fn checked_link(base: &Url, value: &str, spec: &CrawlSpec) -> Option<String> {
    let mut url = base.join(value.trim()).ok()?;
    if valid_url(url.as_str()).is_err() || !host_allowed(spec, &url) {
        return None;
    }
    url.set_fragment(None);
    Some(url.to_string())
}

async fn load(
    url: &Url,
    spec: &CrawlSpec,
    fetcher: &Arc<dyn Fetcher>,
    robots: &mut HashMap<String, Option<super::RobotsPolicy>>,
) -> Result<(Url, String), String> {
    if spec.obey_robots && !robots_allowed(url, fetcher, robots).await {
        return Err(format!("feed source blocked by robots.txt: {url}"));
    }
    let page = fetcher.fetch(url.as_str()).await?;
    if !(200..300).contains(&page.status) {
        return Err(format!(
            "feed request failed with HTTP {}: {url}",
            page.status
        ));
    }
    if page.body.len() > MAX_FEED_BYTES {
        return Err("feed exceeds 8 MiB limit".into());
    }
    let base = valid_url(&page.url)?;
    Ok((base, page.body))
}

pub(super) async fn resolve_seeds(
    spec: &CrawlSpec,
    fetcher: &Arc<dyn Fetcher>,
) -> Result<Vec<String>, String> {
    if matches!(spec.template, CrawlTemplate::Crawl | CrawlTemplate::Content) {
        return Ok(spec.start_urls.clone());
    }
    let mut seeds = Vec::new();
    let mut seen = HashSet::new();
    let mut robots = HashMap::new();
    let limit = spec.max_pages.min(10_000);
    match spec.template {
        CrawlTemplate::Sitemap => {
            let mut indexes: VecDeque<(String, usize)> =
                spec.start_urls.iter().cloned().map(|s| (s, 0)).collect();
            let mut explored = HashSet::new();
            while let Some((source, depth)) = indexes.pop_front() {
                if explored.len() >= MAX_INDEX_PAGES || seeds.len() >= limit {
                    break;
                }
                if !explored.insert(source.clone()) {
                    continue;
                }
                let url = valid_url(&source)?;
                let (base, body) = load(&url, spec, fetcher, &mut robots).await?;
                let doc = roxmltree::Document::parse(&body)
                    .map_err(|err| format!("invalid sitemap XML: {err}"))?;
                let is_index = doc.root_element().tag_name().name() == "sitemapindex";
                if !is_index && doc.root_element().tag_name().name() != "urlset" {
                    return Err("sitemap requires urlset or sitemapindex root".into());
                }
                let child_tag = if is_index { "sitemap" } else { "url" };
                for group in doc
                    .descendants()
                    .filter(|n| n.is_element() && n.tag_name().name() == child_tag)
                {
                    let Some(loc) = group
                        .children()
                        .find(|n| n.is_element() && n.tag_name().name() == "loc")
                        .and_then(|n| n.text())
                    else {
                        continue;
                    };
                    let Some(link) = checked_link(&base, loc, spec) else {
                        continue;
                    };
                    if is_index {
                        if depth < 4 && !explored.contains(&link) {
                            indexes.push_back((link, depth + 1));
                        }
                    } else if seen.insert(link.clone()) {
                        seeds.push(link);
                        if seeds.len() >= limit {
                            break;
                        }
                    }
                }
            }
        }
        CrawlTemplate::XmlFeed => {
            for source in &spec.start_urls {
                if seeds.len() >= limit {
                    break;
                }
                let url = valid_url(source)?;
                let (base, body) = load(&url, spec, fetcher, &mut robots).await?;
                let doc = roxmltree::Document::parse(&body)
                    .map_err(|err| format!("invalid XML feed: {err}"))?;
                if !matches!(doc.root_element().tag_name().name(), "rss" | "feed" | "RDF") {
                    return Err("XML feed must be RSS or Atom".into());
                }
                for entry in doc
                    .descendants()
                    .filter(|n| n.is_element() && matches!(n.tag_name().name(), "item" | "entry"))
                {
                    let link = entry
                        .children()
                        .filter(|n| n.is_element() && n.tag_name().name() == "link")
                        .find_map(|n| n.attribute("href").or_else(|| n.text()));
                    if let Some(link) = link.and_then(|s| checked_link(&base, s, spec)) {
                        if seen.insert(link.clone()) {
                            seeds.push(link);
                            if seeds.len() >= limit {
                                break;
                            }
                        }
                    }
                }
            }
        }
        CrawlTemplate::CsvFeed => {
            for source in &spec.start_urls {
                if seeds.len() >= limit {
                    break;
                }
                let url = valid_url(source)?;
                let (base, body) = load(&url, spec, fetcher, &mut robots).await?;
                let mut reader = csv::ReaderBuilder::new()
                    .flexible(true)
                    .from_reader(body.trim_start_matches('\u{feff}').as_bytes());
                let headers = reader
                    .headers()
                    .map_err(|err| format!("CSV header error: {err}"))?;
                let Some(col) = headers.iter().position(|h| {
                    matches!(
                        h.trim().to_ascii_lowercase().as_str(),
                        "url" | "link" | "href"
                    )
                }) else {
                    return Err("CSV feed needs a url, link or href column".into());
                };
                for row in reader.records() {
                    let row = row.map_err(|err| format!("CSV row error: {err}"))?;
                    if let Some(link) = row.get(col).and_then(|s| checked_link(&base, s, spec)) {
                        if seen.insert(link.clone()) {
                            seeds.push(link);
                            if seeds.len() >= limit {
                                break;
                            }
                        }
                    }
                }
            }
        }
        CrawlTemplate::Shopify => {
            for source in &spec.start_urls {
                let site = valid_url(source)?;
                for page_index in 1..=20 {
                    if seeds.len() >= limit {
                        break;
                    }
                    let mut catalog = site
                        .join("/products.json")
                        .map_err(|e| format!("invalid Shopify URL: {e}"))?;
                    catalog
                        .query_pairs_mut()
                        .append_pair("limit", "250")
                        .append_pair("page", &page_index.to_string());
                    let (base, body) = load(&catalog, spec, fetcher, &mut robots).await?;
                    let value: serde_json::Value = serde_json::from_str(&body)
                        .map_err(|e| format!("invalid Shopify products JSON: {e}"))?;
                    let products = value
                        .get("products")
                        .and_then(|p| p.as_array())
                        .ok_or("Shopify response has no products array")?;
                    for product in products {
                        let Some(handle) = product.get("handle").and_then(|v| v.as_str()) else {
                            continue;
                        };
                        if handle.is_empty()
                            || !handle
                                .bytes()
                                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
                        {
                            continue;
                        }
                        if let Some(link) =
                            checked_link(&base, &format!("/products/{handle}"), spec)
                        {
                            if seen.insert(link.clone()) {
                                seeds.push(link);
                                if seeds.len() >= limit {
                                    break;
                                }
                            }
                        }
                    }
                    if products.len() < 250 {
                        break;
                    }
                }
            }
        }
        CrawlTemplate::Crawl | CrawlTemplate::Content => unreachable!(),
    }
    Ok(seeds)
}

// ---------------------------------------------------------------------------
// Template spider classes
//
// `scrapling.spiders.templates`は6つの`Spider`サブクラスを定義する。この層は
// 同じ意味をこのクレートの共通スケジューラの上に写す。各テンプレートは1つの
// `TemplateBase`を持ち、継承項目(`start_requests`、`start`、`stream`、`stats`、
// `pause`、`on_start`、`on_close`、`on_error`、`on_scraped_item`、`is_blocked`、
// `retry_blocked_request`、`configure_sessions`、`__init__`)を1か所で実装する。
// テンプレート固有の挙動だけを各`parse`系メソッドに置く。
// ---------------------------------------------------------------------------

use super::crawl_with_parser_and_control;
use super::page_links;
use super::AddOptions;
use super::CrawlControl;
use super::CrawlItem;
use super::CrawlStats;
use super::CrawlSummary;
use super::ParseFuture;
use super::SessionManager;
use super::SessionSpec;
use super::SpiderEvent;
use super::SpiderOutput;
use super::SpiderParser;
use super::SpiderRequest;
use super::{LogFormat, SpiderLogLevel, SpiderLogger};
use regex::Regex;
use rustscrapling_dom::html5_backend::{parse_html, Html5Options};
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Mutex, MutexGuard};

/// 本家`Spider.BLOCKED_CODES`。既定の`is_blocked`判定に使う。
const BLOCKED_CODES: [u16; 9] = [401, 403, 407, 429, 444, 500, 502, 503, 504];
const MAX_FILENAME_CHARS: usize = 150;
const COLLECTIONS_URL: &str = "https://{website}/collections.json?page={page}&limit=250";
const PRODUCTS_URL: &str =
    "https://{website}/collections/{handle}/products.json?page={page}&limit=250";
const PRODUCT_URL: &str = "https://{website}/collections/{handle}/products/{product_handle}";

/// 本家`LinkExtractor`の既定の除外拡張子(links.pyの`IGNORED_EXTENSIONS`)。
const IGNORED_EXTENSIONS: [&str; 91] = [
    "7z", "7zip", "bz2", "rar", "tar", "tar.gz", "xz", "zip", "mng", "pct", "bmp", "gif", "jpg",
    "jpeg", "png", "pst", "psp", "tif", "tiff", "ai", "drw", "dxf", "eps", "ps", "svg", "cdr",
    "ico", "webp", "mp3", "wma", "ogg", "wav", "ra", "aac", "mid", "au", "aiff", "3gp", "asf",
    "asx", "avi", "mov", "mp4", "mpg", "qt", "rm", "swf", "wmv", "m4a", "m4v", "flv", "webm",
    "xls", "xlsm", "xlsx", "xltm", "xltx", "potm", "potx", "ppt", "pptm", "pptx", "pps", "doc",
    "docb", "docm", "docx", "dotm", "dotx", "odt", "ods", "odg", "odp", "css", "pdf", "exe", "bin",
    "rss", "dmg", "iso", "apk", "jar", "sh", "rb", "js", "hta", "bat", "cpl", "msi", "msp", "py",
];

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// 本家`CrawlSpider.crawl_strategy`。型はSpider本体の`scheduler::CrawlStrategy`を共有する。
pub use crate::scheduler::CrawlStrategy;

/// 本家`CrawlStats`。エンジンが共有カウンタを更新するので、`stream`の実行中も
/// 同じ値を読める。名前は本家に合わせて残す。
pub type TemplateStats = CrawlSummary;

/// `start`の戻り値。本家`CrawlResult`に相当する。
#[derive(Clone, Debug, Default)]
pub struct TemplateRun {
    pub summary: CrawlSummary,
    pub items: Vec<Value>,
    pub paused: bool,
}

/// 実行中でも読める統計ハンドル。`stream`のようにスパイダーを借用している
/// 場所から本家`spider.stats`相当の値を読むために使う。
#[derive(Clone)]
pub struct StatsHandle {
    stats: CrawlStats,
    running: Arc<AtomicBool>,
}

impl StatsHandle {
    pub fn stats(&self) -> Result<TemplateStats, String> {
        if !self.running.load(Ordering::SeqCst) {
            return Err("No active crawl. Use this inside `stream()`.".into());
        }
        Ok(self.stats.snapshot())
    }
}

/// `pause`を実行中の`stream`へ伝えるハンドル。本家`Spider.pause`と同じく、
/// 実行中のエンジンへ graceful pause を要求する。
#[derive(Clone)]
pub struct PauseHandle {
    control: Arc<Mutex<Option<CrawlControl>>>,
}

impl PauseHandle {
    pub fn pause(&self) {
        if let Some(control) = lock(&self.control).as_ref() {
            control.request_pause();
        }
    }

    pub fn paused(&self) -> bool {
        lock(&self.control)
            .as_ref()
            .is_some_and(CrawlControl::pause_requested)
    }
}

/// 利用者が差し込むコールバックと、本家`Spider`で上書きできるフック。
/// Rustにはメソッド差し替えがないため、上書き対象をここへ集める。
pub trait TemplateCallbacks: Send + Sync {
    /// `Request.callback`に対応する本体。`None`のコールバックは各テンプレートが処理する。
    fn call<'a>(&'a self, name: &'a str, page: &'a CrawlItem) -> ParseFuture<'a>;

    /// 本家`Spider.on_error`。
    fn on_error<'a>(&'a self, _page: &'a CrawlItem) -> ParseFuture<'a> {
        Box::pin(async { Ok(Vec::new()) })
    }

    /// 本家`Spider.is_blocked`。
    fn is_blocked(&self, status: u16) -> bool {
        BLOCKED_CODES.contains(&status)
    }

    /// 本家`Spider.retry_blocked_request`。既定は要求をそのまま返す。
    fn retry_blocked_request(&self, request: SpiderRequest, _status: u16) -> SpiderRequest {
        request
    }

    /// 本家`Spider.on_scraped_item`。`None`を返すと項目は捨てられる。
    fn on_scraped_item(&self, item: Value) -> Option<Value> {
        Some(item)
    }
}

/// 6テンプレートが共有する「`Spider`から継承した部分」の実体。
pub struct TemplateBase {
    name: String,
    spec: CrawlSpec,
    /// 本家`SessionManager`の登録内容。`configure_sessions`は`&self`で
    /// 呼べる必要がある(本家も`Spider.__init__`から同名メソッドを呼ぶだけ)ため、
    /// 内部可変性を持たせる。
    sessions: Arc<Mutex<SessionManager<SessionSpec>>>,
    callbacks: Option<Arc<dyn TemplateCallbacks>>,
    stats: CrawlStats,
    warnings: Arc<Mutex<Vec<String>>>,
    log_counts: Arc<Mutex<BTreeMap<String, usize>>>,
    /// 本家`self.logger`。コンソール(stderr)と`log_file`のハンドラを持ち、
    /// `logging_level`未満の記録は捨てる。
    logger: SpiderLogger,
    lifecycle: Arc<Mutex<Vec<String>>>,
    control: Arc<Mutex<Option<CrawlControl>>>,
    running: Arc<AtomicBool>,
}

impl TemplateBase {
    /// 本家`Spider.__init__`相当。名前を必須にし、既定セッションを1つ追加する。
    pub fn new(name: impl Into<String>, spec: CrawlSpec) -> Result<Self, String> {
        let name = name.into();
        if name.trim().is_empty() {
            return Err("spider must have a name.".into());
        }
        // 本家`Spider.__init__`: ロガー(コンソール+任意のファイル)を先に作り、
        // 設定不正は生成時に型付きで返す。フォーマッタの`{spider_name}`と
        // `%(...)s`は`LogFormat`が検証済み。
        let format = LogFormat::new(
            spec.logging_format.clone(),
            spec.logging_date_format.clone(),
        )?;
        let logger = SpiderLogger::new(
            name.clone(),
            spec.logging_level,
            format,
            spec.log_file.as_deref(),
        )?;
        let base = Self {
            name,
            spec,
            sessions: Arc::new(Mutex::new(SessionManager::new())),
            callbacks: None,
            stats: CrawlStats::default(),
            warnings: Arc::new(Mutex::new(Vec::new())),
            log_counts: Arc::new(Mutex::new(BTreeMap::new())),
            logger,
            lifecycle: Arc::new(Mutex::new(Vec::new())),
            control: Arc::new(Mutex::new(None)),
            running: Arc::new(AtomicBool::new(false)),
        };
        base.configure_sessions()?;
        Ok(base)
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn spec(&self) -> &CrawlSpec {
        &self.spec
    }

    pub fn spec_mut(&mut self) -> &mut CrawlSpec {
        &mut self.spec
    }

    pub fn start_urls(&self) -> &[String] {
        &self.spec.start_urls
    }

    pub fn allowed_domains(&self) -> &[String] {
        &self.spec.allowed_domains
    }

    /// 本家`configure_sessions`。既定実装は`default`セッションを1つ登録する。
    /// セッションを1つも登録しない上書きは、本家と同じ文言で失敗する。
    pub fn configure_sessions(&self) -> Result<(), String> {
        let mut sessions = SessionManager::new();
        self.session_declarations(&mut sessions)?;
        if sessions.is_empty() {
            let message = format!(
                "{}.configure_sessions() did not add any sessions",
                self.name
            );
            return Err(message);
        }
        *lock(&self.sessions) = sessions;
        Ok(())
    }

    /// `configure_sessions`の宣言だけを行う。`SpiderParser`実装から呼ぶ。
    /// 既定は本家と同じく静的セッション`default`を1つ。
    pub fn session_declarations(
        &self,
        manager: &mut SessionManager<SessionSpec>,
    ) -> Result<(), String> {
        manager
            .add(
                super::DEFAULT_SESSION,
                SessionSpec::static_session(),
                AddOptions::new(),
            )
            .map_err(|error| error.to_string())?;
        Ok(())
    }

    pub fn add_session(&self, session_id: impl Into<String>) {
        let _ = lock(&self.sessions).add(
            session_id.into(),
            SessionSpec::static_session(),
            AddOptions::new(),
        );
    }

    pub fn sessions(&self) -> Vec<String> {
        lock(&self.sessions).session_ids()
    }

    pub fn default_session_id(&self) -> String {
        lock(&self.sessions)
            .default_session_id()
            .unwrap_or(super::DEFAULT_SESSION)
            .to_owned()
    }

    /// 本家`SessionManager.fetch`の振り分け先。空の`sid`は既定セッション。
    pub fn request_session(&self, request: &SpiderRequest) -> Option<String> {
        Some(if request.sid.is_empty() {
            self.default_session_id()
        } else {
            request.sid.clone()
        })
    }

    pub fn with_callbacks(mut self, callbacks: Arc<dyn TemplateCallbacks>) -> Self {
        self.callbacks = Some(callbacks);
        self
    }

    pub fn callbacks(&self) -> Option<&Arc<dyn TemplateCallbacks>> {
        self.callbacks.as_ref()
    }

    /// 本家`self.logger`。
    pub fn logger(&self) -> &SpiderLogger {
        &self.logger
    }

    /// 本家`logger.warning`相当。ロガーへ書き、`LogCounterHandler`と同じく
    /// レベル別に数え、同じ文言を警告一覧にも残す。
    pub fn warn(&self, message: impl Into<String>) {
        let message = message.into();
        self.log(SpiderLogLevel::Warning, &message);
        lock(&self.warnings).push(message);
    }

    /// 本家`self.logger.log(level, message)`: ロガーへ書き、件数を数える。
    pub fn log(&self, level: SpiderLogLevel, message: &str) {
        self.logger.log(level, message);
        self.record_log(level.key());
    }

    /// 本家`LogCounterHandler`: レベル別の件数を記録する。
    pub fn record_log(&self, level: &str) {
        let counts = {
            let mut counts = lock(&self.log_counts);
            *counts.entry(level.to_owned()).or_insert(0) += 1;
            counts.clone()
        };
        self.stats
            .update(|summary| summary.log_levels_counter = counts);
    }

    /// 本家`Spider._log_counter.get_counts()`。
    pub fn log_levels_counter(&self) -> BTreeMap<String, usize> {
        lock(&self.log_counts).clone()
    }

    pub fn warnings(&self) -> Vec<String> {
        lock(&self.warnings).clone()
    }

    pub fn take_warnings(&self) -> Vec<String> {
        std::mem::take(&mut *lock(&self.warnings))
    }

    pub fn lifecycle(&self) -> Vec<String> {
        lock(&self.lifecycle).clone()
    }

    pub fn stats_handle(&self) -> StatsHandle {
        StatsHandle {
            stats: self.stats.clone(),
            running: Arc::clone(&self.running),
        }
    }

    /// エンジンへ渡す共有統計。`SpiderParser::live_stats`から返す。
    pub fn live_stats(&self) -> CrawlStats {
        self.stats.clone()
    }

    pub fn pause_handle(&self) -> PauseHandle {
        PauseHandle {
            control: Arc::clone(&self.control),
        }
    }

    /// 本家`Spider.stats`。実行中以外は本家と同じくエラーにする。
    pub fn stats(&self) -> Result<TemplateStats, String> {
        if !self.running.load(Ordering::SeqCst) {
            return Err("No active crawl. Use this inside `stream()`.".into());
        }
        Ok(self.stats.snapshot())
    }

    /// 本家`Spider.pause`。実行中のエンジンへ graceful pause を要求する。
    /// 本家と同じく、チェックポイント(`crawldir`)が無い実行では停止だけして
    /// `paused`にはならない。
    pub fn pause(&self) -> Result<(), String> {
        match lock(&self.control).as_ref() {
            Some(control) => {
                control.request_pause();
                Ok(())
            }
            None => Err("No active crawl to stop".into()),
        }
    }

    /// 本家`Spider.start_requests`。`start_urls`を既定セッションで順に返す。
    pub fn start_requests(&self) -> Result<Vec<SpiderRequest>, String> {
        if self.spec.start_urls.is_empty() {
            let message = "Spider has no starting point; set `start_urls` or override it.";
            return Err(message.into());
        }
        let requests = self
            .spec
            .start_urls
            .iter()
            .map(|url| SpiderRequest::new(url.clone()));
        Ok(requests.collect())
    }

    /// 本家`Response.follow`。相対URLを解決し、元のメタ情報とRefererを引き継ぐ。
    pub fn follow(
        &self,
        page: &CrawlItem,
        target: &str,
        callback: Option<String>,
        priority: Option<i32>,
    ) -> SpiderRequest {
        let target = target.trim();
        let joined = valid_url(&page.url)
            .ok()
            .and_then(|base| base.join(target).ok());
        let url = match joined {
            Some(mut resolved) => {
                resolved.set_fragment(None);
                resolved.to_string()
            }
            None => target.to_string(),
        };
        let mut request = SpiderRequest::new(url);
        request.callback = callback;
        request.meta = page.meta.clone();
        request.priority = priority.unwrap_or_default();
        request.headers.insert("Referer".into(), page.url.clone());
        request
    }

    pub fn is_blocked(&self, status: u16) -> bool {
        match &self.callbacks {
            Some(callbacks) => callbacks.is_blocked(status),
            None => BLOCKED_CODES.contains(&status),
        }
    }

    pub fn retry_blocked_request(&self, request: SpiderRequest, status: u16) -> SpiderRequest {
        match &self.callbacks {
            Some(callbacks) => callbacks.retry_blocked_request(request, status),
            None => request,
        }
    }

    pub fn on_scraped_item(&self, item: Value) -> Option<Value> {
        match &self.callbacks {
            Some(callbacks) => callbacks.on_scraped_item(item),
            None => Some(item),
        }
    }

    #[allow(clippy::needless_lifetimes)]
    pub fn on_error<'a>(&'a self, page: &'a CrawlItem) -> ParseFuture<'a> {
        match &self.callbacks {
            Some(callbacks) => callbacks.on_error(page),
            None => Box::pin(async { Ok(Vec::new()) }),
        }
    }

    /// 利用者コールバックへの振り分け。未登録の名前は型付きのエラーにする。
    #[allow(clippy::needless_lifetimes)]
    pub fn dispatch<'a>(&'a self, name: &'a str, page: &'a CrawlItem) -> ParseFuture<'a> {
        match &self.callbacks {
            Some(callbacks) => callbacks.call(name, page),
            None => {
                let message = format!("{} has no handler for callback {name:?}", self.name);
                Box::pin(async move { Err(message) })
            }
        }
    }

    /// 本家`on_start`。`resuming`はチェックポイントの有無で決まる。
    pub fn on_start(&mut self, resuming: bool) {
        let label = if resuming { "start:resuming" } else { "start" };
        lock(&self.lifecycle).push(label.to_string());
    }

    /// 本家`on_close`。
    pub fn on_close(&mut self) {
        lock(&self.lifecycle).push("close".to_string());
    }

    /// これから走る実行がチェックポイントからの再開になるか。
    pub fn resuming(&self) -> bool {
        let state = self
            .spec
            .crawldir
            .as_ref()
            .map(|dir| dir.join("crawl-state.json"));
        state.is_some_and(|path| path.is_file())
    }

    /// テンプレート固有の`start_requests`を種にして共有スケジューラを走らせる。
    /// 種の解決(`resolve_seeds`)はテンプレート層が済ませているので、共通仕様は
    /// `template = "crawl"`として渡し、二重解決を避ける。
    pub async fn run<F>(
        &self,
        parser: &dyn SpiderParser,
        seeds: Vec<String>,
        fetcher: Arc<dyn Fetcher>,
        mut emit: F,
    ) -> Result<TemplateRun, String>
    where
        F: FnMut(&Value),
    {
        if self.running.swap(true, Ordering::SeqCst) {
            let message = format!("spider `{}` is already running", self.name);
            return Err(message);
        }
        let spec = match self.run_spec(seeds) {
            Ok(spec) => spec,
            Err(err) => {
                self.running.store(false, Ordering::SeqCst);
                return Err(err);
            }
        };
        // `pause()` reaches the running engine through this slot, and the
        // engine reports `paused`/statistics through the shared counters.
        let control = CrawlControl::new();
        *lock(&self.control) = Some(control.clone());
        let result = crawl_with_parser_and_control(&spec, fetcher, parser, &control, |event| {
            if let SpiderEvent::Item(item) = event {
                emit(item);
            }
            Ok(())
        })
        .await;
        *lock(&self.control) = None;
        self.running.store(false, Ordering::SeqCst);
        result.map(|mut summary| {
            summary.log_levels_counter = self.log_levels_counter();
            TemplateRun {
                paused: summary.paused,
                summary,
                items: Vec::new(),
            }
        })
    }

    fn run_spec(&self, seeds: Vec<String>) -> Result<CrawlSpec, String> {
        let mut spec = self.spec.clone();
        spec.template = CrawlTemplate::Crawl;
        spec.start_urls = seeds;
        spec.validate()?;
        Ok(spec)
    }
}

fn compile_pattern(pattern: &str) -> Result<Regex, String> {
    Regex::new(pattern).map_err(|err| format!("invalid link pattern {pattern}: {err}"))
}

fn domain_matches(host: &str, domain: &str) -> bool {
    if domain.is_empty() {
        return false;
    }
    host == domain || host.ends_with(&format!(".{domain}"))
}

/// 本家`LinkExtractor`のURL判定部分。CSS/XPathによる抽出範囲の限定は、
/// セレクタ層への依存を増やさないため未対応。
#[derive(Clone, Debug)]
pub struct TemplateLinkExtractor {
    allow: Vec<Regex>,
    deny: Vec<Regex>,
    allow_domains: Vec<String>,
    deny_domains: Vec<String>,
    deny_extensions: HashSet<String>,
}

impl Default for TemplateLinkExtractor {
    fn default() -> Self {
        Self::new()
    }
}

impl TemplateLinkExtractor {
    pub fn new() -> Self {
        let deny_extensions = IGNORED_EXTENSIONS.iter().map(|ext| (*ext).to_string());
        Self {
            allow: Vec::new(),
            deny: Vec::new(),
            allow_domains: Vec::new(),
            deny_domains: Vec::new(),
            deny_extensions: deny_extensions.collect(),
        }
    }

    pub fn with_allow(mut self, pattern: &str) -> Result<Self, String> {
        self.allow.push(compile_pattern(pattern)?);
        Ok(self)
    }

    pub fn with_deny(mut self, pattern: &str) -> Result<Self, String> {
        self.deny.push(compile_pattern(pattern)?);
        Ok(self)
    }

    pub fn with_allow_domain(mut self, domain: &str) -> Self {
        self.allow_domains.push(domain.to_ascii_lowercase());
        self
    }

    pub fn with_deny_domain(mut self, domain: &str) -> Self {
        self.deny_domains.push(domain.to_ascii_lowercase());
        self
    }

    /// 本家の`deny_extensions=None`と同じく、拡張子による除外をやめる。
    pub fn without_denied_extensions(mut self) -> Self {
        self.deny_extensions.clear();
        self
    }

    pub fn with_denied_extensions<I, S>(mut self, extensions: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        let mut denied = HashSet::new();
        for extension in extensions {
            let extension: String = extension.into();
            let trimmed = extension.trim_start_matches('.');
            denied.insert(trimmed.to_ascii_lowercase());
        }
        self.deny_extensions = denied;
        self
    }

    /// 本家`LinkExtractor.matches`。応答本文を持たないURL単体の判定。
    pub fn matches(&self, url: &str) -> bool {
        let Ok(parsed) = Url::parse(url) else {
            return false;
        };
        if !matches!(parsed.scheme(), "http" | "https") {
            return false;
        }
        if self.extension_is_denied(parsed.path()) {
            return false;
        }
        if !self.allow.is_empty() && !self.allow.iter().any(|rule| rule.is_match(url)) {
            return false;
        }
        if self.deny.iter().any(|rule| rule.is_match(url)) {
            return false;
        }
        let host = parsed.host_str().unwrap_or_default().to_ascii_lowercase();
        self.domain_passes(&host)
    }

    fn extension_is_denied(&self, path: &str) -> bool {
        if self.deny_extensions.is_empty() {
            return false;
        }
        let last = path
            .rsplit('/')
            .next()
            .unwrap_or_default()
            .to_ascii_lowercase();
        if !last.contains('.') {
            return false;
        }
        let parts: Vec<&str> = last.split('.').collect();
        (1..parts.len())
            .filter(|index| !parts[*index].is_empty())
            .any(|index| self.deny_extensions.contains(&parts[index..].join(".")))
    }

    fn domain_passes(&self, host: &str) -> bool {
        let allowed = self.allow_domains.is_empty()
            || self
                .allow_domains
                .iter()
                .any(|domain| domain_matches(host, domain));
        if !allowed {
            return false;
        }
        !self
            .deny_domains
            .iter()
            .any(|domain| domain_matches(host, domain))
    }

    /// 本家`LinkExtractor.extract`。`<a>`/`<area>`のリンクを相対解決して絞り込む。
    pub fn extract(&self, base: &str, html: &str) -> Vec<String> {
        let links = page_links(base, html);
        links.into_iter().filter(|url| self.matches(url)).collect()
    }
}

/// 本家`CrawlRule.process_request`の型。要求を差し替えてもよい。
pub type ProcessRequestFn = Arc<dyn Fn(SpiderRequest, &CrawlItem) -> SpiderRequest + Send + Sync>;

/// 本家`CrawlRule`。応答からリンクを抽出し、callbackとpriorityを付けて返す。
#[derive(Clone)]
pub struct CrawlRule {
    pub link_extractor: TemplateLinkExtractor,
    pub callback: Option<String>,
    pub priority: Option<i32>,
    pub process_request: Option<ProcessRequestFn>,
}

impl CrawlRule {
    pub fn new(link_extractor: TemplateLinkExtractor) -> Self {
        let callback = None;
        let priority = None;
        let process_request = None;
        Self {
            link_extractor,
            callback,
            priority,
            process_request,
        }
    }

    pub fn callback(mut self, name: impl Into<String>) -> Self {
        self.callback = Some(name.into());
        self
    }

    pub fn priority(mut self, priority: i32) -> Self {
        self.priority = Some(priority);
        self
    }

    pub fn process_request<F>(mut self, process: F) -> Self
    where
        F: Fn(SpiderRequest, &CrawlItem) -> SpiderRequest + Send + Sync + 'static,
    {
        self.process_request = Some(Arc::new(process));
        self
    }
}

impl std::fmt::Debug for CrawlRule {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("CrawlRule")
            .field("callback", &self.callback)
            .field("priority", &self.priority)
            .field("has_process_request", &self.process_request.is_some())
            .finish()
    }
}

fn follow_rules(base: &TemplateBase, rules: &[CrawlRule], page: &CrawlItem) -> Vec<SpiderOutput> {
    let html = page.body.as_deref().unwrap_or_default();
    let mut outputs = Vec::new();
    for rule in rules {
        let links = rule.link_extractor.extract(&page.url, html);
        for url in links {
            let callback = rule.callback.clone().or_else(|| page.callback.clone());
            let mut request = base.follow(page, &url, callback, rule.priority);
            if let Some(process) = &rule.process_request {
                request = process(request, page);
            }
            outputs.push(SpiderOutput::Request(request));
        }
    }
    outputs
}

/// 本家`CrawlSpider`。`rules()`によるリンク追跡だけを行う。
pub struct CrawlSpider {
    base: TemplateBase,
    rules: Vec<CrawlRule>,
    crawl_strategy: CrawlStrategy,
}

impl CrawlSpider {
    pub fn new(name: impl Into<String>, spec: CrawlSpec) -> Result<Self, String> {
        let base = TemplateBase::new(name, spec)?;
        Ok(Self {
            base,
            rules: Vec::new(),
            crawl_strategy: CrawlStrategy::Bfs,
        })
    }

    pub fn with_rules(mut self, rules: Vec<CrawlRule>) -> Self {
        self.rules = rules;
        self
    }

    /// 本家`CrawlSpider.crawl_strategy`。幅優先と深さ優先の両方をスケジューラが扱う。
    pub fn with_strategy(mut self, strategy: CrawlStrategy) -> Result<Self, String> {
        self.crawl_strategy = strategy;
        self.base.spec_mut().crawl_strategy = strategy;
        Ok(self)
    }

    pub fn crawl_strategy(&self) -> CrawlStrategy {
        self.crawl_strategy
    }

    /// 本家`Spider.start_requests`の継承。`start_urls`を順に返す。
    pub fn start_requests(&self) -> Result<Vec<SpiderRequest>, String> {
        self.base.start_requests()
    }

    /// 本家`CrawlSpider.rules`。既定は空で、リンクを一切追わない。
    pub fn rules(&self) -> Vec<CrawlRule> {
        self.rules.clone()
    }

    pub fn set_rules(&mut self, rules: Vec<CrawlRule>) {
        self.rules = rules;
    }

    /// 本家`CrawlSpider.parse`。規則ごとに一致リンクを要求へ変えて返す。
    pub fn parse(&self, page: &CrawlItem) -> Result<Vec<SpiderOutput>, String> {
        Ok(follow_rules(&self.base, &self.rules, page))
    }
}

impl SpiderParser for CrawlSpider {
    fn parse<'a>(&'a self, page: &'a CrawlItem) -> ParseFuture<'a> {
        Box::pin(async move {
            match page.callback.as_deref() {
                None | Some("parse") => CrawlSpider::parse(self, page),
                Some(name) => self.base.dispatch(name, page).await,
            }
        })
    }

    fn retry_blocked_request(&self, request: SpiderRequest, status: u16) -> SpiderRequest {
        self.base.retry_blocked_request(request, status)
    }

    fn live_stats(&self) -> Option<CrawlStats> {
        Some(self.base.live_stats())
    }

    fn spider_name(&self) -> &str {
        self.base.name()
    }

    fn configure_sessions(&self, manager: &mut SessionManager<SessionSpec>) -> Result<(), String> {
        self.base.session_declarations(manager)
    }

    fn request_session(&self, request: &SpiderRequest) -> Option<String> {
        self.base.request_session(request)
    }

    fn on_error<'a>(&'a self, page: &'a CrawlItem) -> ParseFuture<'a> {
        self.base.on_error(page)
    }

    fn on_scraped_item(&self, item: Value) -> Option<Value> {
        self.base.on_scraped_item(item)
    }
}

/// 本家`XMLFeedSpider`が`parse_node`へ渡す、名前空間を落とした要素。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FeedNode {
    name: String,
    text: Option<String>,
    attributes: BTreeMap<String, String>,
    children: Vec<FeedNode>,
}

impl FeedNode {
    fn from_document(node: &roxmltree::Node<'_, '_>) -> Self {
        let name = node.tag_name().name().to_string();
        let text = node.children().find(|child| child.is_text());
        let text = text.and_then(|child| child.text()).map(str::to_string);
        let mut attributes = BTreeMap::new();
        for attribute in node.attributes() {
            attributes.insert(attribute.name().to_string(), attribute.value().to_string());
        }
        let children = node
            .children()
            .filter(|child| child.is_element())
            .map(|child| Self::from_document(&child))
            .collect();
        Self {
            name,
            text,
            attributes,
            children,
        }
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn text(&self) -> Option<&str> {
        self.text.as_deref()
    }

    pub fn attr(&self, name: &str) -> Option<&str> {
        self.attributes.get(name).map(String::as_str)
    }

    pub fn children(&self) -> &[FeedNode] {
        &self.children
    }

    pub fn find(&self, name: &str) -> Option<&FeedNode> {
        self.children.iter().find(|child| child.name == name)
    }

    pub fn findtext(&self, name: &str) -> Option<&str> {
        self.find(name).and_then(FeedNode::text)
    }
}

/// 本家`XMLFeedSpider.parse_node`の実装先。
pub trait XmlFeedHandler: Send + Sync {
    fn parse_node(&self, page: &CrawlItem, node: &FeedNode) -> Result<Vec<SpiderOutput>, String>;
}

/// 本家`XMLFeedSpider`。`itertag`に一致するノードを`parse_node`へ渡す。
pub struct XmlFeedSpider {
    base: TemplateBase,
    itertag: String,
    namespaces: Vec<(String, String)>,
    handler: Option<Arc<dyn XmlFeedHandler>>,
}

impl XmlFeedSpider {
    pub fn new(name: impl Into<String>, spec: CrawlSpec) -> Result<Self, String> {
        let base = TemplateBase::new(name, spec)?;
        let itertag = "item".to_string();
        Ok(Self {
            base,
            itertag,
            namespaces: Vec::new(),
            handler: None,
        })
    }

    pub fn with_handler(mut self, handler: Arc<dyn XmlFeedHandler>) -> Self {
        self.handler = Some(handler);
        self
    }

    pub fn with_itertag(mut self, itertag: impl Into<String>) -> Self {
        self.itertag = itertag.into();
        self
    }

    pub fn with_namespaces(mut self, namespaces: Vec<(String, String)>) -> Self {
        self.namespaces = namespaces;
        self
    }

    pub fn itertag(&self) -> &str {
        &self.itertag
    }

    /// 本家`Spider.start_requests`の継承。フィードURLを順に返す。
    pub fn start_requests(&self) -> Result<Vec<SpiderRequest>, String> {
        self.base.start_requests()
    }

    /// 本家`XMLFeedSpider.parse`。壊れたXMLは警告だけ残して項目を出さない。
    pub fn parse(&self, page: &CrawlItem) -> Result<Vec<SpiderOutput>, String> {
        let (namespace, name) = self.wanted_tag()?;
        let body = page.body.as_deref().unwrap_or_default();
        let document = match roxmltree::Document::parse(body) {
            Ok(document) => document,
            Err(err) => {
                let message = format!("Failed to parse XML feed from {}: {err}", page.url);
                self.base.warn(message);
                return Ok(Vec::new());
            }
        };
        let handler = match &self.handler {
            Some(handler) => handler,
            None => {
                let message = format!("{} must implement parse_node() method", self.base.name());
                return Err(message);
            }
        };
        let mut outputs = Vec::new();
        for node in document.descendants().filter(|node| node.is_element()) {
            let tag = node.tag_name();
            if tag.name() != name {
                continue;
            }
            let namespace_matches = namespace
                .as_deref()
                .is_none_or(|wanted| tag.namespace() == Some(wanted));
            if !namespace_matches {
                continue;
            }
            let stripped = FeedNode::from_document(&node);
            outputs.extend(handler.parse_node(page, &stripped)?);
        }
        Ok(outputs)
    }

    fn wanted_tag(&self) -> Result<(Option<String>, String), String> {
        let Some((prefix, name)) = self.itertag.rsplit_once(':') else {
            return Ok((None, self.itertag.clone()));
        };
        let namespace = self.namespaces.iter().find(|(key, _)| key == prefix);
        let namespace = namespace
            .map(|(_, uri)| uri.clone())
            .ok_or_else(|| format!("`itertag` prefix {prefix:?} is not defined in `namespaces`"))?;
        Ok((Some(namespace), name.to_string()))
    }
}

impl SpiderParser for XmlFeedSpider {
    fn parse<'a>(&'a self, page: &'a CrawlItem) -> ParseFuture<'a> {
        Box::pin(async move {
            match page.callback.as_deref() {
                None | Some("parse") => XmlFeedSpider::parse(self, page),
                Some(name) => self.base.dispatch(name, page).await,
            }
        })
    }

    fn retry_blocked_request(&self, request: SpiderRequest, status: u16) -> SpiderRequest {
        self.base.retry_blocked_request(request, status)
    }

    fn live_stats(&self) -> Option<CrawlStats> {
        Some(self.base.live_stats())
    }

    fn spider_name(&self) -> &str {
        self.base.name()
    }

    fn configure_sessions(&self, manager: &mut SessionManager<SessionSpec>) -> Result<(), String> {
        self.base.session_declarations(manager)
    }

    fn request_session(&self, request: &SpiderRequest) -> Option<String> {
        self.base.request_session(request)
    }

    fn on_error<'a>(&'a self, page: &'a CrawlItem) -> ParseFuture<'a> {
        self.base.on_error(page)
    }

    fn on_scraped_item(&self, item: Value) -> Option<Value> {
        self.base.on_scraped_item(item)
    }
}

/// 本家`CSVFeedSpider.parse_row`の実装先。
pub trait CsvFeedHandler: Send + Sync {
    fn parse_row(
        &self,
        page: &CrawlItem,
        row: &serde_json::Map<String, Value>,
    ) -> Result<Vec<SpiderOutput>, String>;
}

/// 本家`CSVFeedSpider`。`delimiter`/`quotechar`/`headers`を反映して行を渡す。
pub struct CsvFeedSpider {
    base: TemplateBase,
    delimiter: u8,
    quotechar: u8,
    headers: Option<Vec<String>>,
    handler: Option<Arc<dyn CsvFeedHandler>>,
}

impl CsvFeedSpider {
    pub fn new(name: impl Into<String>, spec: CrawlSpec) -> Result<Self, String> {
        let base = TemplateBase::new(name, spec)?;
        let delimiter = b',';
        let quotechar = b'"';
        Ok(Self {
            base,
            delimiter,
            quotechar,
            headers: None,
            handler: None,
        })
    }

    pub fn with_handler(mut self, handler: Arc<dyn CsvFeedHandler>) -> Self {
        self.handler = Some(handler);
        self
    }

    pub fn with_delimiter(mut self, delimiter: u8) -> Self {
        self.delimiter = delimiter;
        self
    }

    pub fn with_quotechar(mut self, quotechar: u8) -> Self {
        self.quotechar = quotechar;
        self
    }

    /// `headers`未設定なら1行目をヘッダーとして読む(本家と同じ)。
    pub fn with_headers(mut self, headers: Vec<String>) -> Self {
        self.headers = Some(headers);
        self
    }

    /// 本家`Spider.start_requests`の継承。フィードURLを順に返す。
    pub fn start_requests(&self) -> Result<Vec<SpiderRequest>, String> {
        self.base.start_requests()
    }

    /// 本家`CSVFeedSpider.parse`。BOMを除き、行ごとに`parse_row`へ渡す。
    pub fn parse(&self, page: &CrawlItem) -> Result<Vec<SpiderOutput>, String> {
        let handler = match &self.handler {
            Some(handler) => handler,
            None => {
                let message = format!("{} must implement parse_row() method", self.base.name());
                return Err(message);
            }
        };
        let body = page.body.as_deref().unwrap_or_default();
        let text = body.strip_prefix('\u{feff}').unwrap_or(body);
        let mut builder = csv::ReaderBuilder::new();
        builder.delimiter(self.delimiter).quote(self.quotechar);
        builder.has_headers(false).flexible(true);
        let mut records = builder.from_reader(text.as_bytes()).into_records();
        let headers = match &self.headers {
            Some(headers) => headers.clone(),
            None => match records.next() {
                Some(Ok(record)) => record.iter().map(str::to_string).collect(),
                Some(Err(err)) => {
                    self.base.warn(format!("Failed to parse CSV header: {err}"));
                    return Ok(Vec::new());
                }
                None => return Ok(Vec::new()),
            },
        };
        let mut outputs = Vec::new();
        for record in records {
            let record = match record {
                Ok(record) => record,
                Err(err) => {
                    self.base.warn(format!("Failed to parse CSV row: {err}"));
                    continue;
                }
            };
            let mut row = serde_json::Map::new();
            for (index, name) in headers.iter().enumerate() {
                let value = match record.get(index) {
                    Some(value) => Value::String(value.to_string()),
                    None => Value::Null,
                };
                row.insert(name.clone(), value);
            }
            outputs.extend(handler.parse_row(page, &row)?);
        }
        Ok(outputs)
    }
}

impl SpiderParser for CsvFeedSpider {
    fn parse<'a>(&'a self, page: &'a CrawlItem) -> ParseFuture<'a> {
        Box::pin(async move {
            match page.callback.as_deref() {
                None | Some("parse") => CsvFeedSpider::parse(self, page),
                Some(name) => self.base.dispatch(name, page).await,
            }
        })
    }

    fn retry_blocked_request(&self, request: SpiderRequest, status: u16) -> SpiderRequest {
        self.base.retry_blocked_request(request, status)
    }

    fn live_stats(&self) -> Option<CrawlStats> {
        Some(self.base.live_stats())
    }

    fn spider_name(&self) -> &str {
        self.base.name()
    }

    fn configure_sessions(&self, manager: &mut SessionManager<SessionSpec>) -> Result<(), String> {
        self.base.session_declarations(manager)
    }

    fn request_session(&self, request: &SpiderRequest) -> Option<String> {
        self.base.request_session(request)
    }

    fn on_error<'a>(&'a self, page: &'a CrawlItem) -> ParseFuture<'a> {
        self.base.on_error(page)
    }

    fn on_scraped_item(&self, item: Value) -> Option<Value> {
        self.base.on_scraped_item(item)
    }
}

/// 本家`SitemapResult`。`urlset`のURLと`sitemapindex`の子サイトマップ。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SitemapResult {
    pub urls: Vec<String>,
    pub sitemaps: Vec<String>,
}

/// 本家`SitemapSpider`。サイトマップを種にし、`rules()`で振り分ける。
pub struct SitemapSpider {
    base: TemplateBase,
    sitemap_urls: Vec<String>,
    sitemap_follow: Option<TemplateLinkExtractor>,
    sitemap_alternate_links: bool,
    rules: Vec<CrawlRule>,
}

impl SitemapSpider {
    pub fn new(name: impl Into<String>, spec: CrawlSpec) -> Result<Self, String> {
        let base = TemplateBase::new(name, spec)?;
        let sitemap_urls = base.start_urls().to_vec();
        let sitemap_follow = None;
        let sitemap_alternate_links = false;
        let rules = Vec::new();
        Ok(Self {
            base,
            sitemap_urls,
            sitemap_follow,
            sitemap_alternate_links,
            rules,
        })
    }

    pub fn with_sitemap_urls(mut self, urls: Vec<String>) -> Self {
        self.sitemap_urls = urls;
        self
    }

    pub fn with_sitemap_follow(mut self, extractor: TemplateLinkExtractor) -> Self {
        self.sitemap_follow = Some(extractor);
        self
    }

    pub fn with_sitemap_alternate_links(mut self, enabled: bool) -> Self {
        self.sitemap_alternate_links = enabled;
        self
    }

    pub fn with_rules(mut self, rules: Vec<CrawlRule>) -> Self {
        self.rules = rules;
        self
    }

    pub fn sitemap_urls(&self) -> &[String] {
        &self.sitemap_urls
    }

    /// 本家`SitemapSpider.rules`。既定は空で、全URLを`parse`へ回す。
    pub fn rules(&self) -> Vec<CrawlRule> {
        self.rules.clone()
    }

    pub fn set_rules(&mut self, rules: Vec<CrawlRule>) {
        self.rules = rules;
    }

    /// 本家`SitemapSpider.start_requests`。サイトマップ取得には専用コールバックを付ける。
    pub fn start_requests(&self) -> Result<Vec<SpiderRequest>, String> {
        if self.sitemap_urls.is_empty() {
            let message = "`SitemapSpider` needs `sitemap_urls` to be set.";
            return Err(message.into());
        }
        let requests = self
            .sitemap_urls
            .iter()
            .map(|url| SpiderRequest::new(url.clone()).callback("parse_sitemap"));
        Ok(requests.collect())
    }

    /// 本家`SitemapSpider.parse`。上書きされていないことを示す既定実装。
    pub fn parse(&self, _page: &CrawlItem) -> Result<Vec<SpiderOutput>, String> {
        let message = format!("{} must implement parse() method", self.base.name());
        Err(message)
    }

    /// 本家`SitemapSpider._parse_sitemap`。robots.txtも受け付ける。
    pub fn parse_sitemap(&self, page: &CrawlItem) -> Result<Vec<SpiderOutput>, String> {
        let body = page.body.as_deref().unwrap_or_default();
        let parsed_url = Url::parse(&page.url);
        let is_robots = parsed_url.is_ok_and(|url| url.path().ends_with("/robots.txt"));
        if is_robots {
            return Ok(self.robots_requests(page, body));
        }
        let parsed = self.sitemap_body(body);
        let mut outputs = Vec::new();
        for child in parsed.sitemaps {
            let follow = self.sitemap_follow.as_ref();
            if follow.is_some_and(|filter| !filter.matches(&child)) {
                continue;
            }
            let callback = Some("parse_sitemap".to_string());
            outputs.push(SpiderOutput::Request(
                self.base.follow(page, &child, callback, None),
            ));
        }
        let rules = self.rules();
        for url in parsed.urls {
            if let Some(request) = self.dispatch_url(page, &url, &rules) {
                outputs.push(SpiderOutput::Request(request));
            }
        }
        Ok(outputs)
    }

    fn robots_requests(&self, page: &CrawlItem, body: &str) -> Vec<SpiderOutput> {
        let sitemaps = robots_sitemaps(body);
        if sitemaps.is_empty() {
            self.base.warn(format!("No Sitemaps found in {}", page.url));
        }
        sitemaps
            .into_iter()
            .map(|sitemap| {
                let callback = Some("parse_sitemap".to_string());
                SpiderOutput::Request(self.base.follow(page, &sitemap, callback, None))
            })
            .collect()
    }

    fn dispatch_url(
        &self,
        page: &CrawlItem,
        url: &str,
        rules: &[CrawlRule],
    ) -> Option<SpiderRequest> {
        // 本家と同じく、サイトマップ要求のコールバックを継承させない。
        if rules.is_empty() {
            return Some(self.base.follow(page, url, Some("parse".to_string()), None));
        }
        for rule in rules {
            if !rule.link_extractor.matches(url) {
                continue;
            }
            let name = match &rule.callback {
                Some(name) => name.clone(),
                None => "parse".to_string(),
            };
            let mut request = self.base.follow(page, url, Some(name), rule.priority);
            if let Some(process) = &rule.process_request {
                request = process(request, page);
            }
            return Some(request);
        }
        None
    }

    fn sitemap_body(&self, body: &str) -> SitemapResult {
        let document = match roxmltree::Document::parse(body) {
            Ok(document) => document,
            Err(err) => {
                self.base
                    .warn(format!("Failed to parse sitemap XML: {err}"));
                return SitemapResult::default();
            }
        };
        let root = document.root_element();
        match root.tag_name().name() {
            "sitemapindex" => SitemapResult {
                urls: Vec::new(),
                sitemaps: index_locations(&root),
            },
            "urlset" => {
                let urls = urlset_locations(&root, self.sitemap_alternate_links);
                SitemapResult {
                    urls,
                    sitemaps: Vec::new(),
                }
            }
            other => {
                self.base
                    .warn(format!("Unknown sitemap root element: {other:?}"));
                SitemapResult::default()
            }
        }
    }
}

fn index_locations(root: &roxmltree::Node<'_, '_>) -> Vec<String> {
    let entries = root.children();
    let entries = entries.filter(|node| is_named(node, "sitemap"));
    let mut sitemaps = Vec::new();
    for entry in entries {
        let loc = entry.children().find(|child| is_named(child, "loc"));
        let loc = loc.and_then(|child| child.text());
        sitemaps.extend(loc.map(|text| text.trim().to_string()));
    }
    sitemaps
}

fn urlset_locations(root: &roxmltree::Node<'_, '_>, alternates: bool) -> Vec<String> {
    let mut urls = Vec::new();
    let entries = root.children().filter(|node| is_named(node, "url"));
    for entry in entries {
        for child in entry.children().filter(|node| node.is_element()) {
            let name = child.tag_name().name();
            if name == "loc" {
                urls.extend(child.text().map(|text| text.trim().to_string()));
            } else if name == "link" && alternates {
                urls.extend(child.attribute("href").map(|href| href.trim().to_string()));
            }
        }
    }
    urls
}

fn is_named(node: &roxmltree::Node<'_, '_>, name: &str) -> bool {
    node.is_element() && node.tag_name().name() == name
}

fn robots_sitemaps(body: &str) -> Vec<String> {
    let text = body.strip_prefix('\u{feff}').unwrap_or(body);
    let mut sitemaps = Vec::new();
    for line in text.lines() {
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        if !name.trim().eq_ignore_ascii_case("sitemap") {
            continue;
        }
        let value = value.trim();
        if !value.is_empty() {
            sitemaps.push(value.to_string());
        }
    }
    sitemaps
}

fn looks_like_sitemap(url: &str) -> bool {
    Url::parse(url).is_ok_and(|parsed| {
        let path = parsed.path();
        path.ends_with("/robots.txt") || path.ends_with(".xml") || path.ends_with(".xml.gz")
    })
}

impl SpiderParser for SitemapSpider {
    fn parse<'a>(&'a self, page: &'a CrawlItem) -> ParseFuture<'a> {
        Box::pin(async move {
            match page.callback.as_deref() {
                Some("parse_sitemap") => SitemapSpider::parse_sitemap(self, page),
                None if looks_like_sitemap(&page.url) => SitemapSpider::parse_sitemap(self, page),
                Some(name) => self.base.dispatch(name, page).await,
                None => self.base.dispatch("parse", page).await,
            }
        })
    }

    fn retry_blocked_request(&self, request: SpiderRequest, status: u16) -> SpiderRequest {
        self.base.retry_blocked_request(request, status)
    }

    fn live_stats(&self) -> Option<CrawlStats> {
        Some(self.base.live_stats())
    }

    fn spider_name(&self) -> &str {
        self.base.name()
    }

    fn configure_sessions(&self, manager: &mut SessionManager<SessionSpec>) -> Result<(), String> {
        self.base.session_declarations(manager)
    }

    fn request_session(&self, request: &SpiderRequest) -> Option<String> {
        self.base.request_session(request)
    }

    fn on_error<'a>(&'a self, page: &'a CrawlItem) -> ParseFuture<'a> {
        self.base.on_error(page)
    }

    fn on_scraped_item(&self, item: Value) -> Option<Value> {
        self.base.on_scraped_item(item)
    }
}

fn fill_template(template: &str, pairs: &[(&str, &str)]) -> String {
    let mut filled = template.to_string();
    for (key, value) in pairs {
        filled = filled.replace(&format!("{{{key}}}"), value);
    }
    filled
}

fn normalize_site(source: &str) -> Result<String, String> {
    let with_scheme = if source.contains("://") {
        source.to_string()
    } else {
        format!("https://{source}")
    };
    let invalid = format!("invalid Shopify target website {source}");
    let url = Url::parse(&with_scheme).map_err(|err| format!("{invalid}: {err}"))?;
    let Some(host) = url.host_str() else {
        return Err(invalid);
    };
    Ok(match url.port() {
        Some(port) => format!("{host}:{port}"),
        None => host.to_string(),
    })
}

fn parse_json_page(page: &CrawlItem) -> Result<Value, String> {
    let body = page.body.as_deref().unwrap_or_default();
    let failed = |err| format!("invalid Shopify JSON from {}: {err}", page.url);
    serde_json::from_str(body).map_err(failed)
}

fn html_title(html: &str) -> String {
    let Ok(dom) = parse_html(html, &Html5Options::default()) else {
        return String::new();
    };
    for node in dom.descendants_or_self(dom.root) {
        if dom.node(node).tag == "title" {
            return dom.text_content(node).trim().to_string();
        }
    }
    String::new()
}

/// 本家`w3lib.html.remove_tags`相当。タグを外してテキストだけ残す。
fn remove_tags(html: &str) -> String {
    if html.is_empty() {
        return String::new();
    }
    match parse_html(html, &Html5Options::default()) {
        Ok(dom) => dom.text_content(dom.root),
        Err(_) => html.to_string(),
    }
}

/// 本家Pythonの`str.title`。単語の開始文字だけを大文字にする。
fn python_title(value: &str) -> String {
    let mut title = String::with_capacity(value.len());
    let mut previous_is_alphabetic = false;
    for character in value.chars() {
        if previous_is_alphabetic {
            title.extend(character.to_lowercase());
        } else {
            title.extend(character.to_uppercase());
        }
        previous_is_alphabetic = character.is_alphabetic();
    }
    title
}

/// 本家`ShopifySpider`。ストアのJSON APIをたどり、variant単位の項目を作る。
pub struct ShopifySpider {
    base: TemplateBase,
    target_website: String,
    collections_url: String,
    products_url: String,
    product_url: String,
    collected_ids: Arc<Mutex<HashSet<i64>>>,
}

impl ShopifySpider {
    pub fn new(name: impl Into<String>, spec: CrawlSpec) -> Result<Self, String> {
        let base = TemplateBase::new(name, spec)?;
        let starts = base.start_urls();
        let domains = base.allowed_domains();
        let source = starts.first().or_else(|| domains.first()).cloned();
        let source = match source {
            Some(source) => source,
            None => {
                let message = format!(
                    "{} must set `target_website`, `start_urls`, or `allowed_domains`",
                    base.name()
                );
                return Err(message);
            }
        };
        Ok(Self {
            target_website: normalize_site(&source)?,
            base,
            collections_url: COLLECTIONS_URL.to_string(),
            products_url: PRODUCTS_URL.to_string(),
            product_url: PRODUCT_URL.to_string(),
            collected_ids: Arc::new(Mutex::new(HashSet::new())),
        })
    }

    pub fn with_target_website(mut self, website: &str) -> Result<Self, String> {
        self.target_website = normalize_site(website)?;
        Ok(self)
    }

    pub fn target_website(&self) -> &str {
        &self.target_website
    }

    pub fn collected_ids(&self) -> usize {
        lock(&self.collected_ids).len()
    }

    /// 本家`ShopifySpider.start_requests`。1ページ目のcollections.jsonだけを種にする。
    pub fn start_requests(&self) -> Result<Vec<SpiderRequest>, String> {
        Ok(vec![self.collections_request(1)])
    }

    /// 本家`ShopifySpider.parse`。コレクション一覧から商品一覧と次ページを出す。
    pub fn parse(&self, page: &CrawlItem) -> Result<Vec<SpiderOutput>, String> {
        let value = parse_json_page(page)?;
        let collections = value.get("collections").and_then(Value::as_array);
        let collections = match collections {
            Some(collections) => collections,
            None => {
                let message = format!(
                    "Shopify collections response is missing a collections array: {}",
                    page.url
                );
                return Err(message);
            }
        };
        let mut outputs = Vec::new();
        if collections.is_empty() {
            return Ok(outputs);
        }
        for collection in collections {
            let handle = collection.get("handle").and_then(Value::as_str);
            let handle = handle.unwrap_or_default();
            let count = collection.get("products_count").and_then(Value::as_u64);
            let count = count.unwrap_or(0);
            if count > 0 && !handle.is_empty() {
                outputs.push(SpiderOutput::Request(self.products_request(handle, 1)));
            }
        }
        let current = page.meta.get("page").and_then(Value::as_u64).unwrap_or(1);
        outputs.push(SpiderOutput::Request(self.collections_request(current + 1)));
        Ok(outputs)
    }

    /// 本家`ShopifySpider.parse_collection`。variantを項目化し、次ページを続ける。
    pub fn parse_collection(&self, page: &CrawlItem) -> Result<Vec<SpiderOutput>, String> {
        let handle = page.meta.get("handle").and_then(Value::as_str);
        let handle = match handle {
            Some(handle) => handle.to_string(),
            None => {
                let message = format!(
                    "Shopify collection request is missing its handle: {}",
                    page.url
                );
                return Err(message);
            }
        };
        let current = page.meta.get("page").and_then(Value::as_u64).unwrap_or(1);
        let value = parse_json_page(page)?;
        let products = value.get("products").and_then(Value::as_array);
        let products = match products {
            Some(products) => products,
            None => {
                let message = format!(
                    "Shopify products response is missing a products array: {}",
                    page.url
                );
                return Err(message);
            }
        };
        let mut outputs = Vec::new();
        for product in products {
            for item in self.process_product(product, &handle) {
                outputs.push(SpiderOutput::Item(item));
            }
        }
        if products.is_empty() {
            self.base
                .warn(format!("Extracted all products from collection {handle}"));
            return Ok(outputs);
        }
        outputs.push(SpiderOutput::Request(
            self.products_request(&handle, current + 1),
        ));
        Ok(outputs)
    }

    /// 本家`ShopifySpider._process_product`。同じvariant IDは一度だけ出す。
    pub fn process_product(&self, product: &Value, collection_handle: &str) -> Vec<Value> {
        let mut items = Vec::new();
        let variants = product.get("variants").and_then(Value::as_array);
        let Some(variants) = variants else {
            return items;
        };
        let title = product
            .get("title")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let vendor = product
            .get("vendor")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let product_handle = product
            .get("handle")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let body_html = product
            .get("body_html")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let image_url = product
            .get("images")
            .and_then(Value::as_array)
            .and_then(|images| images.first())
            .and_then(|image| image.get("src"))
            .and_then(Value::as_str)
            .unwrap_or_default();
        let category = python_title(&collection_handle.replace('-', " "));
        let url = fill_template(
            &self.product_url,
            &[
                ("website", self.target_website.as_str()),
                ("handle", collection_handle),
                ("product_handle", product_handle),
            ],
        );
        let description = remove_tags(body_html);
        for variant in variants {
            let identifier = variant.get("id").and_then(Value::as_i64);
            let Some(identifier) = identifier else {
                continue;
            };
            if !lock(&self.collected_ids).insert(identifier) {
                continue;
            }
            let variant_title = variant
                .get("title")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let name = if variant_title == "Default Title" {
                title.to_string()
            } else {
                format!("{title} - {variant_title}")
            };
            let available = variant.get("available").and_then(Value::as_bool);
            let available = available.unwrap_or(false);
            let compare_at = variant.get("compare_at_price").and_then(Value::as_str);
            let compare_at = compare_at.unwrap_or_default();
            let discounted = compare_at.parse::<f64>().is_ok_and(|price| price != 0.0);
            let old_price = if discounted {
                compare_at.to_string()
            } else {
                String::new()
            };
            let sku = variant
                .get("sku")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let barcode = variant
                .get("barcode")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let price = variant
                .get("price")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let stock = if available {
                Value::Null
            } else {
                Value::from(0)
            };
            items.push(serde_json::json!({
                "name": name,
                "price": price,
                "category": category,
                "brand": vendor,
                "identifier": identifier,
                "sku": sku,
                "stock": stock,
                "image_url": image_url,
                "url": url,
                "description": description,
                "old_price": old_price,
                "barcode": barcode,
            }));
        }
        items
    }

    fn collections_url_for(&self, page: u64) -> String {
        let number = page.to_string();
        let website = self.target_website.as_str();
        let pairs = [("website", website), ("page", number.as_str())];
        fill_template(&self.collections_url, &pairs)
    }

    fn collections_request(&self, page: u64) -> SpiderRequest {
        let request = SpiderRequest::new(self.collections_url_for(page));
        request.callback("parse").meta("page", Value::from(page))
    }

    fn products_request(&self, handle: &str, page: u64) -> SpiderRequest {
        let number = page.to_string();
        let website = self.target_website.as_str();
        let pairs = [
            ("website", website),
            ("handle", handle),
            ("page", number.as_str()),
        ];
        let url = fill_template(&self.products_url, &pairs);
        let request = SpiderRequest::new(url).callback("parse_collection");
        request
            .meta("handle", Value::from(handle))
            .meta("page", Value::from(page))
    }
}

impl SpiderParser for ShopifySpider {
    fn parse<'a>(&'a self, page: &'a CrawlItem) -> ParseFuture<'a> {
        Box::pin(async move {
            match page.callback.as_deref() {
                Some("parse_collection") => ShopifySpider::parse_collection(self, page),
                None | Some("parse") => ShopifySpider::parse(self, page),
                Some(name) => self.base.dispatch(name, page).await,
            }
        })
    }

    fn retry_blocked_request(&self, request: SpiderRequest, status: u16) -> SpiderRequest {
        self.base.retry_blocked_request(request, status)
    }

    fn live_stats(&self) -> Option<CrawlStats> {
        Some(self.base.live_stats())
    }

    fn spider_name(&self) -> &str {
        self.base.name()
    }

    fn configure_sessions(&self, manager: &mut SessionManager<SessionSpec>) -> Result<(), String> {
        self.base.session_declarations(manager)
    }

    fn request_session(&self, request: &SpiderRequest) -> Option<String> {
        self.base.request_session(request)
    }

    fn on_error<'a>(&'a self, page: &'a CrawlItem) -> ParseFuture<'a> {
        self.base.on_error(page)
    }

    fn on_scraped_item(&self, item: Value) -> Option<Value> {
        self.base.on_scraped_item(item)
    }
}

/// 本家`ContentSpider`が使う`Response.markdown`の差し込み口。
pub trait MarkdownConverter: Send + Sync {
    fn convert(
        &self,
        html: &str,
        css_selector: Option<&str>,
        main_content_only: bool,
    ) -> Result<String, String>;
}

/// 本家`Response.markdown`そのものを使う既定の変換器。
///
/// `rustscrapling-extract`の`response_markdown`は本家
/// `scrapling/engines/toolbelt/custom.py`の`Response.markdown`の移植で、
/// `rustscrapling-fetch`の`Response::markdown`も同じ関数を呼ぶ。したがって
/// 本文抽出とMarkdown変換は本家と同じ経路になる。
#[derive(Clone, Copy, Debug, Default)]
pub struct UpstreamMarkdownConverter;

impl MarkdownConverter for UpstreamMarkdownConverter {
    fn convert(
        &self,
        html: &str,
        css_selector: Option<&str>,
        main_content_only: bool,
    ) -> Result<String, String> {
        let trimmed = html.trim();
        // 本家`Selector`は空本文でも要素を返すので、空文字は空文書として扱う。
        let source = if trimmed.is_empty() {
            "<html><body></body></html>"
        } else {
            trimmed
        };
        let dom = rustscrapling_dom::libxml_backend::parse_html(
            source,
            &rustscrapling_dom::libxml_backend::CompatOptions::default(),
        )?;
        let root = dom
            .document_element()
            .ok_or_else(|| "HTML document has no root element".to_string())?;
        rustscrapling_extract::compat::response_markdown(
            &dom,
            root,
            css_selector,
            main_content_only,
        )
    }
}

/// 本家`ContentSpider`。各ページをMarkdown項目にし、規則でリンクを追う。
pub struct ContentSpider {
    base: TemplateBase,
    rules: Vec<CrawlRule>,
    converter: Arc<dyn MarkdownConverter>,
    css_selector: Option<String>,
    main_content_only: bool,
    output_dir: Option<PathBuf>,
    max_pages: usize,
    page_count: Arc<AtomicUsize>,
    used_names: Arc<Mutex<HashSet<String>>>,
}

impl ContentSpider {
    pub fn new(
        name: impl Into<String>,
        spec: CrawlSpec,
        converter: Arc<dyn MarkdownConverter>,
    ) -> Result<Self, String> {
        let base = TemplateBase::new(name, spec)?;
        if base.allowed_domains().is_empty() {
            let message = format!(
                "{} must set `allowed_domains` to bound the crawl to the target website(s)",
                base.name()
            );
            return Err(message);
        }
        let rules = vec![CrawlRule::new(TemplateLinkExtractor::new())];
        Ok(Self {
            base,
            rules,
            converter,
            css_selector: None,
            main_content_only: true,
            output_dir: None,
            max_pages: 0,
            page_count: Arc::new(AtomicUsize::new(0)),
            used_names: Arc::new(Mutex::new(HashSet::new())),
        })
    }

    /// 本家`Response.markdown`をそのまま使う`ContentSpider`。
    pub fn with_upstream_markdown(
        name: impl Into<String>,
        spec: CrawlSpec,
    ) -> Result<Self, String> {
        Self::new(name, spec, Arc::new(UpstreamMarkdownConverter))
    }

    pub fn with_css_selector(mut self, selector: impl Into<String>) -> Self {
        self.css_selector = Some(selector.into());
        self
    }

    pub fn with_main_content_only(mut self, enabled: bool) -> Self {
        self.main_content_only = enabled;
        self
    }

    pub fn with_output_dir(mut self, directory: impl Into<PathBuf>) -> Self {
        self.output_dir = Some(directory.into());
        self
    }

    pub fn with_max_pages(mut self, max_pages: usize) -> Self {
        self.max_pages = max_pages;
        self
    }

    pub fn with_rules(mut self, rules: Vec<CrawlRule>) -> Self {
        self.rules = rules;
        self
    }

    /// 本家`Spider.start_requests`の継承。`start_urls`を順に返す。
    pub fn start_requests(&self) -> Result<Vec<SpiderRequest>, String> {
        self.base.start_requests()
    }

    /// 本家`ContentSpider.rules`。既定は全ページリンクを追う。
    pub fn rules(&self) -> Vec<CrawlRule> {
        self.rules.clone()
    }

    pub fn set_rules(&mut self, rules: Vec<CrawlRule>) {
        self.rules = rules;
    }

    pub fn converted_pages(&self) -> usize {
        self.page_count.load(Ordering::SeqCst)
    }

    /// 本家`ContentSpider.parse`。Markdown項目を出し、上限までリンクを追う。
    pub fn parse(&self, page: &CrawlItem) -> Result<Vec<SpiderOutput>, String> {
        if self.max_pages > 0 && self.page_count.load(Ordering::SeqCst) >= self.max_pages {
            return Ok(Vec::new());
        }
        let converted = self.page_count.fetch_add(1, Ordering::SeqCst) + 1;
        let body = page.body.as_deref().unwrap_or_default();
        let title = html_title(body);
        let selector = self.css_selector.as_deref();
        let markdown = self
            .converter
            .convert(body, selector, self.main_content_only)?;
        let item = serde_json::json!({
            "url": page.url.clone(),
            "title": title,
            "markdown": markdown,
        });
        let mut outputs = vec![SpiderOutput::Item(item)];
        if self.max_pages == 0 || converted < self.max_pages {
            outputs.extend(follow_rules(&self.base, &self.rules, page));
        }
        Ok(outputs)
    }

    /// 本家`ContentSpider.on_scraped_item`のファイル出力部分。
    pub fn write_item(&self, item: &Value) -> Result<(), String> {
        let Some(output_dir) = self.output_dir.clone() else {
            return Ok(());
        };
        let url = item.get("url").and_then(Value::as_str);
        let url = match url {
            Some(url) => url,
            None => return Err("markdown item is missing its url".to_string()),
        };
        let markdown = item
            .get("markdown")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let name = self.file_name_for(url);
        let path = output_dir.join(format!("{name}.md"));
        let parent = output_dir.display();
        std::fs::create_dir_all(&output_dir).map_err(|err| format!("creating {parent}: {err}"))?;
        let written = path.display();
        std::fs::write(&path, markdown).map_err(|err| format!("writing {written}: {err}"))
    }

    /// 本家`ContentSpider._filename_for`。衝突時はURLのハッシュを足す。
    pub fn file_name_for(&self, url: &str) -> String {
        let parsed = Url::parse(url);
        let (host, path) = match parsed {
            Ok(parsed) => {
                let host = parsed.host_str().unwrap_or_default().to_string();
                (host, parsed.path().to_string())
            }
            Err(_) => (String::new(), String::new()),
        };
        let combined = format!("{host}{path}");
        let mut slug = String::new();
        let mut previous_dash = false;
        for character in combined.trim_matches('/').chars() {
            if character.is_ascii_alphanumeric() || matches!(character, '.' | '_' | '-') {
                slug.push(character);
                previous_dash = false;
            } else if !previous_dash {
                slug.push('-');
                previous_dash = true;
            }
        }
        let mut name: String = slug
            .trim_matches('-')
            .chars()
            .take(MAX_FILENAME_CHARS)
            .collect();
        if name.is_empty() {
            name = "index".to_string();
        }
        let mut used = lock(&self.used_names);
        if used.contains(&name) {
            let digest = blake3::hash(url.as_bytes()).to_hex().to_string();
            let suffix = &digest[..8];
            name = format!("{name}-{suffix}");
        }
        used.insert(name.clone());
        name
    }
}

impl SpiderParser for ContentSpider {
    fn parse<'a>(&'a self, page: &'a CrawlItem) -> ParseFuture<'a> {
        Box::pin(async move {
            match page.callback.as_deref() {
                None | Some("parse") => ContentSpider::parse(self, page),
                Some(name) => self.base.dispatch(name, page).await,
            }
        })
    }

    fn retry_blocked_request(&self, request: SpiderRequest, status: u16) -> SpiderRequest {
        self.base.retry_blocked_request(request, status)
    }

    fn live_stats(&self) -> Option<CrawlStats> {
        Some(self.base.live_stats())
    }

    fn spider_name(&self) -> &str {
        self.base.name()
    }

    fn configure_sessions(&self, manager: &mut SessionManager<SessionSpec>) -> Result<(), String> {
        self.base.session_declarations(manager)
    }

    fn request_session(&self, request: &SpiderRequest) -> Option<String> {
        self.base.request_session(request)
    }

    fn on_error<'a>(&'a self, page: &'a CrawlItem) -> ParseFuture<'a> {
        self.base.on_error(page)
    }

    fn on_scraped_item(&self, item: Value) -> Option<Value> {
        if let Err(err) = self.write_item(&item) {
            self.base.warn(err);
            return None;
        }
        self.base.on_scraped_item(item)
    }
}

/// 本家の別名。
pub type SiteToMarkdownSpider = ContentSpider;

macro_rules! template_inherited_api {
    ($template:ty) => {
        impl $template {
            pub fn base(&self) -> &TemplateBase {
                &self.base
            }

            pub fn base_mut(&mut self) -> &mut TemplateBase {
                &mut self.base
            }

            pub fn name(&self) -> &str {
                self.base.name()
            }

            pub fn with_user_callbacks(mut self, callbacks: Arc<dyn TemplateCallbacks>) -> Self {
                self.base = self.base.with_callbacks(callbacks);
                self
            }

            pub fn configure_sessions(&self) -> Result<(), String> {
                self.base.configure_sessions()
            }

            pub fn sessions(&self) -> Vec<String> {
                self.base.sessions()
            }

            pub fn on_start(&mut self, resuming: bool) {
                self.base.on_start(resuming);
            }

            pub fn on_close(&mut self) {
                self.base.on_close();
            }

            pub fn is_blocked(&self, status: u16) -> bool {
                self.base.is_blocked(status)
            }

            pub fn retry_blocked_request(
                &self,
                request: SpiderRequest,
                status: u16,
            ) -> SpiderRequest {
                self.base.retry_blocked_request(request, status)
            }

            #[allow(clippy::needless_lifetimes)]
            pub fn on_error<'a>(&'a self, page: &'a CrawlItem) -> ParseFuture<'a> {
                self.base.on_error(page)
            }

            pub fn stats(&self) -> Result<TemplateStats, String> {
                self.base.stats()
            }

            pub fn stats_handle(&self) -> StatsHandle {
                self.base.stats_handle()
            }

            pub fn pause(&self) -> Result<(), String> {
                self.base.pause()
            }

            pub fn pause_handle(&self) -> PauseHandle {
                self.base.pause_handle()
            }

            pub fn warnings(&self) -> Vec<String> {
                self.base.warnings()
            }

            pub fn lifecycle(&self) -> Vec<String> {
                self.base.lifecycle()
            }

            pub async fn start(
                &mut self,
                fetcher: Arc<dyn Fetcher>,
            ) -> Result<TemplateRun, String> {
                let mut items = Vec::new();
                let run = self
                    .stream(fetcher, |item| items.push(item.clone()))
                    .await?;
                Ok(TemplateRun { items, ..run })
            }

            pub async fn stream<F>(
                &mut self,
                fetcher: Arc<dyn Fetcher>,
                emit: F,
            ) -> Result<TemplateRun, String>
            where
                F: FnMut(&Value),
            {
                let resuming = self.base.resuming();
                self.base.on_start(resuming);
                let requests = match self.start_requests() {
                    Ok(requests) => requests,
                    Err(err) => {
                        self.base.on_close();
                        return Err(err);
                    }
                };
                let seeds = requests.into_iter().map(|request| request.url).collect();
                let parser: &dyn SpiderParser = &*self;
                let run = self.base.run(parser, seeds, fetcher, emit);
                let result = run.await;
                self.base.on_close();
                result
            }
        }
    };
}

template_inherited_api!(CrawlSpider);
template_inherited_api!(XmlFeedSpider);
template_inherited_api!(CsvFeedSpider);
template_inherited_api!(SitemapSpider);
template_inherited_api!(ShopifySpider);
template_inherited_api!(ContentSpider);

#[cfg(test)]
mod tests {
    use super::super::{FetchFuture, FetchPage};
    use super::*;

    struct Fixture;
    impl Fetcher for Fixture {
        fn fetch<'a>(&'a self, url: &'a str) -> FetchFuture<'a> {
            Box::pin(async move {
                let body = if url.ends_with("/sitemap.xml") {
                    "<sitemapindex><sitemap><loc>/child.xml</loc></sitemap></sitemapindex>"
                } else if url.ends_with("/child.xml") {
                    "<urlset xmlns='http://www.sitemaps.org/schemas/sitemap/0.9'><url><loc>/a</loc></url><url><loc>/b</loc></url></urlset>"
                } else if url.ends_with("/rss") {
                    "<rss><channel><item><link>https://example.org/a</link></item></channel></rss>"
                } else if url.ends_with("/atom") {
                    "<feed xmlns='http://www.w3.org/2005/Atom'><entry><link href='/a'/></entry></feed>"
                } else if url.ends_with("/csv") {
                    "name,url\none,/a\ntwo,/b"
                } else if url.contains("products.json") {
                    r#"{"products":[{"handle":"widget"},{"handle":"sale-2026"}]}"#
                } else {
                    "<html>page</html>"
                };
                Ok(FetchPage {
                    headers: Default::default(),
                    status: 200,
                    url: url.into(),
                    content_type: "text/plain".into(),
                    body: body.into(),
                })
            })
        }
    }

    #[tokio::test]
    async fn all_feed_templates_seed_bounded_pages() {
        let fetcher: Arc<dyn Fetcher> = Arc::new(Fixture);
        let samples = [
            (CrawlTemplate::Sitemap, "/sitemap.xml", vec!["/a", "/b"]),
            (CrawlTemplate::XmlFeed, "/rss", vec!["/a"]),
            (CrawlTemplate::XmlFeed, "/atom", vec!["/a"]),
            (CrawlTemplate::CsvFeed, "/csv", vec!["/a", "/b"]),
            (
                CrawlTemplate::Shopify,
                "/",
                vec!["/products/widget", "/products/sale-2026"],
            ),
        ];
        for (template, path, expected) in samples {
            let spec = CrawlSpec {
                start_urls: vec![format!("https://example.org{path}")],
                template,
                max_pages: 3,
                ..CrawlSpec::default()
            };
            let seeds = resolve_seeds(&spec, &fetcher).await.unwrap();
            assert_eq!(
                seeds,
                expected
                    .into_iter()
                    .map(|p| format!("https://example.org{p}"))
                    .collect::<Vec<_>>()
            );
        }
    }

    #[test]
    fn templates_default_to_crawl_and_ignore_foreign_domains() {
        let spec =
            CrawlSpec::from_toml("start_urls=['https://example.org']\ntemplate='content'").unwrap();
        assert_eq!(spec.template, CrawlTemplate::Content);
        assert!(spec.template.follows_links());
        assert!(!CrawlTemplate::Sitemap.follows_links());
        let base = Url::parse("https://example.org/sitemap.xml").unwrap();
        assert!(checked_link(&base, "https://other.example/p", &spec).is_none());
    }
}
