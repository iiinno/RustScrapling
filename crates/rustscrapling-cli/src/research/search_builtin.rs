//! Search provider abstractions, provider JSON parsing, redirect unwrapping,
//! built-in keyless HTML search engine parsing, and block detection.

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::process::Command as StdCommand;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use rustscrapling_dom::html5_backend::{parse_html as parse_html5, Html5Options};
use rustscrapling_dom::{Dom, NodeId, NodeKind};
use rustscrapling_fetch::ContentInput;
use rustscrapling_http::HttpClient;
use rustscrapling_http::HttpRequest;
use serde_json::json;
use tokio::task::JoinSet;
use url::Url;

use super::url_select::canonicalize_url;
use super::{BuiltinSearchEngine, SearchEngineChoice};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchHit {
    pub url: String,
    pub title: String,
    pub snippet: String,
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum SearchAttemptOutcome {
    Ok,
    Blocked,
    HttpStatus,
    NetworkError,
    DecodeError,
    ParseError,
    EmptyResults,
    Timeout,
    CancelledQuorum,
}

impl SearchAttemptOutcome {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::Blocked => "blocked",
            Self::HttpStatus => "http_status",
            Self::NetworkError => "network_error",
            Self::DecodeError => "decode_error",
            Self::ParseError => "parse_error",
            Self::EmptyResults => "empty_results",
            Self::Timeout => "timeout",
            Self::CancelledQuorum => "cancelled_quorum",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchAttempt {
    pub engine: String,
    pub outcome: SearchAttemptOutcome,
    pub status: Option<u16>,
    pub hits: usize,
    pub reason: Option<String>,
    pub elapsed_ms: u64,
}

impl SearchAttempt {
    pub fn to_json(&self) -> serde_json::Value {
        json!({
            "engine": self.engine,
            "outcome": self.outcome.as_str(),
            "status": self.status,
            "hits": self.hits,
            "reason": self.reason,
            "elapsed_ms": self.elapsed_ms,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchMetadata {
    pub engine: Option<String>,
    pub attempts: Vec<SearchAttempt>,
}

impl SearchMetadata {
    pub fn quorum_early_exit(&self) -> bool {
        self.attempts
            .iter()
            .any(|a| a.outcome == SearchAttemptOutcome::CancelledQuorum)
    }

    pub fn to_json(&self) -> serde_json::Value {
        let mut obj = json!({
            "engine": self.engine,
            "attempts": self.attempts.iter().map(SearchAttempt::to_json).collect::<Vec<_>>(),
        });
        if self.quorum_early_exit() {
            obj["quorum_early_exit"] = json!(true);
        }
        obj
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuiltinEngineSpec {
    pub engine: BuiltinSearchEngine,
    pub endpoint: String,
}

impl BuiltinEngineSpec {
    pub fn default_for(choice: SearchEngineChoice) -> Vec<Self> {
        choice
            .engines()
            .into_iter()
            .map(|engine| {
                let endpoint = std::env::var(engine.override_env_var())
                    .ok()
                    .filter(|v| !v.trim().is_empty())
                    .unwrap_or_else(|| engine.default_endpoint().to_string());
                Self { engine, endpoint }
            })
            .collect()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuiltinSearchResult {
    pub engine: BuiltinSearchEngine,
    pub hits: Vec<SearchHit>,
    pub attempts: Vec<SearchAttempt>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuiltinSearchError {
    pub attempts: Vec<SearchAttempt>,
}

impl fmt::Display for BuiltinSearchError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "all built-in search engines failed: ")?;
        for (i, attempt) in self.attempts.iter().enumerate() {
            if i > 0 {
                write!(f, "; ")?;
            }
            let detail = attempt.reason.as_deref().unwrap_or("unknown failure");
            write!(
                f,
                "{} ({}: {})",
                attempt.engine,
                attempt.outcome.as_str(),
                detail
            )?;
        }
        Ok(())
    }
}

impl std::error::Error for BuiltinSearchError {}

pub trait SearchProvider {
    fn search(&self, query: &str, limit: usize) -> Result<Vec<SearchHit>, String>;
}

pub struct CommandSearchProvider {
    pub cmd_template: String,
}

impl CommandSearchProvider {
    /// The provider's argv. The query is always one argument of its own (or
    /// part of one), never shell text: a query such as `$(rm -rf ~)` reaches
    /// the provider verbatim instead of being executed.
    pub fn argv(&self, query: &str) -> Result<Vec<String>, String> {
        let mut argv: Vec<String> = self
            .cmd_template
            .split_whitespace()
            .map(|part| part.replace("{query}", query))
            .collect();
        if argv.is_empty() {
            return Err("search provider command is empty".into());
        }
        if !self.cmd_template.contains("{query}") {
            argv.push(query.to_string());
        }
        Ok(argv)
    }
}

impl SearchProvider for CommandSearchProvider {
    fn search(&self, query: &str, limit: usize) -> Result<Vec<SearchHit>, String> {
        let argv = self.argv(query)?;
        let output = StdCommand::new(&argv[0])
            .args(&argv[1..])
            .output()
            .map_err(|e| format!("running search provider command {:?}: {e}", argv[0]))?;
        if !output.status.success() {
            let err = String::from_utf8_lossy(&output.stderr);
            return Err(format!(
                "search provider exited with {}: {err}",
                output.status
            ));
        }
        let raw = String::from_utf8_lossy(&output.stdout);
        parse_provider_json(&raw, limit)
    }
}

/// Zero-DOM streaming JSON cursor for `parse_provider_json`.
/// Extracts only `url`, `title`, `snippet`/`content` up to `limit` and skips all other
/// fields without allocating `serde_json::Value` trees. Any syntax error falls back to
/// `serde_json::from_str::<serde_json::Value>` so error reporting stays identical.
struct JsonCursor<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> JsonCursor<'a> {
    #[inline]
    fn new(raw: &'a str) -> Self {
        Self {
            bytes: raw.as_bytes(),
            pos: 0,
        }
    }

    #[inline]
    fn skip_ws(&mut self) {
        while self.pos < self.bytes.len() {
            match self.bytes[self.pos] {
                b' ' | b'\t' | b'\n' | b'\r' => self.pos += 1,
                _ => break,
            }
        }
    }

    #[inline]
    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    #[inline]
    fn read_str_borrowed_or_owned(&mut self) -> Result<std::borrow::Cow<'a, str>, ()> {
        if self.peek() != Some(b'"') {
            return Err(());
        }
        self.pos += 1;
        let start = self.pos;
        while self.pos < self.bytes.len() {
            let b = self.bytes[self.pos];
            if b == b'"' {
                let slice = std::str::from_utf8(&self.bytes[start..self.pos]).map_err(|_| ())?;
                self.pos += 1;
                return Ok(std::borrow::Cow::Borrowed(slice));
            }
            if b == b'\\' {
                return self.read_str_escaped(start);
            }
            if b < 0x20 {
                return Err(());
            }
            self.pos += 1;
        }
        Err(())
    }

    fn read_str_escaped(&mut self, start: usize) -> Result<std::borrow::Cow<'a, str>, ()> {
        let prefix = std::str::from_utf8(&self.bytes[start..self.pos]).map_err(|_| ())?;
        let mut out = String::with_capacity(prefix.len() + 32);
        out.push_str(prefix);
        while self.pos < self.bytes.len() {
            let b = self.bytes[self.pos];
            if b == b'"' {
                self.pos += 1;
                return Ok(std::borrow::Cow::Owned(out));
            }
            if b == b'\\' {
                self.pos += 1;
                if self.pos >= self.bytes.len() {
                    return Err(());
                }
                let esc = self.bytes[self.pos];
                self.pos += 1;
                match esc {
                    b'"' => out.push('"'),
                    b'\\' => out.push('\\'),
                    b'/' => out.push('/'),
                    b'b' => out.push('\u{0008}'),
                    b'f' => out.push('\u{000C}'),
                    b'n' => out.push('\n'),
                    b'r' => out.push('\r'),
                    b't' => out.push('\t'),
                    b'u' => {
                        let code = self.read_hex4()?;
                        if (0xD800..=0xDBFF).contains(&code) {
                            if self.pos + 2 > self.bytes.len()
                                || self.bytes[self.pos] != b'\\'
                                || self.bytes[self.pos + 1] != b'u'
                            {
                                return Err(());
                            }
                            self.pos += 2;
                            let low = self.read_hex4()?;
                            if !(0xDC00..=0xDFFF).contains(&low) {
                                return Err(());
                            }
                            let cp = 0x10000
                                + (((u32::from(code) - 0xD800) << 10) | (u32::from(low) - 0xDC00));
                            out.push(char::from_u32(cp).ok_or(())?);
                        } else {
                            out.push(char::from_u32(u32::from(code)).ok_or(())?);
                        }
                    }
                    _ => return Err(()),
                }
            } else if b < 0x20 {
                return Err(());
            } else {
                let seg_start = self.pos;
                while self.pos < self.bytes.len() {
                    let c = self.bytes[self.pos];
                    if c == b'"' || c == b'\\' || c < 0x20 {
                        break;
                    }
                    self.pos += 1;
                }
                let seg = std::str::from_utf8(&self.bytes[seg_start..self.pos]).map_err(|_| ())?;
                out.push_str(seg);
            }
        }
        Err(())
    }

    fn read_hex4(&mut self) -> Result<u16, ()> {
        if self.pos + 4 > self.bytes.len() {
            return Err(());
        }
        let mut val = 0u16;
        for _ in 0..4 {
            let n = hex_nibble(self.bytes[self.pos]).ok_or(())?;
            val = (val << 4) | u16::from(n);
            self.pos += 1;
        }
        Ok(val)
    }

    fn skip_string(&mut self) -> Result<(), ()> {
        if self.peek() != Some(b'"') {
            return Err(());
        }
        self.pos += 1;
        while self.pos < self.bytes.len() {
            let b = self.bytes[self.pos];
            if b == b'"' {
                self.pos += 1;
                return Ok(());
            }
            if b == b'\\' {
                self.pos += 1;
                if self.pos >= self.bytes.len() {
                    return Err(());
                }
                if self.bytes[self.pos] == b'u' {
                    self.pos += 1;
                    let _ = self.read_hex4()?;
                } else {
                    self.pos += 1;
                }
            } else if b < 0x20 {
                return Err(());
            } else {
                self.pos += 1;
            }
        }
        Err(())
    }

    fn skip_value(&mut self) -> Result<(), ()> {
        self.skip_ws();
        match self.peek().ok_or(())? {
            b'"' => self.skip_string(),
            b'{' => {
                self.pos += 1;
                self.skip_ws();
                if self.peek() == Some(b'}') {
                    self.pos += 1;
                    return Ok(());
                }
                loop {
                    self.skip_ws();
                    self.skip_string()?;
                    self.skip_ws();
                    if self.peek() != Some(b':') {
                        return Err(());
                    }
                    self.pos += 1;
                    self.skip_value()?;
                    self.skip_ws();
                    match self.peek() {
                        Some(b',') => self.pos += 1,
                        Some(b'}') => {
                            self.pos += 1;
                            return Ok(());
                        }
                        _ => return Err(()),
                    }
                }
            }
            b'[' => {
                self.pos += 1;
                self.skip_ws();
                if self.peek() == Some(b']') {
                    self.pos += 1;
                    return Ok(());
                }
                loop {
                    self.skip_value()?;
                    self.skip_ws();
                    match self.peek() {
                        Some(b',') => self.pos += 1,
                        Some(b']') => {
                            self.pos += 1;
                            return Ok(());
                        }
                        _ => return Err(()),
                    }
                }
            }
            b't' => {
                if self.bytes[self.pos..].starts_with(b"true") {
                    self.pos += 4;
                    Ok(())
                } else {
                    Err(())
                }
            }
            b'f' => {
                if self.bytes[self.pos..].starts_with(b"false") {
                    self.pos += 5;
                    Ok(())
                } else {
                    Err(())
                }
            }
            b'n' => {
                if self.bytes[self.pos..].starts_with(b"null") {
                    self.pos += 4;
                    Ok(())
                } else {
                    Err(())
                }
            }
            b'-' | b'0'..=b'9' => {
                if self.bytes[self.pos] == b'-' {
                    self.pos += 1;
                }
                if self.pos >= self.bytes.len() || !self.bytes[self.pos].is_ascii_digit() {
                    return Err(());
                }
                while self.pos < self.bytes.len() && self.bytes[self.pos].is_ascii_digit() {
                    self.pos += 1;
                }
                if self.peek() == Some(b'.') {
                    self.pos += 1;
                    if self.pos >= self.bytes.len() || !self.bytes[self.pos].is_ascii_digit() {
                        return Err(());
                    }
                    while self.pos < self.bytes.len() && self.bytes[self.pos].is_ascii_digit() {
                        self.pos += 1;
                    }
                }
                if matches!(self.peek(), Some(b'e' | b'E')) {
                    self.pos += 1;
                    if matches!(self.peek(), Some(b'+' | b'-')) {
                        self.pos += 1;
                    }
                    if self.pos >= self.bytes.len() || !self.bytes[self.pos].is_ascii_digit() {
                        return Err(());
                    }
                    while self.pos < self.bytes.len() && self.bytes[self.pos].is_ascii_digit() {
                        self.pos += 1;
                    }
                }
                Ok(())
            }
            _ => Err(()),
        }
    }

    fn parse_opt_string(&mut self) -> Result<Option<String>, ()> {
        self.skip_ws();
        if self.peek() == Some(b'"') {
            Ok(Some(self.read_str_borrowed_or_owned()?.into_owned()))
        } else {
            self.skip_value()?;
            Ok(None)
        }
    }

    fn parse_hit_array(&mut self, limit: usize) -> Result<Option<Vec<SearchHit>>, ()> {
        self.skip_ws();
        if self.peek() != Some(b'[') {
            self.skip_value()?;
            return Ok(None);
        }
        self.pos += 1;
        self.skip_ws();
        let mut hits = Vec::with_capacity(limit.min(64));
        if self.peek() == Some(b']') {
            self.pos += 1;
            return Ok(Some(hits));
        }
        loop {
            self.skip_ws();
            if hits.len() >= limit {
                self.skip_value()?;
            } else {
                match self.peek().ok_or(())? {
                    b'"' => {
                        let url = self.read_str_borrowed_or_owned()?.into_owned();
                        hits.push(SearchHit {
                            url,
                            title: String::new(),
                            snippet: String::new(),
                        });
                    }
                    b'{' => {
                        self.pos += 1;
                        self.skip_ws();
                        let mut url: Option<String> = None;
                        let mut title: Option<String> = None;
                        let mut snippet: Option<String> = None;
                        let mut content: Option<String> = None;
                        if self.peek() == Some(b'}') {
                            self.pos += 1;
                        } else {
                            loop {
                                self.skip_ws();
                                let key = self.read_str_borrowed_or_owned()?;
                                self.skip_ws();
                                if self.peek() != Some(b':') {
                                    return Err(());
                                }
                                self.pos += 1;
                                match key.as_ref() {
                                    "url" => url = self.parse_opt_string()?,
                                    "title" => title = self.parse_opt_string()?,
                                    "snippet" => snippet = self.parse_opt_string()?,
                                    "content" => content = self.parse_opt_string()?,
                                    _ => self.skip_value()?,
                                }
                                self.skip_ws();
                                match self.peek() {
                                    Some(b',') => self.pos += 1,
                                    Some(b'}') => {
                                        self.pos += 1;
                                        break;
                                    }
                                    _ => return Err(()),
                                }
                            }
                        }
                        if let Some(u) = url {
                            hits.push(SearchHit {
                                url: u,
                                title: title.unwrap_or_default(),
                                snippet: snippet.or(content).unwrap_or_default(),
                            });
                        }
                    }
                    _ => self.skip_value()?,
                }
            }
            self.skip_ws();
            match self.peek() {
                Some(b',') => self.pos += 1,
                Some(b']') => {
                    self.pos += 1;
                    return Ok(Some(hits));
                }
                _ => return Err(()),
            }
        }
    }

    fn parse_root(&mut self, limit: usize) -> Result<Option<Vec<SearchHit>>, ()> {
        self.skip_ws();
        let res = match self.peek().ok_or(())? {
            b'[' => self.parse_hit_array(limit)?,
            b'{' => {
                self.pos += 1;
                self.skip_ws();
                let mut results: Option<Vec<SearchHit>> = None;
                let mut urls: Option<Vec<SearchHit>> = None;
                if self.peek() == Some(b'}') {
                    self.pos += 1;
                } else {
                    loop {
                        self.skip_ws();
                        let key = self.read_str_borrowed_or_owned()?;
                        self.skip_ws();
                        if self.peek() != Some(b':') {
                            return Err(());
                        }
                        self.pos += 1;
                        match key.as_ref() {
                            "results" => results = self.parse_hit_array(limit)?,
                            "urls" if results.is_none() => urls = self.parse_hit_array(limit)?,
                            _ => self.skip_value()?,
                        }
                        self.skip_ws();
                        match self.peek() {
                            Some(b',') => self.pos += 1,
                            Some(b'}') => {
                                self.pos += 1;
                                break;
                            }
                            _ => return Err(()),
                        }
                    }
                }
                results.or(urls)
            }
            _ => {
                self.skip_value()?;
                None
            }
        };
        self.skip_ws();
        if self.pos != self.bytes.len() {
            return Err(());
        }
        Ok(res)
    }
}

pub fn parse_provider_json(raw: &str, limit: usize) -> Result<Vec<SearchHit>, String> {
    let mut cursor = JsonCursor::new(raw);
    match cursor.parse_root(limit) {
        Ok(Some(hits)) => Ok(hits),
        Ok(None) => {
            Err("search provider JSON must be an array or object with `results`/`urls`".into())
        }
        Err(()) => {
            // Fall back to serde_json for exact syntax error reporting.
            let val: serde_json::Value = serde_json::from_str(raw)
                .map_err(|e| format!("invalid search provider JSON: {e}"))?;
            let arr_opt = val
                .as_array()
                .or_else(|| val.get("results").and_then(|v| v.as_array()))
                .or_else(|| val.get("urls").and_then(|v| v.as_array()));
            let Some(arr) = arr_opt else {
                return Err(
                    "search provider JSON must be an array or object with `results`/`urls`".into(),
                );
            };
            let mut hits = Vec::with_capacity(limit.min(arr.len()));
            for item in arr {
                if hits.len() >= limit {
                    break;
                }
                if let Some(u) = item.as_str() {
                    hits.push(SearchHit {
                        url: u.to_string(),
                        title: String::new(),
                        snippet: String::new(),
                    });
                } else if let Some(u) = item.get("url").and_then(|v| v.as_str()) {
                    let title = item
                        .get("title")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string();
                    let snippet = item
                        .get("snippet")
                        .or_else(|| item.get("content"))
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string();
                    hits.push(SearchHit {
                        url: u.to_string(),
                        title,
                        snippet,
                    });
                }
            }
            Ok(hits)
        }
    }
}

#[cfg(test)]
pub(super) fn normalize_ws(s: &str) -> String {
    if s.is_ascii() {
        let bytes = s.as_bytes();
        let mut out = String::with_capacity(bytes.len());
        let mut i = 0usize;
        while i < bytes.len() {
            while i < bytes.len() && bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            let start = i;
            while i < bytes.len() && !bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            if start < i {
                if !out.is_empty() {
                    out.push(' ');
                }
                out.push_str(&s[start..i]);
            }
        }
        return out;
    }
    let mut out = String::with_capacity(s.len());
    let mut in_ws = true;
    for ch in s.chars() {
        if ch.is_whitespace() {
            in_ws = true;
        } else {
            if in_ws && !out.is_empty() {
                out.push(' ');
            }
            in_ws = false;
            out.push(ch);
        }
    }
    out
}

fn push_normalized_dom_text(dom: &Dom, id: NodeId, out: &mut String, in_ws: &mut bool) {
    for &child in dom.children(id) {
        let node = dom.node(child);
        match node.kind {
            NodeKind::Text => {
                for ch in node.data.chars() {
                    if ch.is_whitespace() {
                        *in_ws = true;
                    } else {
                        if *in_ws && !out.is_empty() {
                            out.push(' ');
                        }
                        *in_ws = false;
                        out.push(ch);
                    }
                }
            }
            NodeKind::Element => push_normalized_dom_text(dom, child, out, in_ws),
            _ => {}
        }
    }
}

fn normalize_dom_text(dom: &Dom, id: NodeId) -> String {
    let mut out = String::with_capacity(64);
    let mut in_ws = true;
    push_normalized_dom_text(dom, id, &mut out, &mut in_ws);
    out
}

pub(super) fn decode_base64url(input: &str) -> Option<String> {
    let mut bytes = Vec::with_capacity(input.len() * 3 / 4);
    let mut buf: u32 = 0;
    let mut bits: u8 = 0;
    for b in input.bytes() {
        if b == b'=' {
            break;
        }
        let val = match b {
            b'A'..=b'Z' => b - b'A',
            b'a'..=b'z' => b - b'a' + 26,
            b'0'..=b'9' => b - b'0' + 52,
            b'-' | b'+' => 62,
            b'_' | b'/' => 63,
            _ => return None,
        };
        buf = (buf << 6) | u32::from(val);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            bytes.push(((buf >> bits) & 0xff) as u8);
        }
    }
    String::from_utf8(bytes).ok()
}

#[inline]
fn cached_engine_base_url(engine: BuiltinSearchEngine) -> &'static Url {
    static DDG_BASE: OnceLock<Url> = OnceLock::new();
    static MOJEEK_BASE: OnceLock<Url> = OnceLock::new();
    static BING_BASE: OnceLock<Url> = OnceLock::new();
    static ARXIV_BASE: OnceLock<Url> = OnceLock::new();
    static OPENALEX_BASE: OnceLock<Url> = OnceLock::new();
    static CROSSREF_BASE: OnceLock<Url> = OnceLock::new();
    static WIKI_BASE: OnceLock<Url> = OnceLock::new();
    static HN_BASE: OnceLock<Url> = OnceLock::new();
    match engine {
        BuiltinSearchEngine::Ddg => DDG_BASE
            .get_or_init(|| Url::parse(BuiltinSearchEngine::Ddg.default_endpoint()).unwrap()),
        BuiltinSearchEngine::Mojeek => MOJEEK_BASE
            .get_or_init(|| Url::parse(BuiltinSearchEngine::Mojeek.default_endpoint()).unwrap()),
        BuiltinSearchEngine::Bing => BING_BASE
            .get_or_init(|| Url::parse(BuiltinSearchEngine::Bing.default_endpoint()).unwrap()),
        BuiltinSearchEngine::Arxiv => ARXIV_BASE
            .get_or_init(|| Url::parse(BuiltinSearchEngine::Arxiv.default_endpoint()).unwrap()),
        BuiltinSearchEngine::OpenAlex => OPENALEX_BASE
            .get_or_init(|| Url::parse(BuiltinSearchEngine::OpenAlex.default_endpoint()).unwrap()),
        BuiltinSearchEngine::CrossRef => CROSSREF_BASE
            .get_or_init(|| Url::parse(BuiltinSearchEngine::CrossRef.default_endpoint()).unwrap()),
        BuiltinSearchEngine::Wikipedia => WIKI_BASE
            .get_or_init(|| Url::parse(BuiltinSearchEngine::Wikipedia.default_endpoint()).unwrap()),
        BuiltinSearchEngine::HackerNews => HN_BASE.get_or_init(|| {
            Url::parse(BuiltinSearchEngine::HackerNews.default_endpoint()).unwrap()
        }),
    }
}

#[inline]
fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Percent-decode a form-urlencoded query value (`+` -> space, `%XX` -> byte).
fn form_percent_decode(raw: &str) -> Option<String> {
    let b = raw.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b'%' if i + 2 < b.len() => {
                if let (Some(hi), Some(lo)) = (hex_nibble(b[i + 1]), hex_nibble(b[i + 2])) {
                    out.push((hi << 4) | lo);
                    i += 3;
                } else {
                    out.push(b'%');
                    i += 1;
                }
            }
            c => {
                out.push(c);
                i += 1;
            }
        }
    }
    String::from_utf8(out).ok()
}

#[inline]
fn find_query_param<'a>(query: &'a str, key: &str) -> Option<&'a str> {
    for pair in query.split('&') {
        if let Some((k, v)) = pair.split_once('=') {
            if k == key {
                return Some(v);
            }
        }
    }
    None
}

