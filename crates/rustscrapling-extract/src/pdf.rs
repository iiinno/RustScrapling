//! Pure-Rust lightweight PDF text and metadata extractor.
//!
//! Uses only `flate2` (already in the workspace lockfile) to parse PDF objects,
//! decompress `FlateDecode` streams under strict memory caps, resolve
//! `/ToUnicode` CMaps and UTF-16BE / PDFDocEncoding strings (covering both
//! English and Japanese PDFs), and return typed errors for encrypted,
//! image-only, oversized, or malformed PDFs.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fmt;
use std::io::Read;

use flate2::read::{DeflateDecoder, ZlibDecoder};
use serde::Serialize;

use crate::{build_stats, rank, ExtractOptions, ExtractedPage, Metadata};

/// Default upper bound on raw PDF payload size (32 MiB).
pub const DEFAULT_MAX_PDF_BYTES: usize = 32 * 1024 * 1024;
/// Default upper bound on total decompressed stream bytes across a PDF (16 MiB).
pub const DEFAULT_MAX_DECOMPRESSED_BYTES: usize = 16 * 1024 * 1024;
/// Default maximum number of pages processed from a single PDF.
pub const DEFAULT_MAX_PAGES: usize = 2000;

const MAX_RESOLVE_DEPTH: usize = 32;

/// Resource limits for [`extract_pdf`] and [`extract_pdf_page`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PdfExtractOptions {
    pub max_bytes: usize,
    pub max_decompressed_bytes: usize,
    pub max_pages: usize,
}

impl Default for PdfExtractOptions {
    fn default() -> Self {
        Self {
            max_bytes: DEFAULT_MAX_PDF_BYTES,
            max_decompressed_bytes: DEFAULT_MAX_DECOMPRESSED_BYTES,
            max_pages: DEFAULT_MAX_PAGES,
        }
    }
}

/// Typed PDF extraction failures.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PdfError {
    TooLarge { size: usize, max_bytes: usize },
    Encrypted,
    ImageOnly { page_count: usize },
    Invalid(String),
}

impl fmt::Display for PdfError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TooLarge { size, max_bytes } => {
                write!(f, "PDF exceeds size cap ({size} bytes > {max_bytes} bytes)")
            }
            Self::Encrypted => write!(f, "PDF is encrypted and requires a password"),
            Self::ImageOnly { page_count } => write!(
                f,
                "PDF contains no extractable text ({page_count} page(s); likely scanned or image-only)"
            ),
            Self::Invalid(msg) => write!(f, "invalid PDF: {msg}"),
        }
    }
}

impl std::error::Error for PdfError {}

/// Extracted PDF document metadata.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct PdfMetadata {
    pub title: Option<String>,
    pub author: Option<String>,
    pub page_count: usize,
}

/// Result of extracting text and metadata from a PDF byte slice.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ExtractedPdf {
    pub metadata: PdfMetadata,
    pub text: String,
    pub markdown: String,
    pub pages: Vec<String>,
}

/// Detect whether a response is a PDF by `Content-Type: application/pdf` OR
/// `%PDF-` magic header.
pub fn is_pdf(content_type: Option<&str>, bytes: &[u8]) -> bool {
    if let Some(ct) = content_type {
        let media_type = ct.split(';').next().unwrap_or("").trim();
        if media_type.eq_ignore_ascii_case("application/pdf")
            || media_type.eq_ignore_ascii_case("application/x-pdf")
        {
            return true;
        }
    }
    has_pdf_magic(bytes)
}

fn has_pdf_magic(bytes: &[u8]) -> bool {
    let trimmed = trim_leading_ws_and_bom(bytes);
    if trimmed.starts_with(b"%PDF-") {
        return true;
    }
    // PDF 1.7 §7.5.2 allows up to 1024 leading bytes before `%PDF-` in some generators,
    // as long as the prefix does not look like HTML/XML.
    let head = &bytes[..bytes.len().min(1024)];
    if head.starts_with(b"<!") || head.starts_with(b"<html") || head.starts_with(b"<HTML") {
        return false;
    }
    head.windows(5).any(|w| w == b"%PDF-")
}

fn trim_leading_ws_and_bom(mut bytes: &[u8]) -> &[u8] {
    if bytes.starts_with(&[0xEF, 0xBB, 0xBF]) {
        bytes = &bytes[3..];
    }
    while let Some(&b) = bytes.first() {
        if matches!(b, b' ' | b'\t' | b'\r' | b'\n' | 0x0C) {
            bytes = &bytes[1..];
        } else {
            break;
        }
    }
    bytes
}

/// Extract readable text, markdown, and metadata (`title`, `author`, `page_count`)
/// from a PDF byte slice.
pub fn extract_pdf(bytes: &[u8], options: PdfExtractOptions) -> Result<ExtractedPdf, PdfError> {
    if bytes.len() > options.max_bytes {
        return Err(PdfError::TooLarge {
            size: bytes.len(),
            max_bytes: options.max_bytes,
        });
    }
    if !has_pdf_magic(bytes) {
        return Err(PdfError::Invalid("missing %PDF- header".into()));
    }

    let mut doc = PdfDoc::parse(bytes, options)?;
    if doc.is_encrypted() {
        return Err(PdfError::Encrypted);
    }

    let metadata_info = doc.extract_info_metadata();
    let page_entries = doc.collect_pages(options.max_pages);
    let page_count = if !page_entries.is_empty() {
        page_entries.len()
    } else {
        doc.pages_tree_count().unwrap_or(0)
    };

    if page_count == 0 {
        return Err(PdfError::Invalid("no pages found in PDF".into()));
    }

    let mut extracted_pages = Vec::with_capacity(page_entries.len());
    for entry in &page_entries {
        let text = doc.extract_page_text(entry)?;
        extracted_pages.push(text);
    }

    let non_empty_pages: Vec<&str> = extracted_pages
        .iter()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .collect();

    if non_empty_pages.is_empty() {
        return Err(PdfError::ImageOnly { page_count });
    }

    let text = non_empty_pages.join("\n\n");
    let markdown = build_markdown(metadata_info.0.as_deref(), &non_empty_pages);

    Ok(ExtractedPdf {
        metadata: PdfMetadata {
            title: metadata_info.0,
            author: metadata_info.1,
            page_count,
        },
        text,
        markdown,
        pages: extracted_pages,
    })
}

/// Extract a PDF into the crate's standard [`ExtractedPage`] representation so
/// HTTP/CLI pipelines handle PDFs uniformly alongside HTML documents.
pub fn extract_pdf_page(
    bytes: &[u8],
    pdf_options: PdfExtractOptions,
    extract_options: ExtractOptions<'_>,
) -> Result<ExtractedPage, PdfError> {
    let pdf = extract_pdf(bytes, pdf_options)?;
    let mut metadata = Metadata::default();
    metadata.title = pdf.metadata.title.clone();
    metadata.author = pdf.metadata.author.clone();
    metadata.page_count = Some(pdf.metadata.page_count);
    if let Some(url) = extract_options.page_url {
        metadata.canonical_url = Some(url.to_owned());
    }

    let headings = pdf.metadata.title.clone().into_iter().collect::<Vec<_>>();
    let raw_paragraphs: Vec<String> = pdf
        .text
        .split("\n\n")
        .flat_map(|block| block.lines())
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(str::to_owned)
        .collect();
    let paragraphs =
        rank::rank_paragraphs(&raw_paragraphs, extract_options.query.unwrap_or_default());
    let chars = pdf.text.chars().filter(|c| !c.is_whitespace()).count();
    let stats = build_stats(chars, chars, false);

    Ok(ExtractedPage {
        metadata,
        html: String::new(),
        markdown: pdf.markdown,
        text: pdf.text,
        headings,
        paragraphs,
        stats,
    })
}

fn build_markdown(title: Option<&str>, pages: &[&str]) -> String {
    let mut out = String::new();
    if let Some(t) = title.map(str::trim).filter(|t| !t.is_empty()) {
        let first_line = pages
            .first()
            .and_then(|p| p.lines().next())
            .map(str::trim)
            .unwrap_or("");
        if first_line != t {
            out.push_str("# ");
            out.push_str(t);
            out.push_str("\n\n");
        }
    }
    out.push_str(&pages.join("\n\n"));
    out
}

// ---------------------------------------------------------------------------
// Minimal PDF object model & scanner
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
enum Obj {
    Null,
    Bool,
    Int(i64),
    Real,
    Name(String),
    Str(Vec<u8>),
    Array(Vec<Obj>),
    Dict(BTreeMap<String, Obj>),
    Ref(u32),
    Stream {
        dict: BTreeMap<String, Obj>,
        data: Vec<u8>,
    },
}

