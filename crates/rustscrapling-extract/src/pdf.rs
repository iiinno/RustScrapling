//! Pure-Rust lightweight PDF text and metadata extractor.
//!
//! Parses PDF objects, decompresses `FlateDecode` streams under strict memory
//! caps, decrypts documents that open with the empty user password, resolves
//! `/ToUnicode` CMaps and UTF-16BE / PDFDocEncoding strings (covering both
//! English and Japanese PDFs), and returns typed errors for password-protected,
//! image-only, oversized, or malformed PDFs.

mod crypt;

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fmt;
use std::io::Read;
use std::rc::Rc;

use flate2::read::{DeflateDecoder, ZlibDecoder};
use serde::Serialize;

use crate::tables::{
    build_extracted_table, collapse_whitespace, infer_cell_type, split_inferred_headers,
    ColumnType, TableExtractionResult, TableKind,
};
use crate::{build_stats, rank, ExtractOptions, ExtractedPage, Metadata};

/// Default upper bound on raw PDF payload size (32 MiB).
pub const DEFAULT_MAX_PDF_BYTES: usize = 32 * 1024 * 1024;
/// Default upper bound on total decompressed stream bytes across a PDF (16 MiB).
pub const DEFAULT_MAX_DECOMPRESSED_BYTES: usize = 16 * 1024 * 1024;
/// Default maximum number of pages processed from a single PDF.
pub const DEFAULT_MAX_PAGES: usize = 2000;

const MAX_RESOLVE_DEPTH: usize = 32;
/// Upper bound on what a small PDF can multiply into memory: ToUnicode
/// entries (a `bfrange` repeats one destination up to 65,536 times) and text
/// copied out of nested form XObjects.
const MAX_EXPANSION_BYTES: usize = 64 * 1024 * 1024;
/// Charged per stored CMap entry or font, on top of its string bytes, for the
/// map slot and `String` header.
const ENTRY_OVERHEAD_BYTES: usize = 32;
/// Content-stream operators take at most 6 operands; anything beyond this is
/// junk that would otherwise accumulate until the next operator.
const MAX_OPERANDS: usize = 16;
const MAX_ARRAY_ITEMS: usize = 65_536;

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

    let doc = PdfDoc::parse(bytes, options)?;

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
        structured: None,
    })
}

/// Extract structured tables from a PDF byte slice using text coordinates,
/// column alignment clustering, and cross-page repeating-header merging (#289).
///
/// Reuses the same memory caps and empty-password R2-R6 decryption pipeline as
/// [`extract_pdf`].
pub fn extract_tables_from_pdf(
    bytes: &[u8],
    options: PdfExtractOptions,
) -> Result<TableExtractionResult, PdfError> {
    if bytes.len() > options.max_bytes {
        return Err(PdfError::TooLarge {
            size: bytes.len(),
            max_bytes: options.max_bytes,
        });
    }
    if !has_pdf_magic(bytes) {
        return Err(PdfError::Invalid("missing %PDF- header".into()));
    }

    let doc = PdfDoc::parse(bytes, options)?;
    let page_entries = doc.collect_pages(options.max_pages);
    let page_count = if !page_entries.is_empty() {
        page_entries.len()
    } else {
        doc.pages_tree_count().unwrap_or(0)
    };
    if page_count == 0 {
        return Err(PdfError::Invalid("no pages found in PDF".into()));
    }

    let mut raw_tables: Vec<RawPdfTable> = Vec::new();
    let mut any_text = false;
    for (idx, entry) in page_entries.iter().enumerate() {
        let page_num = idx + 1;
        let spans = doc.extract_page_spans(entry)?;
        if !spans.is_empty() {
            any_text = true;
        }
        raw_tables.extend(detect_page_tables(&spans, page_num));
    }

    if !any_text {
        return Err(PdfError::ImageOnly { page_count });
    }

    let merged = merge_multipage_pdf_tables(raw_tables);
    let extracted = merged
        .into_iter()
        .enumerate()
        .map(|(i, raw)| {
            let num_cols = raw.rows.iter().map(Vec::len).max().unwrap_or(0);
            let (headers, data_rows) = split_pdf_headers(raw.rows, num_cols);
            let page_end = (raw.page_end > raw.page_start).then_some(raw.page_end);
            build_extracted_table(
                i + 1,
                TableKind::PdfTable,
                raw.heading,
                None,
                None,
                Some(raw.page_start),
                page_end,
                headers,
                data_rows,
            )
        })
        .collect();

    Ok(TableExtractionResult::from_tables(extracted))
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
    Bool(bool),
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
    /// The nearest `/Pages` ancestor holding `/Resources`, referenced rather
    /// than copied so a large shared dictionary is not cloned per page.
    resources_owner: Option<u32>,
}

type FontMap = HashMap<String, Rc<FontDecoder>>;

#[derive(Default)]
struct Resources {
    fonts: FontMap,
    forms: HashMap<String, u32>,
}

/// Fonts visible to a content stream: its own, then those of the page or
/// form that invoked it.
struct FontScope<'a> {
    fonts: &'a FontMap,
    parent: Option<&'a FontScope<'a>>,
}

impl<'a> FontScope<'a> {
    fn get(&self, name: &str) -> Option<&'a FontDecoder> {
        match self.fonts.get(name) {
            Some(font) => Some(font),
            None => self.parent?.get(name),
        }
    }
}

/// A `/Resources` dictionary is identified by its object number when it is a
/// reference, else by the page or form object that holds it inline.
#[derive(Clone, Copy, Hash, PartialEq, Eq)]
enum ResourcesKey {
    Ref(u32),
    InlineIn(u32),
}

struct PdfDoc {
    objects: BTreeMap<u32, Obj>,
    /// Generation numbers, which key the decryption of revision 2–4 files.
    generations: HashMap<u32, u16>,
    trailers: Vec<BTreeMap<String, Obj>>,
    max_decompressed_bytes: usize,
    decompressed_used: Cell<usize>,
    expansion_used: Cell<usize>,
    fonts: RefCell<HashMap<u32, Rc<FontDecoder>>>,
    resources: RefCell<HashMap<ResourcesKey, Rc<Resources>>>,
}

/// How the strings and streams of an encrypted document are decrypted.
struct Decryption {
    file_key: Vec<u8>,
    revision: i64,
    strings: Option<crypt::Cipher>,
    streams: Option<crypt::Cipher>,
    encrypt_metadata: bool,
}

impl Decryption {
    fn decrypt_object(&self, obj: &mut Obj, num: u32, generation: u16) {
        let key = |cipher: Option<crypt::Cipher>| {
            cipher.map(|c| {
                let key = crypt::object_key(&self.file_key, self.revision, c, num, generation);
                (c, key)
            })
        };
        let keys = ObjectKeys {
            string: key(self.strings),
            stream: key(self.streams),
        };
        self.decrypt_value(obj, &keys, 0);
    }