#[inline]
fn is_clean_absolute_http_url(s: &str) -> bool {
    let bytes = s.as_bytes();
    let rest = if bytes.starts_with(b"https://") {
        &s[8..]
    } else if bytes.starts_with(b"http://") {
        &s[7..]
    } else {
        return false;
    };
    let auth_end = rest
        .as_bytes()
        .iter()
        .position(|&b| matches!(b, b'/' | b'?' | b'#'))
        .unwrap_or(rest.len());
    let auth = &rest[..auth_end];
    if auth.is_empty()
        || !auth
            .bytes()
            .all(|b| matches!(b, b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.'))
    {
        return false;
    }
    let tail = &rest[auth_end..];
    // Reject empty path (Url::parse appends `/` to origin-only URLs), dot segments, or non-ASCII/special chars.
    if tail.is_empty() || !tail.starts_with('/') {
        return false;
    }
    for (i, &c) in tail.as_bytes().iter().enumerate() {
        if c <= 0x20
            || c >= 0x7f
            || matches!(c, b'\\' | b'"' | b'<' | b'>' | b'`' | b'{' | b'}' | b'^')
        {
            return false;
        }
        if c == b'.' && i > 0 && tail.as_bytes()[i - 1] == b'/' {
            let next = tail.as_bytes().get(i + 1).copied();
            if matches!(next, None | Some(b'/') | Some(b'?') | Some(b'#')) {
                return false;
            }
            if next == Some(b'.')
                && matches!(
                    tail.as_bytes().get(i + 2).copied(),
                    None | Some(b'/') | Some(b'?') | Some(b'#')
                )
            {
                return false;
            }
        }
    }
    true
}

#[inline]
fn host_is_or_sub(host: &str, domain: &str) -> bool {
    host.eq_ignore_ascii_case(domain)
        || (host.len() > domain.len()
            && host.as_bytes()[host.len() - domain.len() - 1] == b'.'
            && host[host.len() - domain.len()..].eq_ignore_ascii_case(domain))
}

/// Unwrap search engine redirect wrappers (such as DuckDuckGo `/l/?uddg=...`
/// and Bing `/ck/a?...&u=a1...`) to their clean HTTP(S) target URL.
pub fn unwrap_search_redirect_url(engine: BuiltinSearchEngine, raw_href: &str) -> Option<String> {
    let trimmed = raw_href.trim();
    if trimmed.is_empty() || trimmed.starts_with('#') || trimmed.starts_with("javascript:") {
        return None;
    }

    // Fast path for DDG `//duckduckgo.com/l/?uddg=...` and `https://duckduckgo.com/l/?uddg=...`
    if let Some(after_host) = trimmed
        .strip_prefix("//duckduckgo.com")
        .or_else(|| trimmed.strip_prefix("https://duckduckgo.com"))
        .or_else(|| trimmed.strip_prefix("https://html.duckduckgo.com"))
    {
        if let Some(q) = after_host
            .strip_prefix("/l/?")
            .or_else(|| after_host.strip_prefix("/l?"))
        {
            let q = q.split('#').next().unwrap_or(q);
            let raw_uddg = find_query_param(q, "uddg")?;
            let decoded = form_percent_decode(raw_uddg)?;
            if is_clean_absolute_http_url(&decoded) {
                return Some(decoded);
            }
            let target_url = Url::parse(&decoded).ok()?;
            return matches!(target_url.scheme(), "http" | "https").then(|| target_url.into());
        }
        if after_host.starts_with("/y.js") {
            return None;
        }
    }

    // Fast path for Bing `https://www.bing.com/ck/a?...&u=a1...`
    if let Some(after_host) = trimmed
        .strip_prefix("https://www.bing.com")
        .or_else(|| trimmed.strip_prefix("https://bing.com"))
    {
        if let Some(rest) = after_host.strip_prefix("/ck/a") {
            if let Some((_, q)) = rest.split_once('?') {
                let q = q.split('#').next().unwrap_or(q);
                let raw_u = find_query_param(q, "u")?;
                let decoded_param = if raw_u.as_bytes().iter().any(|&b| b == b'%' || b == b'+') {
                    form_percent_decode(raw_u)?
                } else {
                    raw_u.to_owned()
                };
                let decoded = if let Some(b64) = decoded_param.strip_prefix("a1") {
                    decode_base64url(b64)?
                } else {
                    decoded_param
                };
                if is_clean_absolute_http_url(&decoded) {
                    return Some(decoded);
                }
                let target_url = Url::parse(&decoded).ok()?;
                return matches!(target_url.scheme(), "http" | "https").then(|| target_url.into());
            }
        }
    }

    // Fast path for direct clean HTTP(S) URLs (no redirect wrapper).
    if is_clean_absolute_http_url(trimmed) {
        let rest = trimmed
            .strip_prefix("https://")
            .or_else(|| trimmed.strip_prefix("http://"))
            .unwrap();
        let slash = rest.find('/').unwrap_or(rest.len());
        let host = &rest[..slash];
        let path_part = rest[slash..].split(['?', '#']).next().unwrap_or("");
        let is_ddg_special = (engine == BuiltinSearchEngine::Ddg
            || host_is_or_sub(host, "duckduckgo.com"))
            && (path_part == "/l/" || path_part == "/l" || path_part == "/y.js");
        let is_bing_special = (engine == BuiltinSearchEngine::Bing
            || host_is_or_sub(host, "bing.com"))
            && path_part.starts_with("/ck/a");
        if !is_ddg_special && !is_bing_special {
            return Some(trimmed.to_owned());
        }
    }

    let base = cached_engine_base_url(engine);
    let parsed = if trimmed.starts_with("//") {
        let mut normalized = String::with_capacity(6 + trimmed.len());
        normalized.push_str("https:");
        normalized.push_str(trimmed);
        Url::parse(&normalized)
            .or_else(|_| base.join(&normalized))
            .ok()?
    } else {
        Url::parse(trimmed).or_else(|_| base.join(trimmed)).ok()?
    };

    let host = parsed.host_str().unwrap_or("");
    let path = parsed.path();

    // DuckDuckGo redirect wrapper: /l/?uddg=<percent-encoded-url>
    if (engine == BuiltinSearchEngine::Ddg || host_is_or_sub(host, "duckduckgo.com"))
        && (path == "/l/" || path == "/l")
    {
        let target = parsed
            .query_pairs()
            .find(|(k, _)| k == "uddg")
            .map(|(_, v)| v.into_owned())?;
        let target_url = Url::parse(&target).ok()?;
        return matches!(target_url.scheme(), "http" | "https").then(|| target_url.into());
    }

    // Skip DuckDuckGo ad redirects.
    if host_is_or_sub(host, "duckduckgo.com") && path == "/y.js" {
        return None;
    }

    // Bing click redirect wrapper: /ck/a?...&u=a1<base64url>
    if (engine == BuiltinSearchEngine::Bing || host_is_or_sub(host, "bing.com"))
        && path.starts_with("/ck/a")
    {
        let u_val = parsed
            .query_pairs()
            .find(|(k, _)| k == "u")
            .map(|(_, v)| v.into_owned())?;
        let decoded = if let Some(b64) = u_val.strip_prefix("a1") {
            decode_base64url(b64)?
        } else {
            u_val
        };
        let target_url = Url::parse(&decoded).ok()?;
        return matches!(target_url.scheme(), "http" | "https").then(|| target_url.into());
    }

    if !matches!(parsed.scheme(), "http" | "https") {
        return None;
    }

    Some(parsed.into())
}

#[inline]
fn has_class(dom: &Dom, id: NodeId, target: &str) -> bool {
    let Some(classes) = dom.attr(id, "class") else {
        return false;
    };
    classes.split_ascii_whitespace().any(|tok| tok == target)
}

fn collect_ddg_containers(dom: &Dom, root: NodeId, stack: &mut Vec<NodeId>) -> Vec<NodeId> {
    let mut containers = Vec::with_capacity(32);
    stack.clear();
    stack.push(root);
    while let Some(id) = stack.pop() {
        let node = dom.node(id);
        if node.is_element() {
            if let Some(classes) = dom.attr(id, "class") {
                let mut is_result = false;
                let mut is_ad_or_more = false;
                for tok in classes.split_ascii_whitespace() {
                    if tok == "result" {
                        is_result = true;
                    } else if tok == "result--ad" || tok == "result--more" {
                        is_ad_or_more = true;
                    }
                }
                if is_result && !is_ad_or_more {
                    containers.push(id);
                }
            }
            for &c in node.children.iter().rev() {
                if dom.node(c).is_element() {
                    stack.push(c);
                }
            }
        }
    }
    containers
}

fn collect_mojeek_containers(dom: &Dom, root: NodeId, stack: &mut Vec<NodeId>) -> Vec<NodeId> {
    // Priority 0: `ul.results-standard > li`
    // Priority 1: `.results-standard li`
    // Priority 2: `li.result`
    let mut p0 = Vec::new();
    let mut p1 = Vec::new();
    let mut p2 = Vec::new();
    stack.clear();
    stack.push(root);
    while let Some(id) = stack.pop() {
        let node = dom.node(id);
        if !node.is_element() {
            continue;
        }
        let tag: &str = &node.tag;
        if has_class(dom, id, "results-standard") {
            if tag == "ul" {
                for &c in &node.children {
                    let cn = dom.node(c);
                    if cn.is_element() && &*cn.tag == "li" {
                        p0.push(c);
                    }
                }
            }
            if p0.is_empty() {
                let mut sub_stack = Vec::with_capacity(32);
                for &c in node.children.iter().rev() {
                    if dom.node(c).is_element() {
                        sub_stack.push(c);
                    }
                }
                while let Some(sub) = sub_stack.pop() {
                    let sn = dom.node(sub);
                    if &*sn.tag == "li" {
                        p1.push(sub);
                    }
                    for &c in sn.children.iter().rev() {
                        if dom.node(c).is_element() {
                            sub_stack.push(c);
                        }
                    }
                }
            }
        } else if p0.is_empty() && p1.is_empty() && tag == "li" && has_class(dom, id, "result") {
            p2.push(id);
        }
        for &c in node.children.iter().rev() {
            if dom.node(c).is_element() {
                stack.push(c);
            }
        }
    }
    if !p0.is_empty() {
        p0
    } else if !p1.is_empty() {
        p1
    } else {
        p2
    }
}

fn collect_bing_containers(dom: &Dom, root: NodeId, stack: &mut Vec<NodeId>) -> Vec<NodeId> {
    let mut containers = Vec::with_capacity(32);
    stack.clear();
    stack.push(root);
    while let Some(id) = stack.pop() {
        let node = dom.node(id);
        if node.is_element() {
            if &*node.tag == "li" && has_class(dom, id, "b_algo") {
                containers.push(id);
            }
            for &c in node.children.iter().rev() {
                if dom.node(c).is_element() {
                    stack.push(c);
                }
            }
        }
    }
    containers
}

/// Single-pass descendant scan inside a result container that locates both the highest-priority
/// link element and highest-priority snippet element without parsing CSS selectors.
fn find_container_link_and_snippet(
    dom: &Dom,
    engine: BuiltinSearchEngine,
    container: NodeId,
    stack: &mut Vec<(NodeId, u8)>,
) -> (Option<NodeId>, Option<NodeId>) {
    // Bitflags carried down the DFS stack:
    const FLAG_IN_RESULT_TITLE: u8 = 1 << 0;
    const FLAG_IN_H2: u8 = 1 << 1;
    const FLAG_IN_B_TITLE: u8 = 1 << 2;
    const FLAG_IN_B_CAPTION: u8 = 1 << 3;

    let mut best_link: Option<(u8, NodeId)> = None;
    let mut best_snip: Option<(u8, NodeId)> = None;

    stack.clear();
    let root_node = dom.node(container);
    for &c in root_node.children.iter().rev() {
        if dom.node(c).is_element() {
            stack.push((c, 0));
        }
    }

    while let Some((id, flags)) = stack.pop() {
        let node = dom.node(id);
        let tag: &str = &node.tag;
        let classes = dom.attr(id, "class");

        let mut next_flags = flags;
        match engine {
            BuiltinSearchEngine::Ddg => {
                if let Some(cls) = classes {
                    for tok in cls.split_ascii_whitespace() {
                        match tok {
                            "result__a" if tag == "a" => {
                                if best_link.is_none_or(|(p, _)| 0 < p) {
                                    best_link = Some((0, id));
                                }
                            }
                            "result__title" => next_flags |= FLAG_IN_RESULT_TITLE,
                            "result__snippet" => {
                                if best_snip.is_none_or(|(p, _)| 0 < p) {
                                    best_snip = Some((0, id));
                                }
                            }
                            "result__body" if best_snip.is_none_or(|(p, _)| 1 < p) => {
                                best_snip = Some((1, id));
                            }
                            _ => {}
                        }
                    }
                }
                if tag == "a"
                    && (flags & FLAG_IN_RESULT_TITLE) != 0
                    && best_link.is_none_or(|(p, _)| 1 < p)
                {
                    best_link = Some((1, id));
                }
            }
            BuiltinSearchEngine::Mojeek => {
                if tag == "h2" {
                    next_flags |= FLAG_IN_H2;
                }
                if let Some(cls) = classes {
                    for tok in cls.split_ascii_whitespace() {
                        match tok {
                            "title" if tag == "a" => {
                                if best_link.is_none_or(|(p, _)| 0 < p) {
                                    best_link = Some((0, id));
                                }
                            }
                            "ob" if tag == "a" => {
                                if best_link.is_none_or(|(p, _)| 2 < p) {
                                    best_link = Some((2, id));
                                }
                            }
                            "s" => {
                                let prio = if tag == "p" { 0 } else { 1 };
                                if best_snip.is_none_or(|(p, _)| prio < p) {
                                    best_snip = Some((prio, id));
                                }
                            }
                            _ => {}
                        }
                    }
                }
                if tag == "a" && (flags & FLAG_IN_H2) != 0 && best_link.is_none_or(|(p, _)| 1 < p) {
                    best_link = Some((1, id));
                }
                if tag == "p" && best_snip.is_none_or(|(p, _)| 2 < p) {
                    best_snip = Some((2, id));
                }
            }
            BuiltinSearchEngine::Bing => {
                if tag == "h2" {
                    next_flags |= FLAG_IN_H2;
                }
                if let Some(cls) = classes {
                    for tok in cls.split_ascii_whitespace() {
                        match tok {
                            "b_title" => next_flags |= FLAG_IN_B_TITLE,
                            "b_caption" => next_flags |= FLAG_IN_B_CAPTION,
                            "b_lineclamp2" if tag == "p" => {
                                if best_snip.is_none_or(|(p, _)| 1 < p) {
                                    best_snip = Some((1, id));
                                }
                            }
                            "b_lineclamp3" if tag == "p" => {
                                if best_snip.is_none_or(|(p, _)| 2 < p) {
                                    best_snip = Some((2, id));
                                }
                            }
                            "b_lineclamp4" if tag == "p" => {
                                if best_snip.is_none_or(|(p, _)| 3 < p) {
                                    best_snip = Some((3, id));
                                }
                            }
                            "b_snippet" if best_snip.is_none_or(|(p, _)| 4 < p) => {
                                best_snip = Some((4, id));
                            }
                            _ => {}
                        }
                    }
                }
                if tag == "a" {
                    let prio = if (flags & FLAG_IN_H2) != 0 {
                        0
                    } else if (flags & FLAG_IN_B_TITLE) != 0 {
                        1
                    } else {
                        2
                    };
                    if best_link.is_none_or(|(p, _)| prio < p) {
                        best_link = Some((prio, id));
                    }
                } else if tag == "p" {
                    let prio = if (flags & FLAG_IN_B_CAPTION) != 0 {
                        0
                    } else {
                        5
                    };
                    if best_snip.is_none_or(|(p, _)| prio < p) {
                        best_snip = Some((prio, id));
                    }
                }
            }
            BuiltinSearchEngine::Arxiv
            | BuiltinSearchEngine::OpenAlex
            | BuiltinSearchEngine::CrossRef
            | BuiltinSearchEngine::Wikipedia
            | BuiltinSearchEngine::HackerNews => {}
        }

        // Stop early when both highest-priority targets are already found.
        if matches!(best_link, Some((0, _))) && matches!(best_snip, Some((0, _))) {
            break;
        }

        for &c in node.children.iter().rev() {
            if dom.node(c).is_element() {
                stack.push((c, next_flags));
            }
        }
    }

    (best_link.map(|(_, id)| id), best_snip.map(|(_, id)| id))
}

/// Extract `(url, title, snippet)` search hits from a built-in engine's HTML
/// response using direct DOM traversal.
pub fn parse_builtin_search_html(
    engine: BuiltinSearchEngine,
    html: &str,
    limit: usize,
) -> Result<Vec<SearchHit>, String> {
    if limit == 0 {
        return Ok(Vec::new());
    }
    let dom = parse_html5(html, &Html5Options::default())?;
    let Some(root) = dom.document_element() else {
        return Ok(Vec::new());
    };

    let mut walk_stack: Vec<NodeId> = Vec::with_capacity(64);
    let containers = match engine {
        BuiltinSearchEngine::Ddg => collect_ddg_containers(&dom, root, &mut walk_stack),
        BuiltinSearchEngine::Mojeek => collect_mojeek_containers(&dom, root, &mut walk_stack),
        BuiltinSearchEngine::Bing => collect_bing_containers(&dom, root, &mut walk_stack),
        BuiltinSearchEngine::Arxiv
        | BuiltinSearchEngine::OpenAlex
        | BuiltinSearchEngine::CrossRef
        | BuiltinSearchEngine::Wikipedia
        | BuiltinSearchEngine::HackerNews => Vec::new(),
    };

    let cap = limit.min(containers.len());
    let mut seen = HashSet::with_capacity(cap);
    let mut hits = Vec::with_capacity(cap);
    let mut sub_stack: Vec<(NodeId, u8)> = Vec::with_capacity(32);

    for container in containers {
        let (Some(link_id), snip_opt) =
            find_container_link_and_snippet(&dom, engine, container, &mut sub_stack)
        else {
            continue;
        };
        let Some(raw_href) = dom.attr(link_id, "href") else {
            continue;
        };
        let Some(url) = unwrap_search_redirect_url(engine, raw_href) else {
            continue;
        };
        let key = canonicalize_url(&url);
        if !seen.insert(key) {
            continue;
        }

        let title = normalize_dom_text(&dom, link_id);
        let snippet = match snip_opt {
            Some(snip_id) => normalize_dom_text(&dom, snip_id),
            None => String::new(),
        };

        hits.push(SearchHit {
            url,
            title,
            snippet,
        });
        if hits.len() >= limit {
            break;
        }
    }

    Ok(hits)
}

pub fn build_builtin_search_url(endpoint: &str, query: &str) -> Result<String, String> {
    let mut parsed = Url::parse(endpoint)
        .map_err(|e| format!("invalid built-in search endpoint '{endpoint}': {e}"))?;
    parsed.query_pairs_mut().append_pair("q", query);
    Ok(parsed.into())
}

pub(super) fn detect_block_reason(status: u16, html: &str) -> Option<String> {
    if status == 202 {
        return Some("HTTP 202 anti-bot challenge".to_string());
    }
    let bytes = html.as_bytes();
    const MARKERS: [(&[u8], &str); 11] = [
        (b"anomaly.js", "anti-bot anomaly challenge"),
        (b"bots use duckduckgo", "DuckDuckGo bot challenge"),
        (b"please complete the following challenge", "bot challenge"),
        (b"g-recaptcha", "reCAPTCHA challenge"),
        (b"h-captcha", "hCaptcha challenge"),
        (b"cf-chl-", "Cloudflare challenge"),
        (b"verify you are human", "human verification challenge"),
        (b"unusual traffic", "unusual traffic block"),
        (b"are you a robot", "robot verification challenge"),
        (b"captcha", "CAPTCHA challenge"),
        (b"access denied", "access denied"),
    ];
    // Single-pass 256-entry first-byte bitmask scan: preserves exact priority
    // order while reading the HTML buffer only once instead of 11 times.
    const FIRST_MASK: [u16; 256] = {
        let mut table = [0u16; 256];
        let mut idx = 0usize;
        while idx < MARKERS.len() {
            let b = MARKERS[idx].0[0];
            let bit = 1u16 << idx;
            table[b as usize] |= bit;
            if b >= b'a' && b <= b'z' {
                table[(b - 32) as usize] |= bit;
            }
            idx += 1;
        }
        table
    };
    let len = bytes.len();
    if len < 7 {
        return None;
    }
    let mut best_idx = MARKERS.len();
    let mut active_mask: u16 = (1u16 << MARKERS.len()) - 1;
    for (i, &b) in bytes.iter().enumerate() {
        let mut mask = FIRST_MASK[b as usize] & active_mask;
        if mask == 0 {
            continue;
        }
        while mask != 0 {
            let idx = mask.trailing_zeros() as usize;
            mask &= mask - 1;
            let needle = MARKERS[idx].0;
            let nlen = needle.len();
            if i + nlen <= len
                && bytes[i + 1].eq_ignore_ascii_case(&needle[1])
                && bytes[i + nlen - 1].eq_ignore_ascii_case(&needle[nlen - 1])
                && bytes[i..i + nlen].eq_ignore_ascii_case(needle)
            {
                best_idx = idx;
                if idx == 0 {
                    return Some(format!("{} detected", MARKERS[0].1));
                }
                active_mask = (1u16 << idx) - 1;
                break;
            }
        }
    }
    if best_idx < MARKERS.len() {
        Some(format!("{} detected", MARKERS[best_idx].1))
    } else {
        None
    }
}

/// Default hedge delay before speculatively launching backup built-in search
/// engines when the primary engine has not yet met candidate quorum (#386).
pub const DEFAULT_SEARCH_HEDGE_DELAY: Duration = Duration::from_millis(100);

/// Default grace window after candidate quorum is reached to let fast sibling
/// providers finish contributing diverse results before cancelling stragglers (#386).
pub const DEFAULT_SEARCH_QUORUM_GRACE: Duration = Duration::from_millis(80);

/// Default per-provider deadline budget for built-in search engines (#386).
pub const DEFAULT_SEARCH_PROVIDER_TIMEOUT: Duration = Duration::from_secs(5);

/// Speculative parallel search policy with quorum early-completion and
/// per-provider deadline budgets (#386).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SearchQuorumPolicy {
    /// Minimum number of unique canonical candidate URLs required before
    /// triggering early quorum completion. Clamped to `1..=limit`.
    pub min_unique_hits: usize,
    /// Grace window after quorum is reached to let other fast in-flight
    /// providers finish before cancelling slow/stalling stragglers.
    pub quorum_grace: Duration,
    /// Hard per-provider deadline budget. When quorum is unmet, slower healthy
    /// providers are still awaited up to this full budget so success rate never
    /// drops on empty/failing fast providers.
    pub provider_timeout: Duration,
    /// Delay before speculatively launching secondary providers if the primary
    /// has not yet completed with quorum. If the primary fails or returns fewer
    /// unique hits than `min_unique_hits`, secondary providers launch immediately.
    pub hedge_delay: Duration,
}

impl SearchQuorumPolicy {
    pub fn for_limit(limit: usize, overall_timeout: Duration) -> Self {
        let min_unique_hits = limit.clamp(1, 8);
        let provider_timeout = if overall_timeout.is_zero() {
            DEFAULT_SEARCH_PROVIDER_TIMEOUT
        } else {
            overall_timeout
                .min(DEFAULT_SEARCH_PROVIDER_TIMEOUT)
                .max(Duration::from_secs(1))
        };
        Self {
            min_unique_hits,
            quorum_grace: DEFAULT_SEARCH_QUORUM_GRACE,
            provider_timeout,
            hedge_delay: DEFAULT_SEARCH_HEDGE_DELAY,
        }
    }
}

struct SingleEngineOutcome {
    engine: BuiltinSearchEngine,
    hits: Vec<SearchHit>,
    attempt: SearchAttempt,
}

async fn query_single_builtin_engine(
    http: HttpClient,
    spec: BuiltinEngineSpec,
    query: String,
    accept_lang: String,
    limit: usize,
    provider_timeout: Duration,
) -> SingleEngineOutcome {
    let attempt_started = Instant::now();
    let engine_name = spec.engine.as_str().to_string();
    let search_url = match build_swarm_leg_url(
        spec.engine,
        &spec.endpoint,
        &query,
        Some(accept_lang.as_str()),
        limit.max(1),
    ) {
        Ok(u) => u,
        Err(e) => {
            return SingleEngineOutcome {
                engine: spec.engine,
                hits: Vec::new(),
                attempt: SearchAttempt {
                    engine: engine_name,
                    outcome: SearchAttemptOutcome::ParseError,
                    status: None,
                    hits: 0,
                    reason: Some(e),
                    elapsed_ms: attempt_started.elapsed().as_millis() as u64,
                },
            };
        }
    };

    let accept_header = match spec.engine {
        BuiltinSearchEngine::Arxiv => "application/atom+xml, application/xml;q=0.9, */*;q=0.8",
        BuiltinSearchEngine::OpenAlex
        | BuiltinSearchEngine::CrossRef
        | BuiltinSearchEngine::Wikipedia
        | BuiltinSearchEngine::HackerNews => "application/json, */*;q=0.8",
        BuiltinSearchEngine::Ddg | BuiltinSearchEngine::Mojeek | BuiltinSearchEngine::Bing => {
            "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8"
        }
    };

    let req = HttpRequest::get(search_url)
        .header("Accept", accept_header)
        .header("Accept-Language", &accept_lang);

    let resp = match tokio::time::timeout(provider_timeout, http.request(req)).await {
        Ok(Ok(r)) => r,
        Ok(Err(e)) => {
            return SingleEngineOutcome {
                engine: spec.engine,
                hits: Vec::new(),
                attempt: SearchAttempt {
                    engine: engine_name,
                    outcome: SearchAttemptOutcome::NetworkError,
                    status: None,
                    hits: 0,
                    reason: Some(e.to_string()),
                    elapsed_ms: attempt_started.elapsed().as_millis() as u64,
                },
            };
        }
        Err(_) => {
            return SingleEngineOutcome {
                engine: spec.engine,
                hits: Vec::new(),
                attempt: SearchAttempt {
                    engine: engine_name,
                    outcome: SearchAttemptOutcome::Timeout,
                    status: None,
                    hits: 0,
                    reason: Some(format!(
                        "provider timed out after {}ms",
                        provider_timeout.as_millis()
                    )),
                    elapsed_ms: attempt_started.elapsed().as_millis() as u64,
                },
            };
        }
    };

    if resp.status == 403 || resp.status == 429 {
        return SingleEngineOutcome {
            engine: spec.engine,
            hits: Vec::new(),
            attempt: SearchAttempt {
                engine: engine_name,
                outcome: SearchAttemptOutcome::Blocked,
                status: Some(resp.status),
                hits: 0,
                reason: Some(format!("HTTP {} (blocked or rate-limited)", resp.status)),
                elapsed_ms: attempt_started.elapsed().as_millis() as u64,
            },
        };
    }

    if !(200..300).contains(&resp.status) {
        return SingleEngineOutcome {
            engine: spec.engine,
            hits: Vec::new(),
            attempt: SearchAttempt {
                engine: engine_name,
                outcome: SearchAttemptOutcome::HttpStatus,
                status: Some(resp.status),
                hits: 0,
                reason: Some(format!("HTTP {}", resp.status)),
                elapsed_ms: attempt_started.elapsed().as_millis() as u64,
            },
        };
    }

    let html = match ContentInput::from(&resp).decode_source() {
        Ok(s) => s,
        Err(e) => {
            return SingleEngineOutcome {
                engine: spec.engine,
                hits: Vec::new(),
                attempt: SearchAttempt {
                    engine: engine_name,
                    outcome: SearchAttemptOutcome::DecodeError,
                    status: Some(resp.status),
                    hits: 0,
                    reason: Some(e.message),
                    elapsed_ms: attempt_started.elapsed().as_millis() as u64,
                },
            };
        }
    };

    let hits = match parse_builtin_search_response(spec.engine, &html, limit.max(1)) {
        Ok(h) => h,
        Err(e) => {
            return SingleEngineOutcome {
                engine: spec.engine,
                hits: Vec::new(),
                attempt: SearchAttempt {
                    engine: engine_name,
                    outcome: SearchAttemptOutcome::ParseError,
                    status: Some(resp.status),
                    hits: 0,
                    reason: Some(e),
                    elapsed_ms: attempt_started.elapsed().as_millis() as u64,
                },
            };
        }
    };

    if !hits.is_empty() {
        return SingleEngineOutcome {
            engine: spec.engine,
            attempt: SearchAttempt {
                engine: engine_name,
                outcome: SearchAttemptOutcome::Ok,
                status: Some(resp.status),
                hits: hits.len(),
                reason: None,
                elapsed_ms: attempt_started.elapsed().as_millis() as u64,
            },
            hits,
        };
    }

    let (outcome, reason) = if let Some(block_reason) = detect_block_reason(resp.status, &html) {
        (SearchAttemptOutcome::Blocked, block_reason)
    } else {
        (
            SearchAttemptOutcome::EmptyResults,
            "no search results extracted".to_string(),
        )
    };
    SingleEngineOutcome {
        engine: spec.engine,
        hits: Vec::new(),
        attempt: SearchAttempt {
            engine: engine_name,
            outcome,
            status: Some(resp.status),
            hits: 0,
            reason: Some(reason),
            elapsed_ms: attempt_started.elapsed().as_millis() as u64,
        },
    }
}

enum BuiltinQuorumEvent {
    Joined(Option<Result<(usize, SingleEngineOutcome), tokio::task::JoinError>>),
    HedgeTimerFired,
    QuorumGraceExpired,
}

/// Query built-in keyless HTML search engines using speculative hedged parallel
/// fanout with quorum early-completion and per-provider deadline budgets (#386).
///
/// - Launches the primary engine immediately and speculatively fans out
///   secondary engines after `policy.hedge_delay` (or immediately if the
///   primary fails or returns fewer unique hits than `policy.min_unique_hits`).
/// - Once at least `quorum_target` unique canonical URLs are collected, waits
///   up to `policy.quorum_grace` for fast sibling providers to contribute, then
///   cancels slow/stalled stragglers so a single hanging provider cannot block
///   the search stage.
/// - Never gives up early with empty or sub-quorum results: if fast providers
///   fail or return empty, slower healthy providers are awaited up to their
///   full `policy.provider_timeout`.
pub async fn search_builtin_engines_with_policy(
    http: &HttpClient,
    specs: &[BuiltinEngineSpec],
    query: &str,
    language: Option<&str>,
    limit: usize,
    policy: SearchQuorumPolicy,
) -> Result<BuiltinSearchResult, BuiltinSearchError> {
    if specs.is_empty() {
        return Err(BuiltinSearchError {
            attempts: Vec::new(),
        });
    }

    let effective_limit = limit.max(1);
    let quorum_target = policy.min_unique_hits.clamp(1, effective_limit);
    let accept_lang = language
        .filter(|s| !s.trim().is_empty())
        .unwrap_or("en-US,en;q=0.9")
        .to_string();

    let mut join_set: JoinSet<(usize, SingleEngineOutcome)> = JoinSet::new();
    let mut in_flight: HashMap<usize, (String, Instant)> = HashMap::with_capacity(specs.len());
    let mut completed: Vec<(usize, SingleEngineOutcome, Vec<String>)> =
        Vec::with_capacity(specs.len());
    let mut unique_urls: HashSet<String> = HashSet::with_capacity(effective_limit);

    let spawn_spec = |idx: usize,
                      join_set: &mut JoinSet<(usize, SingleEngineOutcome)>,
                      in_flight: &mut HashMap<usize, (String, Instant)>| {
        let spec = specs[idx].clone();
        let client = http.clone();
        let q = query.to_string();
        let lang = accept_lang.clone();
        let timeout = policy.provider_timeout;
        in_flight.insert(idx, (spec.engine.as_str().to_string(), Instant::now()));
        join_set.spawn(async move {
            (
                idx,
                query_single_builtin_engine(client, spec, q, lang, effective_limit, timeout).await,
            )
        });
    };

    // Launch primary engine immediately.
    spawn_spec(0, &mut join_set, &mut in_flight);
    let mut secondaries_spawned = specs.len() <= 1;
    if !secondaries_spawned && policy.hedge_delay.is_zero() {
        for idx in 1..specs.len() {
            spawn_spec(idx, &mut join_set, &mut in_flight);
        }
        secondaries_spawned = true;
    }

    let hedge_deadline =
        (!secondaries_spawned).then(|| tokio::time::Instant::now() + policy.hedge_delay);
    let mut quorum_deadline: Option<tokio::time::Instant> = None;

    while !join_set.is_empty() {
        let active_hedge = if secondaries_spawned {
            None
        } else {
            hedge_deadline
        };
        let event = match (quorum_deadline, active_hedge) {
            (Some(q_dl), _) => tokio::select! {
                joined = join_set.join_next() => BuiltinQuorumEvent::Joined(joined),
                _ = tokio::time::sleep_until(q_dl) => BuiltinQuorumEvent::QuorumGraceExpired,
            },
            (None, Some(h_dl)) => tokio::select! {
                joined = join_set.join_next() => BuiltinQuorumEvent::Joined(joined),
                _ = tokio::time::sleep_until(h_dl) => BuiltinQuorumEvent::HedgeTimerFired,
            },
            (None, None) => BuiltinQuorumEvent::Joined(join_set.join_next().await),
        };

        match event {
            BuiltinQuorumEvent::HedgeTimerFired => {
                if !secondaries_spawned {
                    for idx in 1..specs.len() {
                        spawn_spec(idx, &mut join_set, &mut in_flight);
                    }
                    secondaries_spawned = true;
                }
            }
            BuiltinQuorumEvent::QuorumGraceExpired => {
                join_set.abort_all();
                for (rem_idx, (engine_name, started)) in in_flight.drain() {
                    completed.push((
                        rem_idx,
                        SingleEngineOutcome {
                            engine: specs[rem_idx].engine,
                            hits: Vec::new(),
                            attempt: SearchAttempt {
                                engine: engine_name,
                                outcome: SearchAttemptOutcome::CancelledQuorum,
                                status: None,
                                hits: 0,
                                reason: Some(
                                    "cancelled after candidate quorum reached".to_string(),
                                ),
                                elapsed_ms: started.elapsed().as_millis() as u64,
                            },
                        },
                        Vec::new(),
                    ));
                }
                break;
            }
            BuiltinQuorumEvent::Joined(Some(Ok((idx, outcome)))) => {
                in_flight.remove(&idx);
                let mut canons = Vec::with_capacity(outcome.hits.len());
                for hit in &outcome.hits {
                    let c = canonicalize_url(&hit.url);
                    unique_urls.insert(c.clone());
                    canons.push(c);
                }
                completed.push((idx, outcome, canons));

                if unique_urls.len() >= quorum_target {
                    if join_set.is_empty() {
                        break;
                    }
                    if quorum_deadline.is_none() {
                        if policy.quorum_grace.is_zero() {
                            join_set.abort_all();
                            for (rem_idx, (engine_name, started)) in in_flight.drain() {
                                completed.push((
                                    rem_idx,
                                    SingleEngineOutcome {
                                        engine: specs[rem_idx].engine,
                                        hits: Vec::new(),
                                        attempt: SearchAttempt {
                                            engine: engine_name,
                                            outcome: SearchAttemptOutcome::CancelledQuorum,
                                            status: None,
                                            hits: 0,
                                            reason: Some(
                                                "cancelled after candidate quorum reached"
                                                    .to_string(),
                                            ),
                                            elapsed_ms: started.elapsed().as_millis() as u64,
                                        },
                                    },
                                    Vec::new(),
                                ));
                            }
                            break;
                        }
                        quorum_deadline = Some(tokio::time::Instant::now() + policy.quorum_grace);
                    }
                } else if !secondaries_spawned {
                    // Primary finished without reaching quorum: immediately launch
                    // backup engines without waiting for hedge_delay.
                    for next_idx in 1..specs.len() {
                        spawn_spec(next_idx, &mut join_set, &mut in_flight);
                    }
                    secondaries_spawned = true;
                }
            }
            BuiltinQuorumEvent::Joined(Some(Err(_))) => {}
            BuiltinQuorumEvent::Joined(None) => break,
        }
    }

    completed.sort_by_key(|(idx, _, _)| *idx);

    let mut attempts = Vec::with_capacity(completed.len());
    let mut winning_engine: Option<BuiltinSearchEngine> = None;
    let mut merged_hits: Vec<SearchHit> = Vec::with_capacity(effective_limit);
    let mut seen_merged: HashSet<String> = HashSet::with_capacity(effective_limit);

    for (_, outcome, canons) in completed {
        attempts.push(outcome.attempt);
        if !outcome.hits.is_empty() {
            if winning_engine.is_none() {
                winning_engine = Some(outcome.engine);
            }
            for (hit, canon) in outcome.hits.into_iter().zip(canons) {
                if merged_hits.len() >= effective_limit {
                    break;
                }
                if seen_merged.insert(canon) {
                    merged_hits.push(hit);
                }
            }
        }
    }

    if let Some(engine) = winning_engine {
        if !merged_hits.is_empty() {
            return Ok(BuiltinSearchResult {
                engine,
                hits: merged_hits,
                attempts,
            });
        }
    }

    Err(BuiltinSearchError { attempts })
}

/// Query built-in keyless HTML search engines with speculative hedged parallel
/// fanout and quorum early-completion, falling back on blocks, HTTP/network/parse
/// errors, timeouts, or empty results. Never returns empty results as success.
pub async fn search_builtin_engines(
    http: &HttpClient,
    specs: &[BuiltinEngineSpec],
    query: &str,
    language: Option<&str>,
    limit: usize,
) -> Result<BuiltinSearchResult, BuiltinSearchError> {
    let policy = SearchQuorumPolicy::for_limit(limit, DEFAULT_SEARCH_PROVIDER_TIMEOUT);
    search_builtin_engines_with_policy(http, specs, query, language, limit, policy).await
}

pub fn build_search_endpoint_url(
    endpoint: &str,
    query: &str,
    categories: Option<&str>,
    language: Option<&str>,
) -> Result<String, String> {
    let mut parsed =
        Url::parse(endpoint).map_err(|e| format!("invalid provider_url '{endpoint}': {e}"))?;
    {
        let mut pairs = parsed.query_pairs_mut();
        pairs.append_pair("q", query);
        if !endpoint.contains("format=") {
            pairs.append_pair("format", "json");
        }
        if let Some(cats) = categories {
            if !cats.is_empty() {
                pairs.append_pair("categories", cats);
            }
        }
        if let Some(lang) = language {
            if !lang.is_empty() {
                pairs.append_pair("language", lang);
            }
        }
    }
    Ok(parsed.into())
}

// ---------------------------------------------------------------------------
// Academic & Primary Knowledge Swarm Legs (pure HTTP, zero API keys)
// ---------------------------------------------------------------------------

/// Default strict per-leg timeout budget for Multi-Engine Swarm legs.
pub const DEFAULT_SWARM_LEG_TIMEOUT: Duration = Duration::from_millis(2500);

/// Tight grace window after Swarm quorum is reached before cancelling slow stragglers.
pub const DEFAULT_SWARM_QUORUM_GRACE: Duration = Duration::from_millis(80);

/// Build the request URL for any built-in Web or Knowledge Swarm leg.
pub fn build_swarm_leg_url(
    engine: BuiltinSearchEngine,
    endpoint: &str,
    query: &str,
    language: Option<&str>,
    limit: usize,
) -> Result<String, String> {
    let lim = limit.clamp(1, 25);
    match engine {
        BuiltinSearchEngine::Ddg | BuiltinSearchEngine::Mojeek | BuiltinSearchEngine::Bing => {
            build_builtin_search_url(endpoint, query)
        }
        BuiltinSearchEngine::Arxiv => {
            let mut parsed = Url::parse(endpoint)
                .map_err(|e| format!("invalid arXiv endpoint '{endpoint}': {e}"))?;
            parsed
                .query_pairs_mut()
                .append_pair("search_query", &format!("all:{query}"))
                .append_pair("start", "0")
                .append_pair("max_results", &lim.to_string())
                .append_pair("sortBy", "relevance");
            Ok(parsed.into())
        }
        BuiltinSearchEngine::OpenAlex => {
            let mut parsed = Url::parse(endpoint)
                .map_err(|e| format!("invalid OpenAlex endpoint '{endpoint}': {e}"))?;
            parsed
                .query_pairs_mut()
                .append_pair("search", query)
                .append_pair("per-page", &lim.to_string())
                .append_pair(
                    "select",
                    "id,doi,title,publication_year,primary_location,open_access,abstract_inverted_index",
                );
            Ok(parsed.into())
        }
        BuiltinSearchEngine::CrossRef => {
            let mut parsed = Url::parse(endpoint)
                .map_err(|e| format!("invalid CrossRef endpoint '{endpoint}': {e}"))?;
            parsed
                .query_pairs_mut()
                .append_pair("query", query)
                .append_pair("rows", &lim.to_string())
                .append_pair("select", "DOI,URL,title,abstract,container-title,published");
            Ok(parsed.into())
        }
        BuiltinSearchEngine::Wikipedia => {
            // Route default en.wikipedia.org endpoint to language-specific Wikipedia when requested.
            let effective_endpoint =
                if endpoint == BuiltinSearchEngine::Wikipedia.default_endpoint() {
                    if let Some(lang) = language.and_then(extract_wiki_lang_code) {
                        format!("https://{lang}.wikipedia.org/w/api.php")
                    } else {
                        endpoint.to_string()
                    }
                } else {
                    endpoint.to_string()
                };
            let mut parsed = Url::parse(&effective_endpoint)
                .map_err(|e| format!("invalid Wikipedia endpoint '{effective_endpoint}': {e}"))?;
            if parsed.path().contains("/rest.php/") {
                parsed
                    .query_pairs_mut()
                    .append_pair("q", query)
                    .append_pair("limit", &lim.to_string());
            } else {
                parsed
                    .query_pairs_mut()
                    .append_pair("action", "opensearch")
                    .append_pair("search", query)
                    .append_pair("limit", &lim.to_string())
                    .append_pair("namespace", "0")
                    .append_pair("format", "json");
            }
            Ok(parsed.into())
        }
        BuiltinSearchEngine::HackerNews => {
            let mut parsed = Url::parse(endpoint)
                .map_err(|e| format!("invalid HN Algolia endpoint '{endpoint}': {e}"))?;
            parsed
                .query_pairs_mut()
                .append_pair("query", query)
                .append_pair("tags", "story")
                .append_pair("hitsPerPage", &lim.to_string());
            Ok(parsed.into())
        }
    }
}

fn extract_wiki_lang_code(lang: &str) -> Option<&str> {
    let primary = lang
        .split([',', ';'])
        .next()?
        .trim()
        .split(['-', '_'])
        .next()?;
    if (2..=3).contains(&primary.len()) && primary.bytes().all(|b| b.is_ascii_alphabetic()) {
        Some(primary)
    } else {
        None
    }
}

/// Dispatch response parsing by engine type (HTML web engines vs Atom/JSON knowledge legs).
pub fn parse_builtin_search_response(
    engine: BuiltinSearchEngine,
    body: &str,
    limit: usize,
) -> Result<Vec<SearchHit>, String> {
    match engine {
        BuiltinSearchEngine::Ddg | BuiltinSearchEngine::Mojeek | BuiltinSearchEngine::Bing => {
            parse_builtin_search_html(engine, body, limit)
        }
        BuiltinSearchEngine::Arxiv => parse_arxiv_atom_xml(body, limit),
        BuiltinSearchEngine::OpenAlex => parse_openalex_works_json(body, limit),
        BuiltinSearchEngine::CrossRef => parse_crossref_works_json(body, limit),
        BuiltinSearchEngine::Wikipedia => parse_wikipedia_search_json(body, limit),
        BuiltinSearchEngine::HackerNews => parse_hn_algolia_json(body, limit),
    }
}

fn collapse_whitespace(s: &str) -> String {
    let mut out = String::with_capacity(s.len().min(256));
    let mut prev_ws = true;
    for ch in s.chars() {
        if ch.is_whitespace() {
            prev_ws = true;
        } else {
            if prev_ws && !out.is_empty() {
                out.push(' ');
            }
            prev_ws = false;
            out.push(ch);
        }
    }
    out
}

fn decode_xml_entities(input: &str) -> String {
    if !input.contains('&') {
        return input.to_owned();
    }
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        let after = &rest[amp + 1..];
        if let Some(semi) = after.find(';') {
            let entity = &after[..semi];
            match entity {
                "amp" => out.push('&'),
                "lt" => out.push('<'),
                "gt" => out.push('>'),
                "quot" => out.push('"'),
                "apos" => out.push('\''),
                _ if entity.starts_with("#x") || entity.starts_with("#X") => {
                    if let Ok(cp) = u32::from_str_radix(&entity[2..], 16) {
                        if let Some(ch) = char::from_u32(cp) {
                            out.push(ch);
                        }
                    }
                }
                _ if entity.starts_with('#') => {
                    if let Ok(cp) = entity[1..].parse::<u32>() {
                        if let Some(ch) = char::from_u32(cp) {
                            out.push(ch);
                        }
                    }
                }
                _ => {
                    out.push('&');
                    out.push_str(entity);
                    out.push(';');
                }
            }
            rest = &after[semi + 1..];
        } else {
            out.push_str(&rest[amp..]);
            break;
        }
    }
    out.push_str(rest);
    out
}