impl Obj {
    fn as_dict(&self) -> Option<&BTreeMap<String, Obj>> {
        match self {
            Obj::Dict(d) | Obj::Stream { dict: d, .. } => Some(d),
            _ => None,
        }
    }

    fn as_name(&self) -> Option<&str> {
        match self {
            Obj::Name(s) => Some(s.as_str()),
            _ => None,
        }
    }

    fn as_int(&self) -> Option<i64> {
        match self {
            Obj::Int(n) => Some(*n),
            _ => None,
        }
    }

    fn as_bytes(&self) -> Option<&[u8]> {
        match self {
            Obj::Str(b) => Some(b.as_slice()),
            _ => None,
        }
    }

    fn as_array(&self) -> Option<&[Obj]> {
        match self {
            Obj::Array(a) => Some(a.as_slice()),
            _ => None,
        }
    }

    fn as_ref(&self) -> Option<u32> {
        match self {
            Obj::Ref(num) => Some(*num),
            _ => None,
        }
    }
}

struct PageEntry {
    obj_num: u32,
    inherited_resources: Option<Obj>,
}

struct PdfDoc {
    objects: BTreeMap<u32, Obj>,
    trailers: Vec<BTreeMap<String, Obj>>,
    max_decompressed_bytes: usize,
    decompressed_used: usize,
}

impl PdfDoc {
    fn parse(bytes: &[u8], options: PdfExtractOptions) -> Result<Self, PdfError> {
        let mut doc = Self {
            objects: BTreeMap::new(),
            trailers: Vec::new(),
            max_decompressed_bytes: options.max_decompressed_bytes,
            decompressed_used: 0,
        };

        let mut pos = 0usize;
        let len = bytes.len();
        while pos < len {
            skip_ws_and_comments(bytes, &mut pos);
            if pos >= len {
                break;
            }
            // Check for `trailer`
            if bytes[pos..].starts_with(b"trailer") && is_boundary(bytes.get(pos + 7).copied()) {
                pos += 7;
                skip_ws_and_comments(bytes, &mut pos);
                if let Some(Obj::Dict(dict)) = parse_object(bytes, &mut pos, 0) {
                    doc.trailers.push(dict);
                }
                continue;
            }
            // Check for indirect object `<num> <gen> obj`
            if bytes[pos].is_ascii_digit() {
                let saved = pos;
                if let Some((obj_num, _gen_num)) = try_parse_obj_header(bytes, &mut pos) {
                    skip_ws_and_comments(bytes, &mut pos);
                    if let Some(obj) = parse_object(bytes, &mut pos, 0) {
                        doc.objects.insert(obj_num, obj);
                        // Advance past optional `endobj`
                        skip_ws_and_comments(bytes, &mut pos);
                        if bytes[pos..].starts_with(b"endobj") {
                            pos += 6;
                        }
                        continue;
                    }
                }
                pos = saved;
            }
            // Advance to next line or token
            advance_token_or_line(bytes, &mut pos);
        }

        // Unpack any Object Streams (`/Type /ObjStm`) so PDF 1.5+ compressed
        // objects (often containing `/Info`, `/Catalog`, `/Pages`, fonts) are visible.
        let objstm_ids: Vec<u32> = doc
            .objects
            .iter()
            .filter_map(|(&id, obj)| {
                let dict = obj.as_dict()?;
                if dict.get("Type").and_then(Obj::as_name) == Some("ObjStm") {
                    Some(id)
                } else {
                    None
                }
            })
            .collect();
        for id in objstm_ids {
            let _ = doc.unpack_object_stream(id);
        }

        Ok(doc)
    }

    fn unpack_object_stream(&mut self, obj_num: u32) -> Result<(), PdfError> {
        let Some(Obj::Stream { dict, data }) = self.objects.get(&obj_num).cloned() else {
            return Ok(());
        };
        let n = dict.get("N").and_then(Obj::as_int).unwrap_or(0).max(0) as usize;
        let first = dict.get("First").and_then(Obj::as_int).unwrap_or(0).max(0) as usize;
        if n == 0 || n > 10_000 {
            return Ok(());
        }
        let decoded = self.decode_stream(&dict, &data)?;
        if first > decoded.len() {
            return Ok(());
        }
        let header = &decoded[..first];
        let mut hpos = 0usize;
        let mut pairs = Vec::with_capacity(n);
        for _ in 0..n {
            skip_ws_and_comments(header, &mut hpos);
            let Some(num) = read_int(header, &mut hpos) else {
                break;
            };
            skip_ws_and_comments(header, &mut hpos);
            let Some(offset) = read_int(header, &mut hpos) else {
                break;
            };
            if num >= 0 && offset >= 0 {
                pairs.push((num as u32, offset as usize));
            }
        }
        let body = &decoded[first..];
        for (id, offset) in pairs {
            if offset < body.len() {
                let mut p = offset;
                if let Some(obj) = parse_object(body, &mut p, 0) {
                    self.objects.entry(id).or_insert(obj);
                }
            }
        }
        Ok(())
    }

    fn is_encrypted(&self) -> bool {
        // 1. Check classic trailers
        for t in &self.trailers {
            if let Some(enc) = t.get("Encrypt") {
                if !matches!(enc, Obj::Null) {
                    return true;
                }
            }
        }
        // 2. Check XRef streams (`/Type /XRef` with `/Encrypt`) and Standard encryption dicts
        for obj in self.objects.values() {
            if let Some(dict) = obj.as_dict() {
                if dict.get("Type").and_then(Obj::as_name) == Some("XRef") {
                    if let Some(enc) = dict.get("Encrypt") {
                        if !matches!(enc, Obj::Null) {
                            return true;
                        }
                    }
                }
                if dict.get("Filter").and_then(Obj::as_name) == Some("Standard")
                    && dict.contains_key("V")
                    && dict.contains_key("R")
                    && (dict.contains_key("O") || dict.contains_key("U"))
                {
                    return true;
                }
            }
        }
        false
    }

    fn resolve<'a>(&'a self, obj: &'a Obj, depth: usize) -> Option<&'a Obj> {
        if depth > MAX_RESOLVE_DEPTH {
            return None;
        }
        match obj {
            Obj::Ref(num) => {
                let target = self.objects.get(num)?;
                self.resolve(target, depth + 1)
            }
            other => Some(other),
        }
    }

    fn trailer_entry(&self, key: &str) -> Option<&Obj> {
        // Latest trailer wins (incremental updates).
        for t in self.trailers.iter().rev() {
            if let Some(val) = t.get(key) {
                return Some(val);
            }
        }
        // Fallback: XRef stream dictionary.
        for obj in self.objects.values().rev() {
            if let Some(dict) = obj.as_dict() {
                if dict.get("Type").and_then(Obj::as_name) == Some("XRef") {
                    if let Some(val) = dict.get(key) {
                        return Some(val);
                    }
                }
            }
        }
        None
    }