    fn decrypt_value(&self, obj: &mut Obj, keys: &ObjectKeys, depth: usize) {
        if depth > MAX_RESOLVE_DEPTH {
            return;
        }
        match obj {
            Obj::Str(bytes) => {
                if let Some((cipher, key)) = &keys.string {
                    *bytes = crypt::decrypt(*cipher, key, bytes);
                }
            }
            Obj::Array(items) => {
                for item in items {
                    self.decrypt_value(item, keys, depth + 1);
                }
            }
            Obj::Dict(dict) => {
                for value in dict.values_mut() {
                    self.decrypt_value(value, keys, depth + 1);
                }
            }
            Obj::Stream { dict, data } => {
                let kind = dict.get("Type").and_then(Obj::as_name);
                // Cross-reference streams are never encrypted, unencrypted
                // metadata is allowed, and a stream naming its own `/Crypt`
                // filter (in practice `/Identity`) is left as stored.
                if kind == Some("XRef")
                    || (kind == Some("Metadata") && !self.encrypt_metadata)
                    || names_filter(dict, "Crypt")
                {
                    return;
                }
                for value in dict.values_mut() {
                    self.decrypt_value(value, keys, depth + 1);
                }
                if let Some((cipher, key)) = &keys.stream {
                    *data = crypt::decrypt(*cipher, key, data);
                }
            }
            _ => {}
        }
    }
}

struct ObjectKeys {
    string: Option<(crypt::Cipher, Vec<u8>)>,
    stream: Option<(crypt::Cipher, Vec<u8>)>,
}

fn names_filter(dict: &BTreeMap<String, Obj>, name: &str) -> bool {
    match dict.get("Filter") {
        Some(Obj::Name(filter)) => filter == name,
        Some(Obj::Array(filters)) => filters.iter().any(|f| f.as_name() == Some(name)),
        _ => false,
    }
}