fn strip_simple_xml_tags(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut in_tag = false;
    for ch in input.chars() {
        match ch {
            '<' => in_tag = true,
            '>' => {
                in_tag = false;
                out.push(' ');
            }
            _ if !in_tag => out.push(ch),
            _ => {}
        }
    }
    collapse_whitespace(&decode_xml_entities(&out))
}

fn extract_xml_tag_value<'a>(chunk: &'a str, tag: &str) -> Option<&'a str> {
    let open_prefix = format!("<{tag}");
    let close_tag = format!("</{tag}>");
    let start = chunk.find(&open_prefix)?;
    let after_open = &chunk[start + open_prefix.len()..];
    // Ensure tag boundary (`>` or whitespace).
    let first = after_open.as_bytes().first().copied()?;
    if first != b'>' && !first.is_ascii_whitespace() {
        return None;
    }
    let gt = after_open.find('>')?;
    let body_start = start + open_prefix.len() + gt + 1;
    let end_rel = chunk[body_start..].find(&close_tag)?;
    Some(&chunk[body_start..body_start + end_rel])
}

fn truncate_snippet(s: &str, max_chars: usize) -> String {
    let mut out = String::with_capacity(s.len().min(max_chars * 2));
    for (i, ch) in s.chars().enumerate() {
        if i >= max_chars {
            out.push_str("...");
            break;
        }
        out.push(ch);
    }
    out
}