    fn extract_info_metadata(&self) -> (Option<String>, Option<String>) {
        let info_dict = self
            .trailer_entry("Info")
            .and_then(|obj| self.resolve(obj, 0))
            .and_then(Obj::as_dict)
            .or_else(|| {
                self.objects.values().find_map(|obj| {
                    let dict = obj.as_dict()?;
                    if dict.get("Type").is_none()
                        && (dict.contains_key("Title") || dict.contains_key("Author"))
                    {
                        Some(dict)
                    } else {
                        None
                    }
                })
            });

        let Some(dict) = info_dict else {
            return (None, None);
        };
        let title = dict
            .get("Title")
            .and_then(|o| self.resolve(o, 0))
            .and_then(Obj::as_bytes)
            .map(decode_pdf_text_string)
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty());
        let author = dict
            .get("Author")
            .and_then(|o| self.resolve(o, 0))
            .and_then(Obj::as_bytes)
            .map(decode_pdf_text_string)
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty());
        (title, author)
    }

    fn pages_tree_count(&self) -> Option<usize> {
        let root = self
            .trailer_entry("Root")
            .and_then(|o| self.resolve(o, 0))
            .and_then(Obj::as_dict)?;
        let pages = root
            .get("Pages")
            .and_then(|o| self.resolve(o, 0))
            .and_then(Obj::as_dict)?;
        pages
            .get("Count")
            .and_then(Obj::as_int)
            .filter(|&c| c > 0)
            .map(|c| c as usize)
    }

    fn collect_pages(&self, max_pages: usize) -> Vec<PageEntry> {
        let mut result = Vec::new();
        let mut visited = BTreeSet::new();

        // Try traversing /Root -> /Pages -> /Kids
        let catalog_pages_ref = self
            .trailer_entry("Root")
            .and_then(|o| self.resolve(o, 0))
            .and_then(Obj::as_dict)
            .or_else(|| {
                self.objects.values().find_map(|o| {
                    let d = o.as_dict()?;
                    (d.get("Type").and_then(Obj::as_name) == Some("Catalog")).then_some(d)
                })
            })
            .and_then(|cat| cat.get("Pages"))
            .and_then(Obj::as_ref);

        if let Some(pages_root) = catalog_pages_ref {
            self.walk_pages_node(pages_root, None, &mut visited, &mut result, max_pages, 0);
        }

        if !result.is_empty() {
            return result;
        }

        // Fallback: scan objects for `/Type /Page` in object-number order.
        for (&obj_num, obj) in &self.objects {
            if result.len() >= max_pages {
                break;
            }
            if let Some(dict) = obj.as_dict() {
                if dict.get("Type").and_then(Obj::as_name) == Some("Page") {
                    result.push(PageEntry {
                        obj_num,
                        inherited_resources: None,
                    });
                }
            }
        }
        result
    }

    fn walk_pages_node(
        &self,
        obj_num: u32,
        inherited_resources: Option<Obj>,
        visited: &mut BTreeSet<u32>,
        out: &mut Vec<PageEntry>,
        max_pages: usize,
        depth: usize,
    ) {
        if depth > MAX_RESOLVE_DEPTH || out.len() >= max_pages || !visited.insert(obj_num) {
            return;
        }
        let Some(obj) = self.objects.get(&obj_num) else {
            return;
        };
        let Some(dict) = obj.as_dict() else {
            return;
        };
        let node_resources = dict.get("Resources").cloned().or(inherited_resources);
        match dict.get("Type").and_then(Obj::as_name) {
            Some("Page") => {
                out.push(PageEntry {
                    obj_num,
                    inherited_resources: node_resources,
                });
            }
            Some("Pages") => {
                if let Some(kids) = dict
                    .get("Kids")
                    .and_then(|k| self.resolve(k, 0))
                    .and_then(Obj::as_array)
                {
                    for kid in kids {
                        if let Some(kid_num) = kid.as_ref() {
                            self.walk_pages_node(
                                kid_num,
                                node_resources.clone(),
                                visited,
                                out,
                                max_pages,
                                depth + 1,
                            );
                        }
                    }
                }
            }
            _ => {}
        }
    }

    fn decode_stream(
        &mut self,
        dict: &BTreeMap<String, Obj>,
        raw: &[u8],
    ) -> Result<Vec<u8>, PdfError> {
        let filters: Vec<String> = match dict.get("Filter").and_then(|f| self.resolve(f, 0)) {
            Some(Obj::Name(name)) => vec![name.clone()],
            Some(Obj::Array(arr)) => arr
                .iter()
                .filter_map(|item| self.resolve(item, 0).and_then(Obj::as_name))
                .map(str::to_owned)
                .collect(),
            _ => Vec::new(),
        };

        let mut data = raw.to_vec();
        for filter in filters {
            match filter.as_str() {
                "FlateDecode" | "Fl" => {
                    let remaining = self
                        .max_decompressed_bytes
                        .saturating_sub(self.decompressed_used);
                    if remaining == 0 {
                        return Err(PdfError::TooLarge {
                            size: self.decompressed_used,
                            max_bytes: self.max_decompressed_bytes,
                        });
                    }
                    let decoded = decompress_flate(&data, remaining)?;
                    self.decompressed_used = self.decompressed_used.saturating_add(decoded.len());
                    data = decoded;
                }
                "ASCIIHexDecode" | "AHx" => {
                    data = decode_ascii_hex(&data);
                }
                _ => {
                    // Unsupported stream filter (e.g. DCTDecode/JPXDecode for images):
                    // return empty bytes so image streams don't fail text extraction.
                    return Ok(Vec::new());
                }
            }
        }
        Ok(data)
    }

    fn extract_page_text(&mut self, entry: &PageEntry) -> Result<String, PdfError> {
        let Some(page_dict) = self
            .objects
            .get(&entry.obj_num)
            .and_then(Obj::as_dict)
            .cloned()
        else {
            return Ok(String::new());
        };

        let resources_obj = page_dict
            .get("Resources")
            .cloned()
            .or_else(|| entry.inherited_resources.clone());
        let fonts = self.load_fonts(resources_obj.as_ref())?;
        let xobjects = self.load_form_xobjects(resources_obj.as_ref());

        // Collect content streams
        let Some(contents) = page_dict.get("Contents").cloned() else {
            return Ok(String::new());
        };
        let stream_objs: Vec<(BTreeMap<String, Obj>, Vec<u8>)> = match self.resolve(&contents, 0) {
            Some(Obj::Stream { dict, data }) => vec![(dict.clone(), data.clone())],
            Some(Obj::Array(arr)) => arr
                .iter()
                .filter_map(|item| match self.resolve(item, 0) {
                    Some(Obj::Stream { dict, data }) => Some((dict.clone(), data.clone())),
                    _ => None,
                })
                .collect(),
            _ => Vec::new(),
        };

        let mut combined = Vec::new();
        for (dict, raw) in stream_objs {
            let decoded = self.decode_stream(&dict, &raw)?;
            if !combined.is_empty() {
                combined.push(b'\n');
            }
            combined.extend_from_slice(&decoded);
        }

        self.interpret_content_stream(&combined, &fonts, &xobjects, 0)
    }

    fn load_fonts(
        &mut self,
        resources_obj: Option<&Obj>,
    ) -> Result<HashMap<String, FontDecoder>, PdfError> {
        let mut fonts = HashMap::new();
        let Some(res_dict) = resources_obj
            .and_then(|o| self.resolve(o, 0))
            .and_then(Obj::as_dict)
            .cloned()
        else {
            return Ok(fonts);
        };
        let Some(font_dict) = res_dict
            .get("Font")
            .and_then(|o| self.resolve(o, 0))
            .and_then(Obj::as_dict)
            .cloned()
        else {
            return Ok(fonts);
        };

        for (font_name, font_ref) in font_dict {
            let Some(fdict) = self.resolve(&font_ref, 0).and_then(Obj::as_dict).cloned() else {
                continue;
            };
            let decoder = self.build_font_decoder(&fdict)?;
            fonts.insert(font_name, decoder);
        }
        Ok(fonts)
    }

    fn build_font_decoder(
        &mut self,
        fdict: &BTreeMap<String, Obj>,
    ) -> Result<FontDecoder, PdfError> {
        let mut decoder = FontDecoder::default();

        // Check /ToUnicode CMap stream
        if let Some(Obj::Stream { dict, data }) = fdict
            .get("ToUnicode")
            .and_then(|o| self.resolve(o, 0))
            .cloned()
        {
            let cmap_bytes = self.decode_stream(&dict, &data)?;
            decoder.cmap = Some(ToUnicodeCMap::parse(&cmap_bytes));
        }

        // Check /Encoding
        if let Some(enc) = fdict.get("Encoding").and_then(|o| self.resolve(o, 0)) {
            match enc {
                Obj::Name(name) => {
                    decoder.identity_2byte = matches!(name.as_str(), "Identity-H" | "Identity-V");
                    decoder.base_encoding = name.clone();
                }
                Obj::Dict(ed) => {
                    if let Some(base) = ed.get("BaseEncoding").and_then(Obj::as_name) {
                        decoder.base_encoding = base.to_owned();
                    }
                    if let Some(diffs) = ed
                        .get("Differences")
                        .and_then(|d| self.resolve(d, 0))
                        .and_then(Obj::as_array)
                    {
                        let mut code = 0u32;
                        for item in diffs {
                            match item {
                                Obj::Int(n) if *n >= 0 => code = *n as u32,
                                Obj::Name(glyph) => {
                                    if let Some(ch) = glyph_name_to_str(glyph) {
                                        decoder.differences.insert(code, ch.to_owned());
                                    }
                                    code = code.saturating_add(1);
                                }
                                _ => {}
                            }
                        }
                    }
                }
                _ => {}
            }
        }

        Ok(decoder)
    }

    fn load_form_xobjects(&self, resources_obj: Option<&Obj>) -> HashMap<String, u32> {
        let mut out = HashMap::new();
        let Some(res_dict) = resources_obj
            .and_then(|o| self.resolve(o, 0))
            .and_then(Obj::as_dict)
        else {
            return out;
        };
        let Some(xobj_dict) = res_dict
            .get("XObject")
            .and_then(|o| self.resolve(o, 0))
            .and_then(Obj::as_dict)
        else {
            return out;
        };
        for (name, val) in xobj_dict {
            if let Some(num) = val.as_ref() {
                if let Some(d) = self.objects.get(&num).and_then(Obj::as_dict) {
                    if d.get("Subtype").and_then(Obj::as_name) == Some("Form") {
                        out.insert(name.clone(), num);
                    }
                }
            }
        }
        out
    }

    fn interpret_content_stream(
        &mut self,
        stream: &[u8],
        fonts: &HashMap<String, FontDecoder>,
        xobjects: &HashMap<String, u32>,
        depth: usize,
    ) -> Result<String, PdfError> {
        if depth > 8 {
            return Ok(String::new());
        }
        let tokens = tokenize_content_stream(stream);
        let mut operands: Vec<ContentToken> = Vec::new();
        let mut current_font: Option<&FontDecoder> = None;
        let mut out = String::new();
        let mut last_tm_y: Option<f64> = None;

        for tok in tokens {
            match tok {
                ContentToken::Op(op) => {
                    match op.as_str() {
                        "BT" => {
                            last_tm_y = None;
                        }
                        "ET" => {
                            push_newline(&mut out);
                            last_tm_y = None;
                        }
                        "Tf" => {
                            if operands.len() >= 2 {
                                if let ContentToken::Name(ref fname) = operands[operands.len() - 2]
                                {
                                    current_font = fonts.get(fname);
                                }
                            }
                        }
                        "T*" => {
                            push_newline(&mut out);
                        }
                        "Td" | "TD" => {
                            if operands.len() >= 2 {
                                let tx = operands[operands.len() - 2].as_f64().unwrap_or(0.0);
                                let ty = operands[operands.len() - 1].as_f64().unwrap_or(0.0);
                                if ty.abs() > 0.01 {
                                    push_newline(&mut out);
                                } else if tx > 0.5 {
                                    push_space_if_needed(&mut out);
                                }
                            }
                        }
                        "Tm" => {
                            if operands.len() >= 6 {
                                let y = operands[operands.len() - 1].as_f64().unwrap_or(0.0);
                                if let Some(prev_y) = last_tm_y {
                                    if (y - prev_y).abs() > 2.0 {
                                        push_newline(&mut out);
                                    }
                                }
                                last_tm_y = Some(y);
                            }
                        }
                        "Tj" => {
                            if let Some(ContentToken::Str(bytes)) = operands.last() {
                                let decoded = decode_text_bytes(bytes, current_font);
                                out.push_str(&decoded);
                            }
                        }
                        "'" => {
                            push_newline(&mut out);
                            if let Some(ContentToken::Str(bytes)) = operands.last() {
                                let decoded = decode_text_bytes(bytes, current_font);
                                out.push_str(&decoded);
                            }
                        }
                        "\"" => {
                            push_newline(&mut out);
                            if let Some(ContentToken::Str(bytes)) = operands.last() {
                                let decoded = decode_text_bytes(bytes, current_font);
                                out.push_str(&decoded);
                            }
                        }
                        "TJ" => {
                            if let Some(ContentToken::Array(items)) = operands.last() {
                                for item in items {
                                    match item {
                                        ContentToken::Str(bytes) => {
                                            let decoded = decode_text_bytes(bytes, current_font);
                                            out.push_str(&decoded);
                                        }
                                        ContentToken::Num(kern) if *kern <= -180.0 => {
                                            push_space_if_needed(&mut out);
                                        }
                                        _ => {}
                                    }
                                }
                            }
                        }
                        "Do" => {
                            if let Some(ContentToken::Name(ref name)) = operands.last() {
                                if let Some(&form_num) = xobjects.get(name) {
                                    if let Some(Obj::Stream { dict, data }) =
                                        self.objects.get(&form_num).cloned()
                                    {
                                        let form_res = dict.get("Resources").cloned();
                                        let mut merged_fonts = fonts.clone();
                                        if let Ok(local_fonts) = self.load_fonts(form_res.as_ref())
                                        {
                                            merged_fonts.extend(local_fonts);
                                        }
                                        let form_xobjs = self.load_form_xobjects(form_res.as_ref());
                                        if let Ok(form_bytes) = self.decode_stream(&dict, &data) {
                                            let sub = self.interpret_content_stream(
                                                &form_bytes,
                                                &merged_fonts,
                                                &form_xobjs,
                                                depth + 1,
                                            )?;
                                            if !sub.trim().is_empty() {
                                                push_newline(&mut out);
                                                out.push_str(sub.trim());
                                                push_newline(&mut out);
                                            }
                                        }
                                    }
                                }
                            }
                        }
                        _ => {}
                    }
                    operands.clear();
                }
                other => operands.push(other),
            }
        }

        Ok(clean_page_text(&out))
    }
}