impl PdfDoc {
    fn parse(bytes: &[u8], options: PdfExtractOptions) -> Result<Self, PdfError> {
        let mut doc = Self {
            objects: BTreeMap::new(),
            generations: HashMap::new(),
            trailers: Vec::new(),
            max_decompressed_bytes: options.max_decompressed_bytes,
            decompressed_used: Cell::new(0),
            expansion_used: Cell::new(0),
            fonts: RefCell::default(),
            resources: RefCell::default(),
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
                if let Some((obj_num, gen_num)) = try_parse_obj_header(bytes, &mut pos) {
                    skip_ws_and_comments(bytes, &mut pos);
                    if let Some(obj) = parse_object(bytes, &mut pos, 0) {
                        doc.objects.insert(obj_num, obj);
                        doc.generations.insert(obj_num, gen_num);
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

        // Objects inside object streams are not encrypted on their own, so
        // decrypt before unpacking them.
        doc.decrypt()?;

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
        let Some(Obj::Stream { dict, data }) = self.objects.get(&obj_num) else {
            return Ok(());
        };
        let n = dict.get("N").and_then(Obj::as_int).unwrap_or(0).max(0) as usize;
        let first = dict.get("First").and_then(Obj::as_int).unwrap_or(0).max(0) as usize;
        if n == 0 || n > 10_000 {
            return Ok(());
        }
        let decoded = self.decode_stream(dict, data)?;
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
        // Each object is parsed only up to where the next one starts. Parsing
        // from each listed offset to the end of the body would let N entries
        // that all point at one large array parse (and store) it N times.
        pairs.sort_by_key(|&(_, offset)| offset);
        pairs.dedup_by_key(|&mut (_, offset)| offset);
        let body = &decoded[first..];
        for (index, &(id, offset)) in pairs.iter().enumerate() {
            let end = pairs
                .get(index + 1)
                .map_or(body.len(), |&(_, next)| next)
                .min(body.len());
            if offset >= end || self.objects.contains_key(&id) {
                continue;
            }
            let mut p = 0usize;
            if let Some(obj) = parse_object(&body[offset..end], &mut p, 0) {
                self.objects.insert(id, obj);
            }
        }
        Ok(())
    }

    /// Decrypts every string and stream in place when the document opens with
    /// the empty user password (a file encrypted only to restrict editing or
    /// printing). Any other encryption is reported as [`PdfError::Encrypted`].
    fn decrypt(&mut self) -> Result<(), PdfError> {
        let Some((encrypt_obj, dict)) = self.encrypt_dict() else {
            return Ok(());
        };
        let decryption = self.decryption(&dict).ok_or(PdfError::Encrypted)?;
        let generations = std::mem::take(&mut self.generations);
        for (&num, obj) in &mut self.objects {
            if Some(num) == encrypt_obj {
                continue;
            }
            let generation = generations.get(&num).copied().unwrap_or(0);
            decryption.decrypt_object(obj, num, generation);
        }
        Ok(())
    }

    /// The `/Encrypt` dictionary and its object number, from the trailer (or
    /// cross-reference stream), else any dictionary that looks like a
    /// standard security handler.
    fn encrypt_dict(&self) -> Option<(Option<u32>, BTreeMap<String, Obj>)> {
        if let Some(entry) = self.trailer_entry("Encrypt") {
            if !matches!(entry, Obj::Null) {
                let dict = self
                    .resolve(entry, 0)
                    .and_then(Obj::as_dict)
                    .cloned()
                    .unwrap_or_default();
                return Some((entry.as_ref(), dict));
            }
        }
        self.objects.iter().find_map(|(&num, obj)| {
            let dict = obj.as_dict()?;
            (dict.get("Filter").and_then(Obj::as_name) == Some("Standard")
                && dict.contains_key("V")
                && dict.contains_key("R")
                && (dict.contains_key("O") || dict.contains_key("U")))
            .then(|| (Some(num), dict.clone()))
        })
    }

    fn decryption(&self, dict: &BTreeMap<String, Obj>) -> Option<Decryption> {
        if dict.get("Filter").and_then(Obj::as_name) != Some("Standard") {
            return None;
        }
        let entry = |key: &str| dict.get(key).and_then(|o| self.resolve(o, 0));
        let version = entry("V").and_then(Obj::as_int).unwrap_or(0);
        let revision = entry("R").and_then(Obj::as_int)?;
        let id0 = self
            .trailer_entry("ID")
            .and_then(|o| self.resolve(o, 0))
            .and_then(Obj::as_array)
            .and_then(|ids| ids.first())
            .and_then(|o| self.resolve(o, 0))
            .and_then(Obj::as_bytes)
            .unwrap_or_default();
        let default_bits = if version >= 4 { 128 } else { 40 };
        let handler = crypt::StandardHandler {
            revision,
            key_bits: entry("Length")
                .and_then(Obj::as_int)
                .unwrap_or(default_bits)
                .clamp(40, 256) as usize,
            owner: entry("O").and_then(Obj::as_bytes)?,
            user: entry("U").and_then(Obj::as_bytes)?,
            user_key: entry("UE").and_then(Obj::as_bytes),
            permissions: entry("P").and_then(Obj::as_int).unwrap_or(0),
            id0,
            encrypt_metadata: !matches!(entry("EncryptMetadata"), Some(Obj::Bool(false))),
        };
        let file_key = crypt::file_key(&handler)?;
        let (strings, streams) = match version {
            1 | 2 => (Some(crypt::Cipher::Rc4), Some(crypt::Cipher::Rc4)),
            4 | 5 => (
                self.crypt_filter(dict, "StrF")?,
                self.crypt_filter(dict, "StmF")?,
            ),
            _ => return None,
        };
        Some(Decryption {
            file_key,
            revision,
            strings,
            streams,
            encrypt_metadata: handler.encrypt_metadata,
        })
    }

    /// The cipher a `/StmF` or `/StrF` crypt filter names; `Some(None)` for
    /// `/Identity`, `None` for a method this reader cannot decrypt.
    fn crypt_filter(
        &self,
        dict: &BTreeMap<String, Obj>,
        key: &str,
    ) -> Option<Option<crypt::Cipher>> {
        let name = dict.get(key).and_then(Obj::as_name).unwrap_or("Identity");
        if name == "Identity" {
            return Some(None);
        }
        let method = dict
            .get("CF")
            .and_then(|o| self.resolve(o, 0))
            .and_then(Obj::as_dict)?
            .get(name)
            .and_then(|o| self.resolve(o, 0))
            .and_then(Obj::as_dict)?
            .get("CFM")
            .and_then(Obj::as_name)
            .unwrap_or("None");
        match method {
            "None" => Some(None),
            "V2" => Some(Some(crypt::Cipher::Rc4)),
            "AESV2" | "AESV3" => Some(Some(crypt::Cipher::Aes)),
            _ => None,
        }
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
                        resources_owner: None,
                    });
                }
            }
        }
        result
    }

    fn walk_pages_node(
        &self,
        obj_num: u32,
        resources_owner: Option<u32>,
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
        let node_resources = if dict.contains_key("Resources") {
            Some(obj_num)
        } else {
            resources_owner
        };
        match dict.get("Type").and_then(Obj::as_name) {
            Some("Page") => {
                out.push(PageEntry {
                    obj_num,
                    resources_owner: node_resources,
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
                                node_resources,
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

    fn decode_stream(&self, dict: &BTreeMap<String, Obj>, raw: &[u8]) -> Result<Vec<u8>, PdfError> {
        let filters: Vec<&str> = match dict.get("Filter").and_then(|f| self.resolve(f, 0)) {
            Some(Obj::Name(name)) => vec![name.as_str()],
            Some(Obj::Array(arr)) => arr
                .iter()
                .filter_map(|item| self.resolve(item, 0).and_then(Obj::as_name))
                .collect(),
            _ => Vec::new(),
        };

        // Every byte a filter produces is charged, also when the filter then
        // fails or a later one is unsupported, and an unfiltered stream is
        // charged its stored length. Otherwise a form XObject whose stream
        // inflates to just under the budget and then errors, or one listed
        // many times in `/Contents`, could be decoded again for every use.
        let mut data: Option<Vec<u8>> = None;
        for filter in filters {
            let input = data.as_deref().unwrap_or(raw);
            data = Some(match filter {
                "FlateDecode" | "Fl" => {
                    let (result, produced) = decompress_flate(input, self.decoded_remaining()?);
                    self.charge_decoded(produced)?;
                    result?
                }
                "ASCIIHexDecode" | "AHx" => {
                    let decoded = decode_ascii_hex(input);
                    self.charge_decoded(decoded.len())?;
                    decoded
                }
                // Unsupported stream filter (e.g. DCTDecode/JPXDecode for images):
                // return empty bytes so image streams don't fail text extraction.
                _ => return Ok(Vec::new()),
            });
        }
        match data {
            Some(decoded) => Ok(decoded),
            None => {
                self.charge_decoded(raw.len())?;
                Ok(raw.to_vec())
            }
        }
    }

    /// Records `bytes` of decoding work. The total is kept even when it passes
    /// the cap, so every later decode fails at once instead of redoing work.
    fn charge_decoded(&self, bytes: usize) -> Result<(), PdfError> {
        let used = self.decompressed_used.get().saturating_add(bytes);
        self.decompressed_used.set(used);
        if used > self.max_decompressed_bytes {
            return Err(PdfError::TooLarge {
                size: used,
                max_bytes: self.max_decompressed_bytes,
            });
        }
        Ok(())
    }

    fn decoded_remaining(&self) -> Result<usize, PdfError> {
        let used = self.decompressed_used.get();
        match self.max_decompressed_bytes.saturating_sub(used) {
            0 => Err(PdfError::TooLarge {
                size: used,
                max_bytes: self.max_decompressed_bytes,
            }),
            remaining => Ok(remaining),
        }
    }

    fn charge_expansion(&self, bytes: usize) -> Result<(), PdfError> {
        let used = self.expansion_used.get().saturating_add(bytes);
        if used > MAX_EXPANSION_BYTES {
            return Err(PdfError::TooLarge {
                size: used,
                max_bytes: MAX_EXPANSION_BYTES,
            });
        }
        self.expansion_used.set(used);
        Ok(())
    }

    fn push_text(&self, out: &mut String, text: &str) -> Result<(), PdfError> {
        self.charge_expansion(text.len())?;
        out.push_str(text);
        Ok(())
    }

    /// Decodes a shown string and appends it. A ToUnicode entry may map one
    /// code to a long string, so the decoder stops once the output would pass
    /// what is left of the budget instead of building it first.
    fn push_decoded(
        &self,
        out: &mut String,
        bytes: &[u8],
        font: Option<&FontDecoder>,
    ) -> Result<(), PdfError> {
        let remaining = MAX_EXPANSION_BYTES.saturating_sub(self.expansion_used.get());
        match decode_text_bytes(bytes, font, remaining) {
            Some(text) => self.push_text(out, &text),
            None => self.charge_expansion(remaining.saturating_add(1)),
        }
    }

    fn extract_page_text(&self, entry: &PageEntry) -> Result<String, PdfError> {
        let Some(page_dict) = self.objects.get(&entry.obj_num).and_then(Obj::as_dict) else {
            return Ok(String::new());
        };
        let owner = if page_dict.contains_key("Resources") {
            Some(entry.obj_num)
        } else {
            entry.resources_owner
        };
        let resources = self.resources_of(owner)?;

        let Some(contents) = page_dict.get("Contents") else {
            return Ok(String::new());
        };
        let entries: &[Obj] = match self.resolve(contents, 0) {
            Some(Obj::Array(arr)) => arr,
            Some(other) => std::slice::from_ref(other),
            None => &[],
        };

        let mut combined = Vec::new();
        for entry in entries {
            // One `/Contents` array can be shared by every page; charging each
            // entry (the separator below) keeps that from multiplying.
            self.charge_decoded(1)?;
            let Some(Obj::Stream { dict, data }) = self.resolve(entry, 0) else {
                continue;
            };
            let decoded = self.decode_stream(dict, data)?;
            if !combined.is_empty() {
                combined.push(b'\n');
            }
            combined.extend_from_slice(&decoded);
        }

        let scope = FontScope {
            fonts: &resources.fonts,
            parent: None,
        };
        self.interpret_content_stream(&combined, &scope, &resources.forms, 0)
    }

    /// Fonts and form XObjects of the `/Resources` held by `owner` (a page,
    /// `/Pages` node or form XObject), built once per distinct dictionary.
    fn resources_of(&self, owner: Option<u32>) -> Result<Rc<Resources>, PdfError> {
        let Some(owner) = owner else {
            return Ok(Rc::default());
        };
        let Some(res_obj) = self
            .objects
            .get(&owner)
            .and_then(Obj::as_dict)
            .and_then(|d| d.get("Resources"))
        else {
            return Ok(Rc::default());
        };
        let key = match res_obj {
            Obj::Ref(num) => ResourcesKey::Ref(*num),
            _ => ResourcesKey::InlineIn(owner),
        };
        if let Some(hit) = self.resources.borrow().get(&key) {
            return Ok(Rc::clone(hit));
        }
        let built = Rc::new(Resources {
            fonts: self.load_fonts(res_obj)?,
            forms: self.load_form_xobjects(res_obj)?,
        });
        self.resources.borrow_mut().insert(key, Rc::clone(&built));
        Ok(built)
    }

    fn load_fonts(&self, resources_obj: &Obj) -> Result<FontMap, PdfError> {
        let mut fonts = HashMap::new();
        let Some(font_dict) = self
            .resolve(resources_obj, 0)
            .and_then(Obj::as_dict)
            .and_then(|res| res.get("Font"))
            .and_then(|o| self.resolve(o, 0))
            .and_then(Obj::as_dict)
        else {
            return Ok(fonts);
        };

        for (font_name, font_ref) in font_dict {
            self.charge_expansion(font_name.len() + ENTRY_OVERHEAD_BYTES)?;
            let cached = font_ref
                .as_ref()
                .and_then(|num| self.fonts.borrow().get(&num).cloned());
            let decoder = match cached {
                Some(decoder) => decoder,
                None => {
                    let Some(fdict) = self.resolve(font_ref, 0).and_then(Obj::as_dict) else {
                        continue;
                    };
                    let decoder = Rc::new(self.build_font_decoder(fdict)?);
                    if let Some(num) = font_ref.as_ref() {
                        self.fonts.borrow_mut().insert(num, Rc::clone(&decoder));
                    }
                    decoder
                }
            };
            fonts.insert(font_name.clone(), decoder);
        }
        Ok(fonts)
    }

    fn build_font_decoder(&self, fdict: &BTreeMap<String, Obj>) -> Result<FontDecoder, PdfError> {
        let mut decoder = FontDecoder::default();

        // Check /ToUnicode CMap stream
        if let Some(Obj::Stream { dict, data }) =
            fdict.get("ToUnicode").and_then(|o| self.resolve(o, 0))
        {
            let cmap_bytes = self.decode_stream(dict, data)?;
            decoder.cmap = Some(ToUnicodeCMap::parse(&cmap_bytes, &mut |bytes| {
                self.charge_expansion(bytes)
            })?);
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
                        // One shared array can back many font objects, each
                        // walking it again; only single-byte codes are ever
                        // looked up, so later codes are not stored.
                        self.charge_expansion(diffs.len())?;
                        let mut code = 0u32;
                        for item in diffs {
                            match item {
                                Obj::Int(n) if *n >= 0 => {
                                    code = u32::try_from(*n).unwrap_or(u32::MAX)
                                }
                                Obj::Name(glyph) => {
                                    if let Some(ch) =
                                        glyph_name_to_str(glyph).filter(|_| code <= 0xFF)
                                    {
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

    /// Each `/Resources` dictionary builds its own map, and many of them can
    /// name one large shared `/XObject` dictionary, so entries are charged.
    fn load_form_xobjects(&self, resources_obj: &Obj) -> Result<HashMap<String, u32>, PdfError> {
        let mut out = HashMap::new();
        let Some(xobj_dict) = self
            .resolve(resources_obj, 0)
            .and_then(Obj::as_dict)
            .and_then(|res| res.get("XObject"))
            .and_then(|o| self.resolve(o, 0))
            .and_then(Obj::as_dict)
        else {
            return Ok(out);
        };
        for (name, val) in xobj_dict {
            self.charge_expansion(name.len() + ENTRY_OVERHEAD_BYTES)?;
            if let Some(num) = val.as_ref() {
                if let Some(d) = self.objects.get(&num).and_then(Obj::as_dict) {
                    if d.get("Subtype").and_then(Obj::as_name) == Some("Form") {
                        out.insert(name.clone(), num);
                    }
                }
            }
        }
        Ok(out)
    }

    fn interpret_content_stream(
        &self,
        stream: &[u8],
        fonts: &FontScope<'_>,
        forms: &HashMap<String, u32>,
        depth: usize,
    ) -> Result<String, PdfError> {
        if depth > 8 {
            return Ok(String::new());
        }
        let mut operands: Vec<ContentToken> = Vec::new();
        let mut current_font: Option<&FontDecoder> = None;
        let mut out = String::new();
        let mut last_tm_y: Option<f64> = None;

        for tok in content_tokens(stream) {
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
                                self.push_decoded(&mut out, bytes, current_font)?;
                            }
                        }
                        "'" | "\"" => {
                            push_newline(&mut out);
                            if let Some(ContentToken::Str(bytes)) = operands.last() {
                                self.push_decoded(&mut out, bytes, current_font)?;
                            }
                        }
                        "TJ" => {
                            if let Some(ContentToken::Array(items)) = operands.last() {
                                for item in items {
                                    match item {
                                        ContentToken::Str(bytes) => {
                                            self.push_decoded(&mut out, bytes, current_font)?;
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
                                if let Some(&form_num) = forms.get(name) {
                                    let sub = self.interpret_form(form_num, fonts, depth)?;
                                    if !sub.trim().is_empty() {
                                        push_newline(&mut out);
                                        self.push_text(&mut out, sub.trim())?;
                                        push_newline(&mut out);
                                    }
                                }
                            }
                        }
                        _ => {}
                    }
                    operands.clear();
                }
                other => {
                    if operands.len() == MAX_OPERANDS {
                        operands.remove(0);
                    }
                    operands.push(other);
                }
            }
        }

        Ok(clean_page_text(&out))
    }

    fn interpret_form(
        &self,
        form_num: u32,
        caller_fonts: &FontScope<'_>,
        depth: usize,
    ) -> Result<String, PdfError> {
        let Some(Obj::Stream { dict, data }) = self.objects.get(&form_num) else {
            return Ok(String::new());
        };
        // A form whose fonts or stream exceed a budget is skipped like an
        // unreadable one; the budget stays spent, so repeated calls end quickly.
        let Ok(resources) = self.resources_of(Some(form_num)) else {
            return Ok(String::new());
        };
        let Ok(form_bytes) = self.decode_stream(dict, data) else {
            return Ok(String::new());
        };
        let scope = FontScope {
            fonts: &resources.fonts,
            parent: Some(caller_fonts),
        };
        self.interpret_content_stream(&form_bytes, &scope, &resources.forms, depth + 1)
    }

    fn extract_page_spans(&self, entry: &PageEntry) -> Result<Vec<PdfTextSpan>, PdfError> {
        let Some(page_dict) = self.objects.get(&entry.obj_num).and_then(Obj::as_dict) else {
            return Ok(Vec::new());
        };
        let owner = if page_dict.contains_key("Resources") {
            Some(entry.obj_num)
        } else {
            entry.resources_owner
        };
        let resources = self.resources_of(owner)?;

        let Some(contents) = page_dict.get("Contents") else {
            return Ok(Vec::new());
        };
        let entries: &[Obj] = match self.resolve(contents, 0) {
            Some(Obj::Array(arr)) => arr,
            Some(other) => std::slice::from_ref(other),
            None => &[],
        };

        let mut combined = Vec::new();
        for item in entries {
            self.charge_decoded(1)?;
            let Some(Obj::Stream { dict, data }) = self.resolve(item, 0) else {
                continue;
            };
            let decoded = self.decode_stream(dict, data)?;
            if !combined.is_empty() {
                combined.push(b'\n');
            }
            combined.extend_from_slice(&decoded);
        }

        let scope = FontScope {
            fonts: &resources.fonts,
            parent: None,
        };
        let mut spans = Vec::new();
        self.interpret_content_stream_spans(
            &combined,
            &scope,
            &resources.forms,
            IDENTITY_MATRIX,
            0,
            &mut spans,
        )?;
        Ok(spans)
    }

    #[allow(clippy::too_many_arguments)]
    fn interpret_content_stream_spans(
        &self,
        stream: &[u8],
        fonts: &FontScope<'_>,
        forms: &HashMap<String, u32>,
        initial_ctm: [f64; 6],
        depth: usize,
        spans: &mut Vec<PdfTextSpan>,
    ) -> Result<(), PdfError> {
        if depth > 8 {
            return Ok(());
        }
        let mut operands: Vec<ContentToken> = Vec::new();
        let mut current_font: Option<&FontDecoder> = None;
        let mut font_size: f64 = 10.0;
        let mut leading: f64 = 12.0;
        let mut ctm = initial_ctm;
        let mut ctm_stack: Vec<[f64; 6]> = Vec::new();
        let mut tm = IDENTITY_MATRIX;
        let mut tlm = IDENTITY_MATRIX;

        let decode_bytes = |bytes: &[u8], font: Option<&FontDecoder>| -> Result<String, PdfError> {
            let remaining = MAX_EXPANSION_BYTES.saturating_sub(self.expansion_used.get());
            match decode_text_bytes(bytes, font, remaining) {
                Some(text) => {
                    self.charge_expansion(text.len())?;
                    Ok(text)
                }
                None => {
                    self.charge_expansion(remaining.saturating_add(1))?;
                    Ok(String::new())
                }
            }
        };

        for tok in content_tokens(stream) {
            match tok {
                ContentToken::Op(op) => {
                    match op.as_str() {
                        "q" => {
                            if ctm_stack.len() < 64 {
                                ctm_stack.push(ctm);
                            }
                        }
                        "Q" => {
                            if let Some(prev) = ctm_stack.pop() {
                                ctm = prev;
                            }
                        }
                        "cm" => {
                            if operands.len() >= 6 {
                                let base = operands.len() - 6;
                                let m = [
                                    operands[base].as_f64().unwrap_or(1.0),
                                    operands[base + 1].as_f64().unwrap_or(0.0),
                                    operands[base + 2].as_f64().unwrap_or(0.0),
                                    operands[base + 3].as_f64().unwrap_or(1.0),
                                    operands[base + 4].as_f64().unwrap_or(0.0),
                                    operands[base + 5].as_f64().unwrap_or(0.0),
                                ];
                                ctm = mul_matrix(m, ctm);
                            }
                        }
                        "BT" => {
                            tm = IDENTITY_MATRIX;
                            tlm = IDENTITY_MATRIX;
                        }
                        "ET" => {
                            tm = IDENTITY_MATRIX;
                            tlm = IDENTITY_MATRIX;
                        }
                        "Tf" => {
                            if operands.len() >= 2 {
                                if let ContentToken::Name(ref fname) = operands[operands.len() - 2]
                                {
                                    current_font = fonts.get(fname);
                                }
                                let sz =
                                    operands[operands.len() - 1].as_f64().unwrap_or(10.0).abs();
                                if sz > 0.1 {
                                    font_size = sz;
                                }
                            }
                        }
                        "TL" => {
                            if let Some(val) = operands.last().and_then(ContentToken::as_f64) {
                                leading = val;
                            }
                        }
                        "T*" => {
                            tlm = mul_matrix([1.0, 0.0, 0.0, 1.0, 0.0, -leading], tlm);
                            tm = tlm;
                        }
                        "Td" => {
                            if operands.len() >= 2 {
                                let tx = operands[operands.len() - 2].as_f64().unwrap_or(0.0);
                                let ty = operands[operands.len() - 1].as_f64().unwrap_or(0.0);
                                tlm = mul_matrix([1.0, 0.0, 0.0, 1.0, tx, ty], tlm);
                                tm = tlm;
                            }
                        }
                        "TD" => {
                            if operands.len() >= 2 {
                                let tx = operands[operands.len() - 2].as_f64().unwrap_or(0.0);
                                let ty = operands[operands.len() - 1].as_f64().unwrap_or(0.0);
                                leading = -ty;
                                tlm = mul_matrix([1.0, 0.0, 0.0, 1.0, tx, ty], tlm);
                                tm = tlm;
                            }
                        }
                        "Tm" => {
                            if operands.len() >= 6 {
                                let base = operands.len() - 6;
                                tm = [
                                    operands[base].as_f64().unwrap_or(1.0),
                                    operands[base + 1].as_f64().unwrap_or(0.0),
                                    operands[base + 2].as_f64().unwrap_or(0.0),
                                    operands[base + 3].as_f64().unwrap_or(1.0),
                                    operands[base + 4].as_f64().unwrap_or(0.0),
                                    operands[base + 5].as_f64().unwrap_or(0.0),
                                ];
                                tlm = tm;
                            }
                        }
                        "Tj" | "'" | "\"" => {
                            if op == "'" || op == "\"" {
                                tlm = mul_matrix([1.0, 0.0, 0.0, 1.0, 0.0, -leading], tlm);
                                tm = tlm;
                            }
                            if let Some(ContentToken::Str(bytes)) = operands.last() {
                                let decoded = decode_bytes(bytes, current_font)?;
                                let eff_size = effective_font_size(font_size, tm, ctm);
                                let combined = mul_matrix(tm, ctm);
                                let width = approx_text_width(&decoded, eff_size);
                                let trimmed = collapse_whitespace(&decoded);
                                if !trimmed.is_empty() {
                                    spans.push(PdfTextSpan {
                                        x: combined[4],
                                        y: combined[5],
                                        end_x: combined[4] + width,
                                        font_size: eff_size,
                                        text: trimmed,
                                    });
                                }
                                tm[4] += approx_text_width(&decoded, font_size);
                            }
                        }
                        "TJ" => {
                            if let Some(ContentToken::Array(items)) = operands.last() {
                                let eff_size = effective_font_size(font_size, tm, ctm);
                                let mut buf = String::new();
                                let mut start_x = mul_matrix(tm, ctm)[4];
                                let mut start_y = mul_matrix(tm, ctm)[5];
                                let mut seg_width = 0.0;

                                let flush_buf = |buf: &mut String,
                                                 start_x: f64,
                                                 start_y: f64,
                                                 seg_width: f64,
                                                 spans: &mut Vec<PdfTextSpan>| {
                                    let trimmed = collapse_whitespace(buf);
                                    if !trimmed.is_empty() {
                                        spans.push(PdfTextSpan {
                                            x: start_x,
                                            y: start_y,
                                            end_x: start_x + seg_width,
                                            font_size: eff_size,
                                            text: trimmed,
                                        });
                                    }
                                    buf.clear();
                                };

                                for item in items {
                                    match item {
                                        ContentToken::Str(bytes) => {
                                            let decoded = decode_bytes(bytes, current_font)?;
                                            if buf.is_empty() {
                                                let combined = mul_matrix(tm, ctm);
                                                start_x = combined[4];
                                                start_y = combined[5];
                                                seg_width = 0.0;
                                            }
                                            let w = approx_text_width(&decoded, eff_size);
                                            buf.push_str(&decoded);
                                            seg_width += w;
                                            tm[4] += approx_text_width(&decoded, font_size);
                                        }
                                        ContentToken::Num(kern) => {
                                            let shift = -kern / 1000.0 * font_size;
                                            if *kern <= -600.0 {
                                                flush_buf(
                                                    &mut buf, start_x, start_y, seg_width, spans,
                                                );
                                                tm[4] += shift;
                                                seg_width = 0.0;
                                            } else if *kern <= -180.0 {
                                                push_space_if_needed(&mut buf);
                                                tm[4] += shift;
                                                seg_width += -kern / 1000.0 * eff_size;
                                            } else {
                                                tm[4] += shift;
                                            }
                                        }
                                        _ => {}
                                    }
                                }
                                flush_buf(&mut buf, start_x, start_y, seg_width, spans);
                            }
                        }
                        "Do" => {
                            if let Some(ContentToken::Name(ref name)) = operands.last() {
                                if let Some(&form_num) = forms.get(name) {
                                    self.interpret_form_spans(form_num, fonts, ctm, depth, spans)?;
                                }
                            }
                        }
                        _ => {}
                    }
                    operands.clear();
                }
                other => {
                    if operands.len() == MAX_OPERANDS {
                        operands.remove(0);
                    }
                    operands.push(other);
                }
            }
        }
        Ok(())
    }

    fn interpret_form_spans(
        &self,
        form_num: u32,
        caller_fonts: &FontScope<'_>,
        ctm: [f64; 6],
        depth: usize,
        spans: &mut Vec<PdfTextSpan>,
    ) -> Result<(), PdfError> {
        let Some(Obj::Stream { dict, data }) = self.objects.get(&form_num) else {
            return Ok(());
        };
        let Ok(resources) = self.resources_of(Some(form_num)) else {
            return Ok(());
        };
        let Ok(form_bytes) = self.decode_stream(dict, data) else {
            return Ok(());
        };
        let scope = FontScope {
            fonts: &resources.fonts,
            parent: Some(caller_fonts),
        };
        self.interpret_content_stream_spans(
            &form_bytes,
            &scope,
            &resources.forms,
            ctm,
            depth + 1,
            spans,
        )
    }
}

const IDENTITY_MATRIX: [f64; 6] = [1.0, 0.0, 0.0, 1.0, 0.0, 0.0];

fn mul_matrix(m1: [f64; 6], m2: [f64; 6]) -> [f64; 6] {
    [
        m1[0] * m2[0] + m1[1] * m2[2],
        m1[0] * m2[1] + m1[1] * m2[3],
        m1[2] * m2[0] + m1[3] * m2[2],
        m1[2] * m2[1] + m1[3] * m2[3],
        m1[4] * m2[0] + m1[5] * m2[2] + m2[4],
        m1[4] * m2[1] + m1[5] * m2[3] + m2[5],
    ]
}

fn effective_font_size(font_size: f64, tm: [f64; 6], ctm: [f64; 6]) -> f64 {
    let combined = mul_matrix(tm, ctm);
    let scale = (combined[0].hypot(combined[1]) + combined[2].hypot(combined[3])) * 0.5;
    let sz = font_size * if scale > 0.01 { scale } else { 1.0 };
    sz.clamp(4.0, 72.0)
}

fn approx_text_width(text: &str, font_size: f64) -> f64 {
    text.chars()
        .map(|ch| {
            if ch.is_ascii() {
                font_size * 0.52
            } else {
                font_size * 0.95
            }
        })
        .sum()
}

#[derive(Clone, Debug)]
struct PdfTextSpan {
    x: f64,
    y: f64,
    end_x: f64,
    font_size: f64,
    text: String,
}

#[derive(Clone, Debug)]
struct PdfVisualRow {
    y: f64,
    cells: Vec<(f64, String)>,
}

#[derive(Clone, Debug)]
struct RawPdfTable {
    page_start: usize,
    page_end: usize,
    heading: Option<String>,
    col_xs: Vec<f64>,
    rows: Vec<Vec<String>>,
}

fn detect_page_tables(spans: &[PdfTextSpan], page_num: usize) -> Vec<RawPdfTable> {
    if spans.is_empty() {
        return Vec::new();
    }
    let avg_font = spans.iter().map(|s| s.font_size).sum::<f64>() / spans.len() as f64;
    let row_tol = (avg_font * 0.45).clamp(2.5, 8.0);
    let cell_gap = (avg_font * 1.1).clamp(6.0, 20.0);

    // 1. Sort top-to-bottom (descending y), then left-to-right (ascending x).
    let mut sorted: Vec<&PdfTextSpan> = spans.iter().collect();
    sorted.sort_by(|a, b| {
        b.y.partial_cmp(&a.y)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.x.partial_cmp(&b.x).unwrap_or(std::cmp::Ordering::Equal))
    });

    // 2. Group spans into visual rows by y proximity.
    let mut row_groups: Vec<(f64, Vec<&PdfTextSpan>)> = Vec::new();
    for span in sorted {
        if let Some((row_y, group)) = row_groups.last_mut() {
            if (*row_y - span.y).abs() <= row_tol {
                group.push(span);
                continue;
            }
        }
        row_groups.push((span.y, vec![span]));
    }

    // 3. Within each visual row, merge horizontally adjacent spans into cells.
    let mut visual_rows: Vec<PdfVisualRow> = Vec::with_capacity(row_groups.len());
    for (row_y, mut group) in row_groups {
        group.sort_by(|a, b| a.x.partial_cmp(&b.x).unwrap_or(std::cmp::Ordering::Equal));
        let mut cells: Vec<(f64, f64, String)> = Vec::new();
        for span in group {
            if let Some((_, prev_end_x, prev_text)) = cells.last_mut() {
                if span.x - *prev_end_x <= cell_gap {
                    if !prev_text.is_empty() && !span.text.is_empty() {
                        prev_text.push(' ');
                    }
                    prev_text.push_str(&span.text);
                    *prev_end_x = prev_end_x.max(span.end_x);
                    continue;
                }
            }
            cells.push((span.x, span.end_x, span.text.clone()));
        }
        visual_rows.push(PdfVisualRow {
            y: row_y,
            cells: cells.into_iter().map(|(x, _, t)| (x, t)).collect(),
        });
    }

    // 4. Segment contiguous runs of multi-column rows (>= 2 cells) into table blocks.
    let mut tables = Vec::new();
    let mut idx = 0usize;
    let mut last_heading: Option<String> = None;

    while idx < visual_rows.len() {
        if visual_rows[idx].cells.len() < 2 {
            if visual_rows[idx].cells.len() == 1 {
                let candidate = visual_rows[idx].cells[0].1.trim();
                if !candidate.is_empty() && candidate.chars().count() <= 80 {
                    last_heading = Some(candidate.to_owned());
                }
            }
            idx += 1;
            continue;
        }
        let start = idx;
        while idx < visual_rows.len() && visual_rows[idx].cells.len() >= 2 {
            // Break if vertical spacing jumps dramatically (> 4x typical line height).
            if idx > start {
                let dy = (visual_rows[idx - 1].y - visual_rows[idx].y).abs();
                if dy > (avg_font * 4.5).max(48.0) {
                    break;
                }
            }
            idx += 1;
        }
        let block = &visual_rows[start..idx];
        if block.len() >= 2 {
            if let Some(raw_table) = align_pdf_block(block, page_num, avg_font, last_heading.take())
            {
                tables.push(raw_table);
            }
        }
    }

    tables
}

fn align_pdf_block(
    block: &[PdfVisualRow],
    page_num: usize,
    avg_font: f64,
    heading: Option<String>,
) -> Option<RawPdfTable> {
    let col_tol = (avg_font * 1.6).clamp(12.0, 28.0);
    let mut all_xs: Vec<f64> = block
        .iter()
        .flat_map(|row| row.cells.iter().map(|(x, _)| *x))
        .collect();
    all_xs.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));

    // Cluster cell x-coordinates into column anchors.
    let mut clusters: Vec<(f64, usize)> = Vec::new();
    for x in all_xs {
        if let Some((mean, count)) = clusters.last_mut() {
            if (x - *mean).abs() <= col_tol {
                *mean = (*mean * *count as f64 + x) / (*count as f64 + 1.0);
                *count += 1;
                continue;
            }
        }
        clusters.push((x, 1));
    }

    let col_xs: Vec<f64> = clusters.into_iter().map(|(mean, _)| mean).collect();
    if col_xs.len() < 2 {
        return None;
    }

    let mut rows: Vec<Vec<String>> = Vec::with_capacity(block.len());
    for vrow in block {
        let mut cells = vec![String::new(); col_xs.len()];
        for (x, text) in &vrow.cells {
            let best_col = col_xs
                .iter()
                .enumerate()
                .min_by(|(_, a), (_, b)| {
                    (*a - *x)
                        .abs()
                        .partial_cmp(&(*b - *x).abs())
                        .unwrap_or(std::cmp::Ordering::Equal)
                })
                .map(|(i, _)| i)
                .unwrap_or(0);
            if !cells[best_col].is_empty() && !text.is_empty() {
                cells[best_col].push(' ');
            }
            cells[best_col].push_str(text);
        }
        rows.push(cells);
    }

    // Drop any column that ended up empty across all rows.
    let active_cols: Vec<usize> = (0..col_xs.len())
        .filter(|&c| rows.iter().any(|r| !r[c].trim().is_empty()))
        .collect();
    if active_cols.len() < 2 {
        return None;
    }
    let filtered_xs: Vec<f64> = active_cols.iter().map(|&c| col_xs[c]).collect();
    let filtered_rows: Vec<Vec<String>> = rows
        .into_iter()
        .map(|r| active_cols.iter().map(|&c| r[c].clone()).collect())
        .collect();

    Some(RawPdfTable {
        page_start: page_num,
        page_end: page_num,
        heading,
        col_xs: filtered_xs,
        rows: filtered_rows,
    })
}

fn merge_multipage_pdf_tables(tables: Vec<RawPdfTable>) -> Vec<RawPdfTable> {
    let mut merged: Vec<RawPdfTable> = Vec::new();
    for next in tables {
        let can_merge = merged.last().is_some_and(|prev| {
            let adjacent_page = prev.page_end + 1 == next.page_start;
            let same_cols = !prev.rows.is_empty()
                && !next.rows.is_empty()
                && prev.rows[0].len() == next.rows[0].len();
            if !adjacent_page || !same_cols {
                return false;
            }
            let same_header = prev.rows[0] == next.rows[0];
            let aligned_cols = prev.col_xs.len() == next.col_xs.len()
                && prev
                    .col_xs
                    .iter()
                    .zip(next.col_xs.iter())
                    .all(|(a, b)| (a - b).abs() <= 18.0);
            same_header || (aligned_cols && next.heading.is_none())
        });

        if can_merge {
            let prev = merged.last_mut().expect("checked non-empty");
            let skip = usize::from(prev.rows[0] == next.rows[0]);
            prev.rows.extend(next.rows.into_iter().skip(skip));
            prev.page_end = next.page_end;
        } else {
            merged.push(next);
        }
    }
    merged
}

fn split_pdf_headers(
    mut rows: Vec<Vec<String>>,
    num_cols: usize,
) -> (Vec<String>, Vec<Vec<String>>) {
    if rows.len() >= 2 {
        let first_all_non_empty_text = rows[0].iter().all(|cell| {
            let t = cell.trim();
            !t.is_empty()
                && matches!(
                    infer_cell_type(t).map(|(ty, _)| ty),
                    Some(ColumnType::String)
                )
        });
        if first_all_non_empty_text {
            let headers = rows.remove(0);
            return (headers, rows);
        }
    }
    split_inferred_headers(rows, num_cols)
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
    /// `charge` is called with the cost of every entry before it is stored and
    /// stops the parse with its error, so a `bfrange` that repeats a long
    /// destination 65,536 times cannot outgrow the caller's budget.
    fn parse(
        bytes: &[u8],
        charge: &mut dyn FnMut(usize) -> Result<(), PdfError>,
    ) -> Result<Self, PdfError> {
        let mut cmap = Self::default();
        let text = String::from_utf8_lossy(bytes);
        let mut tokens = cmap_tokens(&text);

        while let Some(token) = tokens.next() {
            match token {
                "beginbfchar" => {
                    while let Some(src) = tokens.next().filter(|&t| t != "endbfchar") {
                        let Some(dst) = tokens.next() else {
                            break;
                        };
                        if let (Some(src_bytes), Some(dst_bytes)) =
                            (parse_cmap_hex(src), parse_cmap_hex(dst))
                        {
                            charge(dst_bytes.len() + ENTRY_OVERHEAD_BYTES)?;
                            cmap.insert(&src_bytes, decode_utf16be(&dst_bytes));
                        }
                    }
                }
                "beginbfrange" => {
                    while let Some(start_tok) = tokens.next().filter(|&t| t != "endbfrange") {
                        let (Some(end_tok), Some(dst_tok)) = (tokens.next(), tokens.next()) else {
                            break;
                        };
                        let range = parse_cmap_hex(start_tok).zip(parse_cmap_hex(end_tok));
                        if dst_tok == "[" {
                            // Array destination: `<start> <end> [<d1> <d2> ...]`
                            let mut code = range.as_ref().map(|(s, _)| bytes_to_u32(s));
                            for item in tokens.by_ref().take_while(|&t| t != "]") {
                                let (Some(current), Some((start_b, end_b))) =
                                    (code, range.as_ref())
                                else {
                                    continue;
                                };
                                if current > bytes_to_u32(end_b) {
                                    continue;
                                }
                                if let Some(db) = parse_cmap_hex(item) {
                                    charge(db.len() + ENTRY_OVERHEAD_BYTES)?;
                                    cmap.insert_code(start_b.len(), current, decode_utf16be(&db));
                                }
                                code = Some(current.saturating_add(1));
                            }
                        } else if let (Some((start_b, end_b)), Some(mut dst_b)) =
                            (range, parse_cmap_hex(dst_tok))
                        {
                            // Scalar destination: increment last code unit for each step
                            let start_code = bytes_to_u32(&start_b);
                            let count = bytes_to_u32(&end_b).saturating_sub(start_code).min(65535);
                            for offset in 0..=count {
                                charge(dst_b.len() + ENTRY_OVERHEAD_BYTES)?;
                                cmap.insert_code(
                                    start_b.len(),
                                    start_code + offset,
                                    decode_utf16be(&dst_b),
                                );
                                increment_be_bytes(&mut dst_b);
                            }
                        }
                    }
                }
                _ => {}
            }
        }
        Ok(cmap)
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

    /// `None` once the decoded text would exceed `max_len` bytes.
    fn decode(&self, bytes: &[u8], max_len: usize) -> Option<String> {
        let mut out = String::new();
        let mut i = 0usize;
        while i < bytes.len() {
            if out.len() > max_len {
                return None;
            }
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
        (out.len() <= max_len).then_some(out)
    }
}

/// Yields CMap tokens one at a time as slices of `input`: a stored `String`
/// per token costs about ten times the CMap's own size.
fn cmap_tokens(input: &str) -> impl Iterator<Item = &str> + '_ {
    let bytes = input.as_bytes();
    let mut i = 0usize;
    std::iter::from_fn(move || {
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
                return Some(&input[start..i]);
            } else if b == b'[' || b == b']' {
                i += 1;
                return Some(&input[i - 1..i]);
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
                return Some(&input[start..i]);
            }
        }
        None
    })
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

/// `None` when a ToUnicode CMap would expand `bytes` past `max_len`; the
/// other decodings yield at most three output bytes per input byte.
fn decode_text_bytes(bytes: &[u8], font: Option<&FontDecoder>, max_len: usize) -> Option<String> {
    if bytes.starts_with(&[0xFE, 0xFF]) {
        return Some(decode_utf16be(&bytes[2..]));
    }
    if bytes.starts_with(&[0xFF, 0xFE]) {
        return Some(decode_utf16le(&bytes[2..]));
    }
    if let Some(decoder) = font {
        if let Some(ref cmap) = decoder.cmap {
            return cmap.decode(bytes, max_len);
        }
        if decoder.identity_2byte && bytes.len() >= 2 && bytes.len().is_multiple_of(2) {
            return Some(decode_utf16be(bytes));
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
            return Some(out);
        }
    }
    Some(decode_pdf_doc_encoding(bytes))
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

/// Inflates `data` (zlib, else raw deflate) into at most `max_out` bytes.
/// Also returns how many bytes every attempt produced, so the caller can
/// charge work that ended in an error.
fn decompress_flate(data: &[u8], max_out: usize) -> (Result<Vec<u8>, PdfError>, usize) {
    let limit = (max_out as u64).saturating_add(1);
    let mut buf = Vec::new();
    let zlib_ok = ZlibDecoder::new(data)
        .take(limit)
        .read_to_end(&mut buf)
        .is_ok();
    let mut produced = buf.len();
    if !zlib_ok {
        // Fallback to raw deflate if zlib header is absent
        buf.clear();
        let deflate_res = DeflateDecoder::new(data).take(limit).read_to_end(&mut buf);
        produced = produced.saturating_add(buf.len());
        if let Err(err) = deflate_res {
            return (
                Err(PdfError::Invalid(format!("FlateDecode failed: {err}"))),
                produced,
            );
        }
    }
    if buf.len() > max_out {
        return (
            Err(PdfError::TooLarge {
                size: buf.len(),
                max_bytes: max_out,
            }),
            produced,
        );
    }
    (Ok(buf), produced)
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

/// Yields tokens one at a time: collecting a whole stream first costs about
/// 20 bytes of `ContentToken` per input byte.
fn content_tokens(bytes: &[u8]) -> impl Iterator<Item = ContentToken> + '_ {
    let mut pos = 0usize;
    std::iter::from_fn(move || loop {
        skip_ws_and_comments(bytes, &mut pos);
        if pos >= bytes.len() {
            return None;
        }
        let mut items_left = MAX_ARRAY_ITEMS;
        if let Some(tok) = parse_content_token(bytes, &mut pos, 0, &mut items_left) {
            return Some(tok);
        }
        pos += 1;
    })
}

/// `items_left` is shared by all arrays nested in one token, so nesting cannot
/// multiply the per-array cap.
fn parse_content_token(
    bytes: &[u8],
    pos: &mut usize,
    depth: usize,
    items_left: &mut usize,
) -> Option<ContentToken> {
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
                if let Some(item) = parse_content_token(bytes, pos, depth + 1, items_left) {
                    if *items_left > 0 {
                        *items_left -= 1;
                        items.push(item);
                    }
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
                b"true" => Some(Obj::Bool(true)),
                b"false" => Some(Obj::Bool(false)),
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
mod tests;