/// Parse arXiv Atom XML (`export.arxiv.org/api/query`) into [`SearchHit`]s.
pub fn parse_arxiv_atom_xml(xml: &str, limit: usize) -> Result<Vec<SearchHit>, String> {
    if limit == 0 {
        return Ok(Vec::new());
    }
    let mut hits = Vec::with_capacity(limit.min(25));
    let mut seen = HashSet::with_capacity(limit.min(25));
    let mut rest = xml;

    while let Some(entry_start) = rest.find("<entry") {
        let after_start = &rest[entry_start..];
        let Some(entry_end) = after_start.find("</entry>") else {
            break;
        };
        let entry = &after_start[..entry_end + "</entry>".len()];
        rest = &after_start[entry_end + "</entry>".len()..];

        let Some(raw_id) = extract_xml_tag_value(entry, "id") else {
            continue;
        };
        let mut url = decode_xml_entities(raw_id).trim().to_owned();
        if let Some(suffix) = url.strip_prefix("http://arxiv.org/") {
            url = format!("https://arxiv.org/{suffix}");
        }
        if !(url.starts_with("https://") || url.starts_with("http://")) {
            continue;
        }
        let canon = canonicalize_url(&url);
        if !seen.insert(canon) {
            continue;
        }

        let title = extract_xml_tag_value(entry, "title")
            .map(|t| collapse_whitespace(&decode_xml_entities(t)))
            .unwrap_or_default();
        let summary = extract_xml_tag_value(entry, "summary")
            .map(|s| truncate_snippet(&collapse_whitespace(&decode_xml_entities(s)), 280))
            .unwrap_or_default();

        hits.push(SearchHit {
            url,
            title,
            snippet: summary,
        });
        if hits.len() >= limit {
            break;
        }
    }
    Ok(hits)
}