fn push_newline(out: &mut String) {
    if !out.is_empty() && !out.ends_with('\n') {
        out.push('\n');
    }
}

fn push_space_if_needed(out: &mut String) {
    if let Some(last) = out.chars().last() {
        if !last.is_whitespace() {
            out.push(' ');
        }
    }
}

fn clean_page_text(raw: &str) -> String {
    let mut lines = Vec::new();
    for line in raw.lines() {
        let trimmed = line.trim();
        if !trimmed.is_empty() {
            lines.push(trimmed);
        }
    }
    lines.join("\n")
}

// ---------------------------------------------------------------------------
// Font & ToUnicode CMap decoding
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, Default)]
struct FontDecoder {
    cmap: Option<ToUnicodeCMap>,
    base_encoding: String,
    identity_2byte: bool,
    differences: HashMap<u32, String>,
}

#[derive(Clone, Debug, Default)]
struct ToUnicodeCMap {
    map_1byte: HashMap<u8, String>,
    map_2byte: HashMap<u16, String>,
    has_2byte: bool,
}

impl ToUnicodeCMap {
    fn parse(bytes: &[u8]) -> Self {
        let mut cmap = Self::default();
        let text = String::from_utf8_lossy(bytes);
        let tokens = tokenize_cmap(&text);
        let mut i = 0usize;

        while i < tokens.len() {
            match tokens[i].as_str() {
                "beginbfchar" => {
                    i += 1;
                    while i + 1 < tokens.len() && tokens[i] != "endbfchar" {
                        let src = &tokens[i];
                        let dst = &tokens[i + 1];
                        if let (Some(src_bytes), Some(dst_str)) = (
                            parse_cmap_hex(src),
                            parse_cmap_hex(dst).map(|b| decode_utf16be(&b)),
                        ) {
                            cmap.insert(&src_bytes, dst_str);
                        }
                        i += 2;
                    }
                }
                "beginbfrange" => {
                    i += 1;
                    while i + 2 < tokens.len() && tokens[i] != "endbfrange" {
                        let start_tok = &tokens[i];
                        let end_tok = &tokens[i + 1];
                        let dst_tok = &tokens[i + 2];
                        if let (Some(start_b), Some(end_b)) =
                            (parse_cmap_hex(start_tok), parse_cmap_hex(end_tok))
                        {
                            let start_code = bytes_to_u32(&start_b);
                            let end_code = bytes_to_u32(&end_b);
                            let width = start_b.len();
                            if dst_tok == "[" {
                                // Array destination: `<start> <end> [<d1> <d2> ...]`
                                i += 3;
                                let mut code = start_code;
                                while i < tokens.len() && tokens[i] != "]" {
                                    if code <= end_code {
                                        if let Some(db) = parse_cmap_hex(&tokens[i]) {
                                            cmap.insert_code(width, code, decode_utf16be(&db));
                                        }
                                        code = code.saturating_add(1);
                                    }
                                    i += 1;
                                }
                                if i < tokens.len() && tokens[i] == "]" {
                                    i += 1;
                                }
                                continue;
                            } else if let Some(mut dst_b) = parse_cmap_hex(dst_tok) {
                                // Scalar destination: increment last code unit for each step
                                let count = end_code.saturating_sub(start_code).min(65535);
                                for offset in 0..=count {
                                    let code = start_code + offset;
                                    cmap.insert_code(width, code, decode_utf16be(&dst_b));
                                    increment_be_bytes(&mut dst_b);
                                }
                            }
                        }
                        i += 3;
                    }
                }
                _ => i += 1,
            }
        }
        cmap
    }

    fn insert(&mut self, src: &[u8], dst: String) {
        match src.len() {
            1 => {
                self.map_1byte.insert(src[0], dst);
            }
            2 => {
                self.has_2byte = true;
                self.map_2byte
                    .insert(u16::from_be_bytes([src[0], src[1]]), dst);
            }
            _ => {}
        }
    }

    fn insert_code(&mut self, width: usize, code: u32, dst: String) {
        match width {
            1 if code <= 0xFF => {
                self.map_1byte.insert(code as u8, dst);
            }
            2 if code <= 0xFFFF => {
                self.has_2byte = true;
                self.map_2byte.insert(code as u16, dst);
            }
            _ => {}
        }
    }

    fn decode(&self, bytes: &[u8]) -> String {
        let mut out = String::new();
        let mut i = 0usize;
        while i < bytes.len() {
            if self.has_2byte && i + 1 < bytes.len() {
                let code = u16::from_be_bytes([bytes[i], bytes[i + 1]]);
                if let Some(s) = self.map_2byte.get(&code) {
                    out.push_str(s);
                    i += 2;
                    continue;
                }
            }
            if let Some(s) = self.map_1byte.get(&bytes[i]) {
                out.push_str(s);
                i += 1;
                continue;
            }
            if self.has_2byte && i + 1 < bytes.len() {
                // Fallback for unmapped 2-byte Identity CID
                let code = u16::from_be_bytes([bytes[i], bytes[i + 1]]);
                if let Some(ch) = char::from_u32(code as u32) {
                    if !ch.is_control() || ch.is_whitespace() {
                        out.push(ch);
                    }
                }
                i += 2;
            } else {
                out.push(pdf_doc_encoding_char(bytes[i]));
                i += 1;
            }
        }
        out
    }
}

fn tokenize_cmap(input: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let bytes = input.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        if b.is_ascii_whitespace() {
            i += 1;
        } else if b == b'%' {
            while i < bytes.len() && bytes[i] != b'\n' && bytes[i] != b'\r' {
                i += 1;
            }
        } else if b == b'<' {
            let start = i;
            i += 1;
            while i < bytes.len() && bytes[i] != b'>' {
                i += 1;
            }
            if i < bytes.len() {
                i += 1;
            }
            tokens.push(input[start..i].to_owned());
        } else if b == b'[' || b == b']' {
            tokens.push((b as char).to_string());
            i += 1;
        } else {
            let start = i;
            while i < bytes.len()
                && !bytes[i].is_ascii_whitespace()
                && !matches!(bytes[i], b'<' | b'>' | b'[' | b']' | b'%')
            {
                i += 1;
            }
            if i == start {
                // A stray `>` (the second one of `>>` closing `/CIDSystemInfo << ... >>`)
                // matches no branch; skip it or this loop never advances.
                i += 1;
                continue;
            }
            tokens.push(input[start..i].to_owned());
        }
    }
    tokens
}

fn parse_cmap_hex(tok: &str) -> Option<Vec<u8>> {
    let inner = tok.strip_prefix('<')?.strip_suffix('>')?;
    let nibbles: Vec<u8> = inner
        .bytes()
        .filter(|b| !b.is_ascii_whitespace())
        .map(hex_val)
        .collect::<Option<Vec<_>>>()?;
    if nibbles.is_empty() {
        return None;
    }
    let mut out = Vec::with_capacity(nibbles.len().div_ceil(2));
    let mut i = 0usize;
    while i < nibbles.len() {
        let hi = nibbles[i];
        let lo = if i + 1 < nibbles.len() {
            nibbles[i + 1]
        } else {
            0
        };
        out.push((hi << 4) | lo);
        i += 2;
    }
    Some(out)
}

fn bytes_to_u32(bytes: &[u8]) -> u32 {
    let mut acc = 0u32;
    for &b in bytes.iter().take(4) {
        acc = (acc << 8) | (b as u32);
    }
    acc
}

fn increment_be_bytes(bytes: &mut [u8]) {
    for b in bytes.iter_mut().rev() {
        let (next, overflow) = b.overflowing_add(1);
        *b = next;
        if !overflow {
            break;
        }
    }
}

fn decode_text_bytes(bytes: &[u8], font: Option<&FontDecoder>) -> String {
    if bytes.starts_with(&[0xFE, 0xFF]) {
        return decode_utf16be(&bytes[2..]);
    }
    if bytes.starts_with(&[0xFF, 0xFE]) {
        return decode_utf16le(&bytes[2..]);
    }
    if let Some(decoder) = font {
        if let Some(ref cmap) = decoder.cmap {
            return cmap.decode(bytes);
        }
        if decoder.identity_2byte && bytes.len() >= 2 && bytes.len().is_multiple_of(2) {
            return decode_utf16be(bytes);
        }
        if !decoder.differences.is_empty() {
            let mut out = String::new();
            for &b in bytes {
                if let Some(mapped) = decoder.differences.get(&(b as u32)) {
                    out.push_str(mapped);
                } else {
                    out.push(pdf_doc_encoding_char(b));
                }
            }
            return out;
        }
    }
    decode_pdf_doc_encoding(bytes)
}

/// Decode a PDF text string (used in `/Info` metadata like `/Title`, `/Author`):
/// supports UTF-16BE BOM, UTF-16LE BOM, UTF-8 BOM, and PDFDocEncoding.
pub(crate) fn decode_pdf_text_string(bytes: &[u8]) -> String {
    if bytes.starts_with(&[0xFE, 0xFF]) {
        return decode_utf16be(&bytes[2..]);
    }
    if bytes.starts_with(&[0xFF, 0xFE]) {
        return decode_utf16le(&bytes[2..]);
    }
    if bytes.starts_with(&[0xEF, 0xBB, 0xBF]) {
        return String::from_utf8_lossy(&bytes[3..]).into_owned();
    }
    decode_pdf_doc_encoding(bytes)
}

fn decode_utf16be(bytes: &[u8]) -> String {
    let units: Vec<u16> = bytes
        .as_chunks::<2>()
        .0
        .iter()
        .map(|&c| u16::from_be_bytes(c))
        .collect();
    String::from_utf16_lossy(&units)
}

fn decode_utf16le(bytes: &[u8]) -> String {
    let units: Vec<u16> = bytes
        .as_chunks::<2>()
        .0
        .iter()
        .map(|&c| u16::from_le_bytes(c))
        .collect();
    String::from_utf16_lossy(&units)
}

fn decode_pdf_doc_encoding(bytes: &[u8]) -> String {
    bytes.iter().map(|&b| pdf_doc_encoding_char(b)).collect()
}

fn pdf_doc_encoding_char(b: u8) -> char {
    match b {
        0x80 => '\u{2022}', // bullet
        0x81 => '\u{2020}', // dagger
        0x82 => '\u{2021}', // double dagger
        0x83 => '\u{2026}', // ellipsis
        0x84 => '\u{2014}', // em dash
        0x85 => '\u{2013}', // en dash
        0x86 => '\u{0192}', // florin
        0x87 => '\u{2044}', // fraction slash
        0x88 => '\u{2039}',
        0x89 => '\u{203A}',
        0x8A => '\u{2212}', // minus
        0x8B => '\u{2030}', // per mille
        0x8C => '\u{201E}',
        0x8D => '\u{201C}',
        0x8E => '\u{201D}',
        0x8F => '\u{2018}',
        0x90 => '\u{2019}',
        0x91 => '\u{201A}',
        0x92 => '\u{2122}', // trademark
        0x93 => '\u{FB01}', // fi
        0x94 => '\u{FB02}', // fl
        0x95 => '\u{0141}',
        0x96 => '\u{0152}',
        0x97 => '\u{0160}',
        0x98 => '\u{0178}',
        0x99 => '\u{017D}',
        0x9A => '\u{0131}',
        0x9B => '\u{0142}',
        0x9C => '\u{0153}',
        0x9D => '\u{0161}',
        0x9E => '\u{017E}',
        0xA0 => '\u{20AC}', // Euro
        _ => b as char,
    }
}

fn glyph_name_to_str(name: &str) -> Option<&'static str> {
    match name {
        "space" => Some(" "),
        "exclam" => Some("!"),
        "quotedbl" => Some("\""),
        "numbersign" => Some("#"),
        "dollar" => Some("$"),
        "percent" => Some("%"),
        "ampersand" => Some("&"),
        "quotesingle" => Some("'"),
        "parenleft" => Some("("),
        "parenright" => Some(")"),
        "asterisk" => Some("*"),
        "plus" => Some("+"),
        "comma" => Some(","),
        "hyphen" | "minus" => Some("-"),
        "period" => Some("."),
        "slash" => Some("/"),
        "colon" => Some(":"),
        "semicolon" => Some(";"),
        "less" => Some("<"),
        "equal" => Some("="),
        "greater" => Some(">"),
        "question" => Some("?"),
        "at" => Some("@"),
        "bracketleft" => Some("["),
        "backslash" => Some("\\"),
        "bracketright" => Some("]"),
        "underscore" => Some("_"),
        "endash" => Some("\u{2013}"),
        "emdash" => Some("\u{2014}"),
        "quoteleft" => Some("\u{2018}"),
        "quoteright" => Some("\u{2019}"),
        "quotedblleft" => Some("\u{201C}"),
        "quotedblright" => Some("\u{201D}"),
        "bullet" => Some("\u{2022}"),
        "ellipsis" => Some("\u{2026}"),
        "fi" => Some("fi"),
        "fl" => Some("fl"),
        _ => None,
    }
}

// ---------------------------------------------------------------------------
// Stream decompression (bounded against zip bombs)
// ---------------------------------------------------------------------------