/// Reconstruct a readable snippet from OpenAlex's `abstract_inverted_index`.
fn reconstruct_openalex_abstract(inv: &serde_json::Value, max_words: usize) -> String {
    let Some(map) = inv.as_object() else {
        return String::new();
    };
    let mut pairs: Vec<(usize, &str)> = Vec::new();
    for (word, positions) in map {
        if let Some(arr) = positions.as_array() {
            for pos in arr {
                if let Some(p) = pos.as_u64() {
                    let idx = p as usize;
                    if idx < max_words {
                        pairs.push((idx, word.as_str()));
                    }
                }
            }
        }
    }
    if pairs.is_empty() {
        return String::new();
    }
    pairs.sort_unstable_by_key(|(idx, _)| *idx);
    let mut out = String::with_capacity(256);
    for (_, word) in pairs {
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(word);
        if out.len() >= 280 {
            break;
        }
    }
    truncate_snippet(&out, 280)
}

/// Parse OpenAlex Works API JSON (`api.openalex.org/works`) into [`SearchHit`]s.
pub fn parse_openalex_works_json(raw: &str, limit: usize) -> Result<Vec<SearchHit>, String> {
    if limit == 0 {
        return Ok(Vec::new());
    }
    let val: serde_json::Value =
        serde_json::from_str(raw).map_err(|e| format!("invalid OpenAlex JSON: {e}"))?;
    let Some(results) = val.get("results").and_then(|v| v.as_array()) else {
        return Ok(Vec::new());
    };
    let mut hits = Vec::with_capacity(limit.min(results.len()));
    let mut seen = HashSet::with_capacity(limit.min(results.len()));
    for item in results {
        let url_opt = item
            .pointer("/open_access/oa_url")
            .and_then(|v| v.as_str())
            .filter(|s| s.starts_with("http"))
            .or_else(|| {
                item.pointer("/primary_location/landing_page_url")
                    .and_then(|v| v.as_str())
                    .filter(|s| s.starts_with("http"))
            })
            .or_else(|| {
                item.get("doi")
                    .and_then(|v| v.as_str())
                    .filter(|s| s.starts_with("http"))
            })
            .or_else(|| {
                item.get("id")
                    .and_then(|v| v.as_str())
                    .filter(|s| s.starts_with("http"))
            });
        let Some(url) = url_opt else {
            continue;
        };
        let canon = canonicalize_url(url);
        if !seen.insert(canon) {
            continue;
        }
        let title = item
            .get("title")
            .and_then(|v| v.as_str())
            .map(collapse_whitespace)
            .unwrap_or_default();
        let mut snippet = item
            .get("abstract_inverted_index")
            .map(|inv| reconstruct_openalex_abstract(inv, 60))
            .unwrap_or_default();
        if snippet.is_empty() {
            if let Some(year) = item.get("publication_year").and_then(|v| v.as_u64()) {
                snippet = format!("OpenAlex work ({year})");
            }
        }
        hits.push(SearchHit {
            url: url.to_owned(),
            title,
            snippet,
        });
        if hits.len() >= limit {
            break;
        }
    }
    Ok(hits)
}

/// Parse CrossRef Works API JSON (`api.crossref.org/works`) into [`SearchHit`]s.
pub fn parse_crossref_works_json(raw: &str, limit: usize) -> Result<Vec<SearchHit>, String> {
    if limit == 0 {
        return Ok(Vec::new());
    }
    let val: serde_json::Value =
        serde_json::from_str(raw).map_err(|e| format!("invalid CrossRef JSON: {e}"))?;
    let Some(items) = val.pointer("/message/items").and_then(|v| v.as_array()) else {
        return Ok(Vec::new());
    };
    let mut hits = Vec::with_capacity(limit.min(items.len()));
    let mut seen = HashSet::with_capacity(limit.min(items.len()));
    for item in items {
        let url = item
            .get("URL")
            .and_then(|v| v.as_str())
            .filter(|s| s.starts_with("http"))
            .map(str::to_owned)
            .or_else(|| {
                item.get("DOI")
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.trim().is_empty())
                    .map(|doi| format!("https://doi.org/{}", doi.trim()))
            });
        let Some(url) = url else {
            continue;
        };
        let canon = canonicalize_url(&url);
        if !seen.insert(canon) {
            continue;
        }
        let title = item
            .get("title")
            .and_then(|v| v.as_array())
            .and_then(|a| a.first())
            .and_then(|v| v.as_str())
            .map(collapse_whitespace)
            .unwrap_or_default();
        let snippet = item
            .get("abstract")
            .and_then(|v| v.as_str())
            .map(|a| truncate_snippet(&strip_simple_xml_tags(a), 280))
            .filter(|s| !s.is_empty())
            .or_else(|| {
                item.get("container-title")
                    .and_then(|v| v.as_array())
                    .and_then(|a| a.first())
                    .and_then(|v| v.as_str())
                    .map(|j| format!("Published in {j}"))
            })
            .unwrap_or_default();
        hits.push(SearchHit {
            url,
            title,
            snippet,
        });
        if hits.len() >= limit {
            break;
        }
    }
    Ok(hits)
}