fn decompress_flate(data: &[u8], max_out: usize) -> Result<Vec<u8>, PdfError> {
    let limit = (max_out as u64).saturating_add(1);
    let mut buf = Vec::new();
    let zlib_res = ZlibDecoder::new(data).take(limit).read_to_end(&mut buf);
    if zlib_res.is_ok() {
        if buf.len() > max_out {
            return Err(PdfError::TooLarge {
                size: buf.len(),
                max_bytes: max_out,
            });
        }
        return Ok(buf);
    }
    // Fallback to raw deflate if zlib header is absent
    buf.clear();
    let deflate_res = DeflateDecoder::new(data).take(limit).read_to_end(&mut buf);
    match deflate_res {
        Ok(_) => {
            if buf.len() > max_out {
                return Err(PdfError::TooLarge {
                    size: buf.len(),
                    max_bytes: max_out,
                });
            }
            Ok(buf)
        }
        Err(err) => Err(PdfError::Invalid(format!("FlateDecode failed: {err}"))),
    }
}

fn decode_ascii_hex(data: &[u8]) -> Vec<u8> {
    let mut nibbles = Vec::new();
    for &b in data {
        if b == b'>' {
            break;
        }
        if let Some(v) = hex_val(b) {
            nibbles.push(v);
        }
    }
    let mut out = Vec::with_capacity(nibbles.len().div_ceil(2));
    let mut i = 0;
    while i < nibbles.len() {
        let hi = nibbles[i];
        let lo = if i + 1 < nibbles.len() {
            nibbles[i + 1]
        } else {
            0
        };
        out.push((hi << 4) | lo);
        i += 2;
    }
    out
}

// ---------------------------------------------------------------------------
// Content stream tokenizer
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
enum ContentToken {
    Name(String),
    Str(Vec<u8>),
    Num(f64),
    Array(Vec<ContentToken>),
    Op(String),
}

impl ContentToken {
    fn as_f64(&self) -> Option<f64> {
        match self {
            ContentToken::Num(n) => Some(*n),
            _ => None,
        }
    }
}

fn tokenize_content_stream(bytes: &[u8]) -> Vec<ContentToken> {
    let mut tokens = Vec::new();
    let mut pos = 0usize;
    while pos < bytes.len() {
        skip_ws_and_comments(bytes, &mut pos);
        if pos >= bytes.len() {
            break;
        }
        if let Some(tok) = parse_content_token(bytes, &mut pos, 0) {
            tokens.push(tok);
        } else {
            pos += 1;
        }
    }
    tokens
}

fn parse_content_token(bytes: &[u8], pos: &mut usize, depth: usize) -> Option<ContentToken> {
    if depth > 16 || *pos >= bytes.len() {
        return None;
    }
    skip_ws_and_comments(bytes, pos);
    if *pos >= bytes.len() {
        return None;
    }
    match bytes[*pos] {
        b'(' => Some(ContentToken::Str(parse_literal_string(bytes, pos))),
        b'<' => {
            if bytes[*pos..].starts_with(b"<<") {
                // Inline dictionary (e.g. BDC properties): skip cleanly.
                let _ = parse_dict(bytes, pos, depth + 1);
                None
            } else {
                Some(ContentToken::Str(parse_hex_string(bytes, pos)))
            }
        }
        b'/' => Some(ContentToken::Name(parse_name(bytes, pos))),
        b'[' => {
            *pos += 1;
            let mut items = Vec::new();
            while *pos < bytes.len() {
                skip_ws_and_comments(bytes, pos);
                if *pos >= bytes.len() || bytes[*pos] == b']' {
                    if *pos < bytes.len() {
                        *pos += 1;
                    }
                    break;
                }
                if let Some(item) = parse_content_token(bytes, pos, depth + 1) {
                    items.push(item);
                } else {
                    *pos += 1;
                }
            }
            Some(ContentToken::Array(items))
        }
        b'0'..=b'9' | b'+' | b'-' | b'.' => {
            let start = *pos;
            while *pos < bytes.len() && !is_delimiter_or_ws(bytes[*pos]) {
                *pos += 1;
            }
            let s = std::str::from_utf8(&bytes[start..*pos]).ok()?;
            if let Ok(n) = s.parse::<f64>() {
                Some(ContentToken::Num(n))
            } else {
                Some(ContentToken::Op(s.to_owned()))
            }
        }
        b'\'' | b'"' => {
            let op = (bytes[*pos] as char).to_string();
            *pos += 1;
            Some(ContentToken::Op(op))
        }
        _ => {
            let start = *pos;
            while *pos < bytes.len() && !is_delimiter_or_ws(bytes[*pos]) {
                *pos += 1;
            }
            if *pos == start {
                *pos += 1;
                return None;
            }
            let op = String::from_utf8_lossy(&bytes[start..*pos]).into_owned();
            // Inline image (`BI ... ID ... EI`): skip binary image payload safely
            if op == "ID" {
                skip_inline_image(bytes, pos);
            }
            Some(ContentToken::Op(op))
        }
    }
}

fn skip_inline_image(bytes: &[u8], pos: &mut usize) {
    while *pos + 2 <= bytes.len() {
        if bytes[*pos..].starts_with(b"EI")
            && (*pos == 0 || bytes[*pos - 1].is_ascii_whitespace())
            && is_boundary(bytes.get(*pos + 2).copied())
        {
            *pos += 2;
            return;
        }
        *pos += 1;
    }
    *pos = bytes.len();
}

// ---------------------------------------------------------------------------
// Low-level PDF object parser
// ---------------------------------------------------------------------------

fn is_ws(b: u8) -> bool {
    matches!(b, 0x00 | b'\t' | b'\n' | 0x0C | b'\r' | b' ')
}

fn is_delimiter(b: u8) -> bool {
    matches!(
        b,
        b'(' | b')' | b'<' | b'>' | b'[' | b']' | b'{' | b'}' | b'/' | b'%'
    )
}

fn is_delimiter_or_ws(b: u8) -> bool {
    is_ws(b) || is_delimiter(b)
}

fn is_boundary(b: Option<u8>) -> bool {
    match b {
        None => true,
        Some(ch) => is_delimiter_or_ws(ch),
    }
}

fn skip_ws_and_comments(bytes: &[u8], pos: &mut usize) {
    while *pos < bytes.len() {
        let b = bytes[*pos];
        if is_ws(b) {
            *pos += 1;
        } else if b == b'%' {
            while *pos < bytes.len() && bytes[*pos] != b'\n' && bytes[*pos] != b'\r' {
                *pos += 1;
            }
        } else {
            break;
        }
    }
}

fn advance_token_or_line(bytes: &[u8], pos: &mut usize) {
    if *pos < bytes.len() {
        if is_delimiter(bytes[*pos]) {
            *pos += 1;
        } else {
            while *pos < bytes.len() && !is_delimiter_or_ws(bytes[*pos]) {
                *pos += 1;
            }
        }
    }
}

fn read_int(bytes: &[u8], pos: &mut usize) -> Option<i64> {
    let start = *pos;
    if *pos < bytes.len() && matches!(bytes[*pos], b'+' | b'-') {
        *pos += 1;
    }
    let digits_start = *pos;
    while *pos < bytes.len() && bytes[*pos].is_ascii_digit() {
        *pos += 1;
    }
    if *pos == digits_start || !is_boundary(bytes.get(*pos).copied()) {
        *pos = start;
        return None;
    }
    std::str::from_utf8(&bytes[start..*pos]).ok()?.parse().ok()
}

fn try_parse_obj_header(bytes: &[u8], pos: &mut usize) -> Option<(u32, u16)> {
    let saved = *pos;
    let obj_num = read_int(bytes, pos)?;
    if obj_num < 0 {
        *pos = saved;
        return None;
    }
    skip_ws_and_comments(bytes, pos);
    let gen_num = read_int(bytes, pos)?;
    if gen_num < 0 || gen_num > u16::MAX as i64 {
        *pos = saved;
        return None;
    }
    skip_ws_and_comments(bytes, pos);
    if bytes[*pos..].starts_with(b"obj") && is_boundary(bytes.get(*pos + 3).copied()) {
        *pos += 3;
        return Some((obj_num as u32, gen_num as u16));
    }
    *pos = saved;
    None
}