/// Parse Wikipedia OpenSearch (`[query, titles, descriptions, urls]`) or
/// Wikipedia REST search (`{"pages": [...]}`) JSON into [`SearchHit`]s.
pub fn parse_wikipedia_search_json(raw: &str, limit: usize) -> Result<Vec<SearchHit>, String> {
    if limit == 0 {
        return Ok(Vec::new());
    }
    let val: serde_json::Value =
        serde_json::from_str(raw).map_err(|e| format!("invalid Wikipedia JSON: {e}"))?;
    let mut hits = Vec::with_capacity(limit.min(20));
    let mut seen = HashSet::with_capacity(limit.min(20));

    // OpenSearch 4-element tuple format: [query, [titles], [descriptions], [urls]]
    if let Some(arr) = val.as_array() {
        if arr.len() >= 4 {
            let titles = arr[1].as_array();
            let descs = arr[2].as_array();
            let urls = arr[3].as_array();
            if let Some(urls) = urls {
                for (i, u_val) in urls.iter().enumerate() {
                    let Some(url) = u_val.as_str().filter(|s| s.starts_with("http")) else {
                        continue;
                    };
                    if !seen.insert(canonicalize_url(url)) {
                        continue;
                    }
                    let title = titles
                        .and_then(|t| t.get(i))
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_owned();
                    let snippet = descs
                        .and_then(|d| d.get(i))
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_owned();
                    hits.push(SearchHit {
                        url: url.to_owned(),
                        title,
                        snippet,
                    });
                    if hits.len() >= limit {
                        break;
                    }
                }
            }
        }
        return Ok(hits);
    }

    // REST v1 search format: { "pages": [ { "key": "...", "title": "...", "description": "...", "excerpt": "..." } ] }
    if let Some(pages) = val.get("pages").and_then(|v| v.as_array()) {
        for page in pages {
            let Some(key) = page.get("key").and_then(|v| v.as_str()) else {
                continue;
            };
            let url = format!("https://en.wikipedia.org/wiki/{key}");
            if !seen.insert(canonicalize_url(&url)) {
                continue;
            }
            let title = page
                .get("title")
                .and_then(|v| v.as_str())
                .unwrap_or(key)
                .to_owned();
            let snippet = page
                .get("description")
                .and_then(|v| v.as_str())
                .or_else(|| page.get("excerpt").and_then(|v| v.as_str()))
                .map(|s| truncate_snippet(&strip_simple_xml_tags(s), 280))
                .unwrap_or_default();
            hits.push(SearchHit {
                url,
                title,
                snippet,
            });
            if hits.len() >= limit {
                break;
            }
        }
    }
    Ok(hits)
}

/// Parse Hacker News Algolia API JSON (`hn.algolia.com/api/v1/search`) into [`SearchHit`]s.
pub fn parse_hn_algolia_json(raw: &str, limit: usize) -> Result<Vec<SearchHit>, String> {
    if limit == 0 {
        return Ok(Vec::new());
    }
    let val: serde_json::Value =
        serde_json::from_str(raw).map_err(|e| format!("invalid HN Algolia JSON: {e}"))?;
    let Some(items) = val.get("hits").and_then(|v| v.as_array()) else {
        return Ok(Vec::new());
    };
    let mut hits = Vec::with_capacity(limit.min(items.len()));
    let mut seen = HashSet::with_capacity(limit.min(items.len()));
    for item in items {
        let url = item
            .get("url")
            .and_then(|v| v.as_str())
            .filter(|s| s.starts_with("http"))
            .map(str::to_owned)
            .or_else(|| {
                item.get("objectID")
                    .and_then(|v| v.as_str())
                    .map(|id| format!("https://news.ycombinator.com/item?id={id}"))
            });
        let Some(url) = url else {
            continue;
        };
        if !seen.insert(canonicalize_url(&url)) {
            continue;
        }
        let title = item
            .get("title")
            .and_then(|v| v.as_str())
            .map(collapse_whitespace)
            .unwrap_or_default();
        let points = item.get("points").and_then(|v| v.as_u64()).unwrap_or(0);
        let comments = item
            .get("num_comments")
            .and_then(|v| v.as_u64())
            .unwrap_or(0);
        let story_text = item
            .get("story_text")
            .and_then(|v| v.as_str())
            .map(|s| truncate_snippet(&strip_simple_xml_tags(s), 200))
            .filter(|s| !s.is_empty());
        let snippet = match story_text {
            Some(body) => format!("HN ({points} pts, {comments} comments): {body}"),
            None => format!("Hacker News discussion ({points} points, {comments} comments)"),
        };
        hits.push(SearchHit {
            url,
            title,
            snippet,
        });
        if hits.len() >= limit {
            break;
        }
    }
    Ok(hits)
}

/// Configuration for concurrent Multi-Engine Swarm fan-out.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SwarmPolicy {
    /// Strict per-leg HTTP timeout budget.
    pub per_leg_timeout: Duration,
    /// Minimum unique canonical URLs required before triggering early-return quorum.
    pub min_unique_hits: usize,
    /// Minimum unique primary/academic URLs desired before early-return quorum.
    pub min_primary_hits: usize,
    /// Grace window after quorum is reached to let fast sibling legs finish.
    pub quorum_grace: Duration,
    /// Hard overall wall-clock budget for the entire swarm stage.
    pub overall_timeout: Duration,
}

impl SwarmPolicy {
    pub fn for_limit(limit: usize, overall_timeout: Duration) -> Self {
        let per_leg_timeout = if overall_timeout.is_zero() {
            DEFAULT_SWARM_LEG_TIMEOUT
        } else {
            overall_timeout
                .min(DEFAULT_SWARM_LEG_TIMEOUT)
                .max(Duration::from_millis(800))
        };
        Self {
            per_leg_timeout,
            min_unique_hits: limit.clamp(2, 10),
            min_primary_hits: (limit / 2).clamp(2, 4),
            quorum_grace: DEFAULT_SWARM_QUORUM_GRACE,
            overall_timeout: overall_timeout
                .min(Duration::from_millis(3500))
                .max(per_leg_timeout),
        }
    }
}

/// Compute an adaptive per-leg timeout budget for a Swarm leg so one slow
/// engine/domain never starves sibling legs or consumes the entire stage budget.
pub fn adaptive_swarm_leg_timeout(
    engine: BuiltinSearchEngine,
    base_per_leg: Duration,
    overall_budget: Duration,
    total_legs: usize,
) -> Duration {
    if overall_budget.is_zero() {
        return base_per_leg;
    }
    if total_legs <= 1 {
        return base_per_leg.min(overall_budget);
    }
    // Weight structured APIs slightly tighter than XML/HTML legs so a stalling
    // JSON API fails fast and yields to sibling legs while keeping enough
    // headroom for arXiv XML and HTML engines.
    let share_pct: u32 = match engine {
        BuiltinSearchEngine::HackerNews
        | BuiltinSearchEngine::Wikipedia
        | BuiltinSearchEngine::OpenAlex
        | BuiltinSearchEngine::CrossRef => 65,
        BuiltinSearchEngine::Ddg | BuiltinSearchEngine::Mojeek | BuiltinSearchEngine::Bing => 70,
        BuiltinSearchEngine::Arxiv => 75,
    };
    let proportional = overall_budget.saturating_mul(share_pct) / 100;
    let floor = overall_budget.min(Duration::from_millis(600));
    base_per_leg
        .min(proportional.max(floor))
        .min(overall_budget)
}

/// Incremental update streamed as each swarm leg completes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SwarmLegUpdate {
    pub engine: BuiltinSearchEngine,
    pub hits: Vec<SearchHit>,
    pub attempt: SearchAttempt,
}

/// Concurrent Multi-Engine Swarm fan-out across Web + Academic & Primary Knowledge
/// legs using `tokio::task::JoinSet`, strict per-leg timeout budgets, streaming
/// callbacks, and early-return quorum cancellation.
pub async fn search_swarm_engines_streaming<F>(
    http: &HttpClient,
    specs: &[BuiltinEngineSpec],
    query: &str,
    language: Option<&str>,
    limit: usize,
    policy: SwarmPolicy,
    mut on_leg_complete: F,
) -> Result<BuiltinSearchResult, BuiltinSearchError>
where
    F: FnMut(&SwarmLegUpdate),
{
    if specs.is_empty() {
        return Err(BuiltinSearchError {
            attempts: Vec::new(),
        });
    }

    let effective_limit = limit.max(1);
    let per_leg_limit = (effective_limit / 2).clamp(4, 12);
    let accept_lang = language
        .filter(|s| !s.trim().is_empty())
        .unwrap_or("en-US,en;q=0.9")
        .to_string();

    let mut join_set: JoinSet<(usize, SingleEngineOutcome)> = JoinSet::new();
    let mut in_flight: HashMap<usize, (BuiltinSearchEngine, Instant)> =
        HashMap::with_capacity(specs.len());

    // Launch ALL swarm legs concurrently right away (no sequential hedge delay)
    // with adaptive per-leg timeout budgets so one slow engine never starves siblings.
    let total_legs = specs.len();
    for (idx, spec) in specs.iter().enumerate() {
        let spec_clone = spec.clone();
        let client = http.clone();
        let q = query.to_string();
        let lang = accept_lang.clone();
        let leg_timeout = adaptive_swarm_leg_timeout(
            spec.engine,
            policy.per_leg_timeout,
            policy.overall_timeout,
            total_legs,
        );
        in_flight.insert(idx, (spec.engine, Instant::now()));
        join_set.spawn(async move {
            (
                idx,
                query_single_builtin_engine(
                    client,
                    spec_clone,
                    q,
                    lang,
                    per_leg_limit,
                    leg_timeout,
                )
                .await,
            )
        });
    }

    let mut completed: Vec<(usize, SingleEngineOutcome, Vec<String>)> =
        Vec::with_capacity(specs.len());
    let mut unique_urls: HashSet<String> = HashSet::with_capacity(effective_limit * 2);
    let mut primary_urls: HashSet<String> = HashSet::with_capacity(effective_limit);

    let overall_deadline = tokio::time::Instant::now() + policy.overall_timeout;
    let mut quorum_deadline: Option<tokio::time::Instant> = None;

    let has_knowledge_legs = specs.iter().any(|s| s.engine.is_knowledge_leg());
    let primary_target = if has_knowledge_legs {
        policy.min_primary_hits
    } else {
        0
    };

    enum SwarmEvent {
        Joined(Option<Result<(usize, SingleEngineOutcome), tokio::task::JoinError>>),
        GraceExpired,
        OverallExpired,
    }

    while !join_set.is_empty() {
        let event = match quorum_deadline {
            Some(q_dl) => {
                let effective_dl = q_dl.min(overall_deadline);
                tokio::select! {
                    joined = join_set.join_next() => SwarmEvent::Joined(joined),
                    _ = tokio::time::sleep_until(effective_dl) => {
                        if effective_dl == q_dl {
                            SwarmEvent::GraceExpired
                        } else {
                            SwarmEvent::OverallExpired
                        }
                    }
                }
            }
            None => tokio::select! {
                joined = join_set.join_next() => SwarmEvent::Joined(joined),
                _ = tokio::time::sleep_until(overall_deadline) => SwarmEvent::OverallExpired,
            },
        };

        match event {
            SwarmEvent::GraceExpired | SwarmEvent::OverallExpired => {
                let is_quorum = matches!(event, SwarmEvent::GraceExpired);
                join_set.abort_all();
                for (rem_idx, (engine, started)) in in_flight.drain() {
                    let (outcome, reason) = if is_quorum {
                        (
                            SearchAttemptOutcome::CancelledQuorum,
                            "cancelled after swarm quorum reached".to_string(),
                        )
                    } else {
                        (
                            SearchAttemptOutcome::Timeout,
                            format!(
                                "swarm overall budget exceeded ({}ms)",
                                policy.overall_timeout.as_millis()
                            ),
                        )
                    };
                    completed.push((
                        rem_idx,
                        SingleEngineOutcome {
                            engine,
                            hits: Vec::new(),
                            attempt: SearchAttempt {
                                engine: engine.as_str().to_string(),
                                outcome,
                                status: None,
                                hits: 0,
                                reason: Some(reason),
                                elapsed_ms: started.elapsed().as_millis() as u64,
                            },
                        },
                        Vec::new(),
                    ));
                }
                break;
            }
            SwarmEvent::Joined(Some(Ok((idx, outcome)))) => {
                in_flight.remove(&idx);
                let update = SwarmLegUpdate {
                    engine: outcome.engine,
                    hits: outcome.hits.clone(),
                    attempt: outcome.attempt.clone(),
                };
                on_leg_complete(&update);

                let mut canons = Vec::with_capacity(outcome.hits.len());
                for hit in &outcome.hits {
                    let c = canonicalize_url(&hit.url);
                    if rustscrapling_extract::classify_primary_source_tier(
                        &hit.url,
                        Some(&hit.title),
                        None,
                    )
                    .is_primary()
                    {
                        primary_urls.insert(c.clone());
                    }
                    unique_urls.insert(c.clone());
                    canons.push(c);
                }
                completed.push((idx, outcome, canons));

                if unique_urls.len() >= policy.min_unique_hits
                    && primary_urls.len() >= primary_target
                {
                    if join_set.is_empty() {
                        break;
                    }
                    if quorum_deadline.is_none() {
                        if policy.quorum_grace.is_zero() {
                            join_set.abort_all();
                            for (rem_idx, (engine, started)) in in_flight.drain() {
                                completed.push((
                                    rem_idx,
                                    SingleEngineOutcome {
                                        engine,
                                        hits: Vec::new(),
                                        attempt: SearchAttempt {
                                            engine: engine.as_str().to_string(),
                                            outcome: SearchAttemptOutcome::CancelledQuorum,
                                            status: None,
                                            hits: 0,
                                            reason: Some(
                                                "cancelled after swarm quorum reached".to_string(),
                                            ),
                                            elapsed_ms: started.elapsed().as_millis() as u64,
                                        },
                                    },
                                    Vec::new(),
                                ));
                            }
                            break;
                        }
                        quorum_deadline = Some(tokio::time::Instant::now() + policy.quorum_grace);
                    }
                }
            }
            SwarmEvent::Joined(Some(Err(_))) => {}
            SwarmEvent::Joined(None) => break,
        }
    }

    completed.sort_by_key(|(idx, _, _)| *idx);

    let mut attempts = Vec::with_capacity(completed.len());
    let mut winning_engine: Option<BuiltinSearchEngine> = None;
    let mut leg_queues: Vec<std::collections::VecDeque<(SearchHit, String)>> = Vec::new();

    for (_, outcome, canons) in completed {
        attempts.push(outcome.attempt);
        if !outcome.hits.is_empty() {
            if winning_engine.is_none() {
                winning_engine = Some(outcome.engine);
            }
            leg_queues.push(outcome.hits.into_iter().zip(canons).collect());
        }
    }

    // Domain-diverse round-robin interleave across legs:
    // Pass 1 prioritizes unseen hosts across legs so >= 4 unique primary domains
    // surface immediately; Pass 2 backfills remaining unique URLs in leg order.
    let mut merged_hits: Vec<SearchHit> = Vec::with_capacity(effective_limit);
    let mut seen_merged: HashSet<String> = HashSet::with_capacity(effective_limit);
    let mut seen_hosts: HashSet<String> = HashSet::with_capacity(effective_limit);
    let mut overflow: Vec<(SearchHit, String)> = Vec::new();
    loop {
        let mut progressed = false;
        for q in &mut leg_queues {
            while let Some((hit, canon)) = q.pop_front() {
                if !seen_merged.insert(canon.clone()) {
                    continue;
                }
                let host = super::url_select::host_from_canonical(&canon)
                    .map(str::to_owned)
                    .unwrap_or_else(|| super::url_select::host_of_url(&hit.url));
                if seen_hosts.insert(host) {
                    merged_hits.push(hit);
                    progressed = true;
                    break;
                } else {
                    overflow.push((hit, canon));
                }
            }
            if merged_hits.len() >= effective_limit {
                break;
            }
        }
        if !progressed || merged_hits.len() >= effective_limit {
            break;
        }
    }
    if merged_hits.len() < effective_limit {
        for (hit, _) in overflow {
            merged_hits.push(hit);
            if merged_hits.len() >= effective_limit {
                break;
            }
        }
    }

    if let Some(engine) = winning_engine {
        if !merged_hits.is_empty() {
            return Ok(BuiltinSearchResult {
                engine,
                hits: merged_hits,
                attempts,
            });
        }
    }

    Err(BuiltinSearchError { attempts })
}

/// Convenience wrapper for [`search_swarm_engines_streaming`] without a streaming callback.
pub async fn search_swarm_engines(
    http: &HttpClient,
    specs: &[BuiltinEngineSpec],
    query: &str,
    language: Option<&str>,
    limit: usize,
    policy: SwarmPolicy,
) -> Result<BuiltinSearchResult, BuiltinSearchError> {
    search_swarm_engines_streaming(http, specs, query, language, limit, policy, |_| {}).await
}