fn parse_object(bytes: &[u8], pos: &mut usize, depth: usize) -> Option<Obj> {
    if depth > MAX_RESOLVE_DEPTH {
        return None;
    }
    skip_ws_and_comments(bytes, pos);
    if *pos >= bytes.len() {
        return None;
    }
    match bytes[*pos] {
        b'<' => {
            if bytes[*pos..].starts_with(b"<<") {
                let dict = parse_dict(bytes, pos, depth + 1)?;
                // Check if followed by `stream`
                let saved = *pos;
                skip_ws_and_comments(bytes, pos);
                if bytes[*pos..].starts_with(b"stream")
                    && matches!(bytes.get(*pos + 6), Some(b'\r' | b'\n'))
                {
                    *pos += 6;
                    if bytes.get(*pos) == Some(&b'\r') && bytes.get(*pos + 1) == Some(&b'\n') {
                        *pos += 2;
                    } else if matches!(bytes.get(*pos), Some(b'\r' | b'\n')) {
                        *pos += 1;
                    }
                    let data = read_stream_data(bytes, pos, &dict);
                    return Some(Obj::Stream { dict, data });
                }
                *pos = saved;
                Some(Obj::Dict(dict))
            } else {
                Some(Obj::Str(parse_hex_string(bytes, pos)))
            }
        }
        b'(' => Some(Obj::Str(parse_literal_string(bytes, pos))),
        b'/' => Some(Obj::Name(parse_name(bytes, pos))),
        b'[' => {
            *pos += 1;
            let mut arr = Vec::new();
            while *pos < bytes.len() {
                skip_ws_and_comments(bytes, pos);
                if *pos >= bytes.len() || bytes[*pos] == b']' {
                    if *pos < bytes.len() {
                        *pos += 1;
                    }
                    break;
                }
                if let Some(item) = parse_object(bytes, pos, depth + 1) {
                    arr.push(item);
                } else {
                    *pos += 1;
                }
            }
            Some(Obj::Array(arr))
        }
        b'0'..=b'9' | b'+' | b'-' | b'.' => {
            let start = *pos;
            while *pos < bytes.len() && !is_delimiter_or_ws(bytes[*pos]) {
                *pos += 1;
            }
            let token = std::str::from_utf8(&bytes[start..*pos]).ok()?;
            if let Ok(int_val) = token.parse::<i64>() {
                // Check if this is an indirect reference `<num> <gen> R`
                if int_val >= 0 {
                    let after_first = *pos;
                    skip_ws_and_comments(bytes, pos);
                    if let Some(gen_val) = read_int(bytes, pos) {
                        if gen_val >= 0 && gen_val <= u16::MAX as i64 {
                            skip_ws_and_comments(bytes, pos);
                            if bytes.get(*pos) == Some(&b'R')
                                && is_boundary(bytes.get(*pos + 1).copied())
                            {
                                *pos += 1;
                                return Some(Obj::Ref(int_val as u32));
                            }
                        }
                    }
                    *pos = after_first;
                }
                Some(Obj::Int(int_val))
            } else if token.parse::<f64>().is_ok() {
                Some(Obj::Real)
            } else {
                None
            }
        }
        _ => {
            let start = *pos;
            while *pos < bytes.len() && !is_delimiter_or_ws(bytes[*pos]) {
                *pos += 1;
            }
            match &bytes[start..*pos] {
                b"true" | b"false" => Some(Obj::Bool),
                b"null" => Some(Obj::Null),
                _ => None,
            }
        }
    }
}

fn parse_dict(bytes: &[u8], pos: &mut usize, depth: usize) -> Option<BTreeMap<String, Obj>> {
    if !bytes[*pos..].starts_with(b"<<") {
        return None;
    }
    *pos += 2;
    let mut dict = BTreeMap::new();
    while *pos < bytes.len() {
        skip_ws_and_comments(bytes, pos);
        if *pos >= bytes.len() {
            break;
        }
        if bytes[*pos..].starts_with(b">>") {
            *pos += 2;
            return Some(dict);
        }
        if bytes[*pos] != b'/' {
            advance_token_or_line(bytes, pos);
            continue;
        }
        let key = parse_name(bytes, pos);
        if let Some(val) = parse_object(bytes, pos, depth + 1) {
            dict.insert(key, val);
        }
    }
    Some(dict)
}

fn read_stream_data(bytes: &[u8], pos: &mut usize, dict: &BTreeMap<String, Obj>) -> Vec<u8> {
    let start = *pos;
    // Use direct integer `/Length` when valid and followed by `endstream`.
    if let Some(length) = dict.get("Length").and_then(Obj::as_int) {
        if length >= 0 {
            let end = start.saturating_add(length as usize);
            if end <= bytes.len() {
                let mut probe = end;
                while probe < bytes.len() && matches!(bytes[probe], b'\r' | b'\n' | b' ') {
                    probe += 1;
                }
                if bytes[probe..].starts_with(b"endstream") {
                    *pos = probe + 9;
                    return bytes[start..end].to_vec();
                }
            }
        }
    }
    // Fallback: scan for `endstream`.
    if let Some(rel) = find_subslice(&bytes[start..], b"endstream") {
        let mut end = start + rel;
        if end > start && bytes[end - 1] == b'\n' {
            end -= 1;
            if end > start && bytes[end - 1] == b'\r' {
                end -= 1;
            }
        } else if end > start && bytes[end - 1] == b'\r' {
            end -= 1;
        }
        *pos = start + rel + 9;
        return bytes[start..end].to_vec();
    }
    *pos = bytes.len();
    bytes[start..].to_vec()
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

fn parse_name(bytes: &[u8], pos: &mut usize) -> String {
    if *pos < bytes.len() && bytes[*pos] == b'/' {
        *pos += 1;
    }
    let mut out = Vec::new();
    while *pos < bytes.len() && !is_delimiter_or_ws(bytes[*pos]) {
        if bytes[*pos] == b'#' && *pos + 2 < bytes.len() {
            if let (Some(hi), Some(lo)) = (hex_val(bytes[*pos + 1]), hex_val(bytes[*pos + 2])) {
                out.push((hi << 4) | lo);
                *pos += 3;
                continue;
            }
        }
        out.push(bytes[*pos]);
        *pos += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn parse_literal_string(bytes: &[u8], pos: &mut usize) -> Vec<u8> {
    if *pos < bytes.len() && bytes[*pos] == b'(' {
        *pos += 1;
    }
    let mut out = Vec::new();
    let mut depth = 1usize;
    while *pos < bytes.len() && depth > 0 {
        let b = bytes[*pos];
        *pos += 1;
        match b {
            b'\\' => {
                if *pos >= bytes.len() {
                    break;
                }
                let esc = bytes[*pos];
                *pos += 1;
                match esc {
                    b'n' => out.push(b'\n'),
                    b'r' => out.push(b'\r'),
                    b't' => out.push(b'\t'),
                    b'b' => out.push(0x08),
                    b'f' => out.push(0x0C),
                    b'(' => out.push(b'('),
                    b')' => out.push(b')'),
                    b'\\' => out.push(b'\\'),
                    b'\r' => {
                        if bytes.get(*pos) == Some(&b'\n') {
                            *pos += 1;
                        }
                    }
                    b'\n' => {}
                    b'0'..=b'7' => {
                        let mut val = (esc - b'0') as u16;
                        for _ in 0..2 {
                            if let Some(&d) = bytes.get(*pos) {
                                if (b'0'..=b'7').contains(&d) {
                                    val = val * 8 + (d - b'0') as u16;
                                    *pos += 1;
                                } else {
                                    break;
                                }
                            }
                        }
                        out.push((val & 0xFF) as u8);
                    }
                    other => out.push(other),
                }
            }
            b'(' => {
                depth += 1;
                out.push(b'(');
            }
            b')' => {
                depth -= 1;
                if depth > 0 {
                    out.push(b')');
                }
            }
            b'\r' => {
                // PDF spec §7.3.4.2: CR or CRLF in literal string normalizes to LF.
                if bytes.get(*pos) == Some(&b'\n') {
                    *pos += 1;
                }
                out.push(b'\n');
            }
            other => out.push(other),
        }
    }
    out
}

fn parse_hex_string(bytes: &[u8], pos: &mut usize) -> Vec<u8> {
    if *pos < bytes.len() && bytes[*pos] == b'<' {
        *pos += 1;
    }
    let mut nibbles = Vec::new();
    while *pos < bytes.len() {
        let b = bytes[*pos];
        *pos += 1;
        if b == b'>' {
            break;
        }
        if let Some(v) = hex_val(b) {
            nibbles.push(v);
        }
    }
    let mut out = Vec::with_capacity(nibbles.len().div_ceil(2));
    let mut i = 0;
    while i < nibbles.len() {
        let hi = nibbles[i];
        let lo = if i + 1 < nibbles.len() {
            nibbles[i + 1]
        } else {
            0
        };
        out.push((hi << 4) | lo);
        i += 2;
    }
    out
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::write::ZlibEncoder;
    use flate2::Compression;
    use std::io::Write;

    fn flate_compress(data: &[u8]) -> Vec<u8> {
        let mut enc = ZlibEncoder::new(Vec::new(), Compression::default());
        enc.write_all(data).unwrap();
        enc.finish().unwrap()
    }

    fn utf16be_hex(s: &str) -> String {
        let mut hex = String::from("FEFF");
        for unit in s.encode_utf16() {
            hex.push_str(&format!("{unit:04X}"));
        }
        hex
    }

    fn build_pdf(objects: &[(u32, Vec<u8>)], trailer_entries: &str) -> Vec<u8> {
        let mut out = b"%PDF-1.4\n%\xE2\xE3\xCF\xD3\n".to_vec();
        let mut offsets = BTreeMap::new();
        for (id, body) in objects {
            offsets.insert(*id, out.len());
            out.extend_from_slice(format!("{id} 0 obj\n").as_bytes());
            out.extend_from_slice(body);
            out.extend_from_slice(b"\nendobj\n");
        }
        let max_id = objects.iter().map(|(id, _)| *id).max().unwrap_or(0);
        let xref_pos = out.len();
        out.extend_from_slice(format!("xref\n0 {}\n0000000000 65535 f \n", max_id + 1).as_bytes());
        for id in 1..=max_id {
            let off = offsets.get(&id).copied().unwrap_or(0);
            out.extend_from_slice(format!("{off:010} 00000 n \n").as_bytes());
        }
        out.extend_from_slice(
            format!(
                "trailer\n<< /Size {} {trailer_entries} >>\nstartxref\n{xref_pos}\n%%EOF\n",
                max_id + 1
            )
            .as_bytes(),
        );
        out
    }

    fn stream_obj(dict_extra: &str, data: &[u8]) -> Vec<u8> {
        let mut out = format!("<< /Length {} {dict_extra} >>\nstream\n", data.len()).into_bytes();
        out.extend_from_slice(data);
        out.extend_from_slice(b"\nendstream");
        out
    }

    #[test]
    fn extracts_english_flate_pdf_text_and_metadata() {
        let p1 = flate_compress(b"BT /F1 12 Tf 72 720 Td (Hello RustScrapling PDF!) Tj ET");
        let p2 = flate_compress(b"BT /F1 12 Tf 72 720 Td [(Second) -250 (Page) -250 (Body)] TJ ET");
        let pdf = build_pdf(
            &[
                (1, b"<< /Type /Catalog /Pages 2 0 R >>".to_vec()),
                (2, b"<< /Type /Pages /Kids [3 0 R 4 0 R] /Count 2 >>".to_vec()),
                (
                    3,
                    b"<< /Type /Page /Parent 2 0 R /Resources << /Font << /F1 5 0 R >> >> /Contents 6 0 R >>"
                        .to_vec(),
                ),
                (
                    4,
                    b"<< /Type /Page /Parent 2 0 R /Resources << /Font << /F1 5 0 R >> >> /Contents 7 0 R >>"
                        .to_vec(),
                ),
                (
                    5,
                    b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_vec(),
                ),
                (6, stream_obj("/Filter /FlateDecode", &p1)),
                (7, stream_obj("/Filter /FlateDecode", &p2)),
                (
                    8,
                    b"<< /Title (Annual Report 2026) /Author (Jane Doe) >>".to_vec(),
                ),
            ],
            "/Root 1 0 R /Info 8 0 R",
        );

        assert!(is_pdf(Some("application/pdf"), &pdf));
        assert!(is_pdf(Some("application/octet-stream"), &pdf));

        let extracted = extract_pdf(&pdf, PdfExtractOptions::default()).unwrap();
        assert_eq!(
            extracted.metadata.title.as_deref(),
            Some("Annual Report 2026")
        );
        assert_eq!(extracted.metadata.author.as_deref(), Some("Jane Doe"));
        assert_eq!(extracted.metadata.page_count, 2);
        assert!(extracted.text.contains("Hello RustScrapling PDF!"));
        assert!(extracted.text.contains("Second Page Body"));
        assert!(extracted.markdown.starts_with("# Annual Report 2026\n\n"));
    }

    #[test]
    fn tokenize_cmap_skips_dictionary_close_and_terminates() {
        let cmap = "/CIDSystemInfo << /Registry (Adobe) /Ordering (UCS) /Supplement 0 >> def\n\
1 beginbfchar\n<0001> <0041>\nendbfchar\n>";
        let tokens = tokenize_cmap(cmap);
        assert!(tokens.len() < 32, "{tokens:?}");
        assert!(tokens.iter().all(|t| !t.is_empty()));
        assert_eq!(
            ToUnicodeCMap::parse(cmap.as_bytes()).decode(&[0x00, 0x01]),
            "A"
        );
    }

    #[test]
    fn extracts_japanese_utf16be_metadata_and_tounicode_cmap_text() {
        let cmap = b"\
/CIDInit /ProcSet findresource begin
12 dict begin
begincmap
1 begincodespacerange
<0001> <00FF>
endcodespacerange
3 beginbfchar
<0001> <65E5>
<0002> <672C>
<0003> <8A9E>
endbfchar
1 beginbfrange
<0010> <0012> <3042>
endbfrange
endcmap
end
end
";
        let content = b"BT /F1 12 Tf 72 720 Td <000100020003> Tj T* <001000110012> Tj ET";
        let title_hex = utf16be_hex("日本語レポート");
        let author_hex = utf16be_hex("山田太郎");
        let info = format!("<< /Title <{title_hex}> /Author <{author_hex}> >>").into_bytes();

        let pdf = build_pdf(
            &[
                (1, b"<< /Type /Catalog /Pages 2 0 R >>".to_vec()),
                (2, b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec()),
                (
                    3,
                    b"<< /Type /Page /Parent 2 0 R /Resources << /Font << /F1 4 0 R >> >> /Contents 6 0 R >>"
                        .to_vec(),
                ),
                (
                    4,
                    b"<< /Type /Font /Subtype /Type0 /Encoding /Identity-H /ToUnicode 5 0 R >>"
                        .to_vec(),
                ),
                (5, stream_obj("/Filter /FlateDecode", &flate_compress(cmap))),
                (6, stream_obj("", content)),
                (7, info),
            ],
            "/Root 1 0 R /Info 7 0 R",
        );

        let extracted = extract_pdf(&pdf, PdfExtractOptions::default()).unwrap();
        assert_eq!(extracted.metadata.title.as_deref(), Some("日本語レポート"));
        assert_eq!(extracted.metadata.author.as_deref(), Some("山田太郎"));
        assert_eq!(extracted.metadata.page_count, 1);
        assert!(extracted.text.contains("日本語"), "got: {}", extracted.text);
        // 0x3042 = あ, 0x3043 = ぃ, 0x3044 = い
        assert!(extracted.text.contains("あぃい"), "got: {}", extracted.text);
    }

    #[test]
    fn returns_typed_error_for_encrypted_pdf() {
        let pdf = build_pdf(
            &[
                (1, b"<< /Type /Catalog /Pages 2 0 R >>".to_vec()),
                (2, b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec()),
                (3, b"<< /Type /Page /Parent 2 0 R >>".to_vec()),
                (
                    4,
                    b"<< /Filter /Standard /V 2 /R 3 /O <AABB> /U <CCDD> /P -4 >>".to_vec(),
                ),
            ],
            "/Root 1 0 R /Encrypt 4 0 R",
        );

        let err = extract_pdf(&pdf, PdfExtractOptions::default()).unwrap_err();
        assert_eq!(err, PdfError::Encrypted);
    }

    #[test]
    fn returns_typed_error_for_image_only_pdf() {
        let content = b"q 612 0 0 792 0 0 cm /Im0 Do Q";
        let pdf = build_pdf(
            &[
                (1, b"<< /Type /Catalog /Pages 2 0 R >>".to_vec()),
                (2, b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec()),
                (
                    3,
                    b"<< /Type /Page /Parent 2 0 R /Resources << /XObject << /Im0 4 0 R >> >> /Contents 5 0 R >>"
                        .to_vec(),
                ),
                (
                    4,
                    stream_obj(
                        "/Type /XObject /Subtype /Image /Width 1 /Height 1 /BitsPerComponent 8 /ColorSpace /DeviceRGB",
                        &[255, 0, 0],
                    ),
                ),
                (5, stream_obj("", content)),
            ],
            "/Root 1 0 R",
        );

        let err = extract_pdf(&pdf, PdfExtractOptions::default()).unwrap_err();
        assert_eq!(err, PdfError::ImageOnly { page_count: 1 });
    }

    #[test]
    fn enforces_pdf_size_cap() {
        let mut pdf = b"%PDF-1.4\n".to_vec();
        pdf.resize(2048, b' ');
        let err = extract_pdf(
            &pdf,
            PdfExtractOptions {
                max_bytes: 1024,
                ..Default::default()
            },
        )
        .unwrap_err();
        assert_eq!(
            err,
            PdfError::TooLarge {
                size: 2048,
                max_bytes: 1024,
            }
        );
    }
}
