//! Ports of Scrapling's text containers: `TextHandler`, `TextHandlers` and
//! `AttributesHandler` from `scrapling/core/custom_types.py` (upstream v0.5).
//!
//! Upstream `TextHandler` is a `str` subclass that keeps its own type through
//! the string operations Scrapling uses, and adds regex, JSON, cleaning and
//! sorting helpers. `TextHandlers` is the matching `list[TextHandler]`
//! subclass, used by every `.re()` result, and `AttributesHandler` is the
//! read-only mapping behind `Selector.attrib`.
//!
//! Deliberate differences from Python, all covered by the parity tests:
//!
//! * Indexing is explicit. Python's `handler[i]` counts characters; Rust's
//!   `str` indexing counts bytes, which `Deref<Target = str>` keeps. Use
//!   [`TextHandler::item`] and [`TextHandler::slice`] for the Python meaning.
//! * `TextHandlers` and `AttributesHandler` keep insertion order the way a
//!   Python `dict` does, because `search_values` and `json_string` expose it.
//! * `AttributesHandler` values are always `TextHandler`. Upstream also accepts
//!   non-string values it does not wrap; HTML attribute values are always
//!   strings, so that case is not modelled.
//! * `re()` uses the Rust `regex` crate, which has no backreferences or
//!   look-around. Those patterns fail with [`TextError::Pattern`] (upstream
//!   raises `re.error`) instead of matching.
//! * `str.format` / `str.format_map` are Python format-spec mini-language
//!   features with no Rust equivalent; they return [`TextError::Unsupported`].

mod case;
mod entities;

use crate::cache::get_or_compile_regex;
use regex::Regex;
use std::borrow::Cow;
use std::fmt;
use std::ops::{Bound, Deref, Index, RangeBounds};
use std::rc::Rc;
use std::vec::IntoIter;

use crate::text_search::py_strip;

/// `w3lib.html.replace_entities`: decode numeric and named character
/// references the way Scrapling's `TextHandler.re()` and `.clean()` do.
///
/// Unknown references are dropped when they carry a semicolon and kept
/// otherwise, an out-of-range or surrogate number becomes U+FFFD, and the
/// C1 range is read as Windows-1252, all as `w3lib` does.
pub fn replace_entities(text: &str) -> String {
    if !text.contains('&') {
        return text.to_owned();
    }
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(ampersand) = rest.find('&') {
        out.push_str(&rest[..ampersand]);
        let after = &rest[ampersand + 1..];
        match entity(after) {
            Some((consumed, decoded)) => {
                out.push_str(&decoded);
                rest = &after[consumed..];
            }
            None => {
                out.push('&');
                rest = after;
            }
        }
    }
    out.push_str(rest);
    out
}

/// Decode one reference that follows a `&`. Returns the number of bytes
/// consumed and the replacement text.
fn entity(after: &str) -> Option<(usize, String)> {
    let bytes = after.as_bytes();
    let first = *bytes.first()?;
    if first == b'#' {
        return number_reference(after);
    }
    let mut end = 0;
    while end < bytes.len() && bytes[end].is_ascii_alphanumeric() {
        end += 1;
    }
    if end == 0 {
        return None;
    }
    let name = &after[..end];
    let (name, consumed) = if bytes.get(end) == Some(&b';') {
        (&after[..end + 1], end + 1)
    } else {
        (name, end)
    };
    match entities::lookup(name) {
        Some(value) => Some((consumed, value.to_string())),
        // `remove_illegal` is on: a named reference with a semicolon that the
        // table does not know is removed, one without is left alone.
        None if name.ends_with(';') => Some((consumed, String::new())),
        None => Some((consumed, format!("&{name}"))),
    }
}

/// `&#nnn;` and `&#xhhh;` in the form `w3lib` accepts.
fn number_reference(after: &str) -> Option<(usize, String)> {
    let bytes = after.as_bytes();
    let mut index = 1;
    let radix = if matches!(bytes.get(index), Some(b'x' | b'X')) {
        index += 1;
        16
    } else {
        10
    };
    let digits_start = index;
    while index < bytes.len() && (bytes[index] as char).is_digit(radix) {
        index += 1;
    }
    if index == digits_start {
        return None;
    }
    let digits = &after[digits_start..index];
    let (consumed, semicolon) = if bytes.get(index) == Some(&b';') {
        (index + 1, true)
    } else {
        (index, false)
    };
    let decoded = digits
        .chars()
        .try_fold(0u32, |value, digit| {
            let digit = digit.to_digit(radix)?;
            value.checked_mul(radix)?.checked_add(digit)
        })
        .and_then(numeric_reference);
    Some(match decoded {
        Some(text) => (consumed, text),
        None if semicolon => (consumed, String::new()),
        None => (consumed, format!("&#{}{}", &after[1..digits_start], digits)),
    })
}

/// `w3lib`'s numeric-reference conversion, including its C1 handling.
fn numeric_reference(number: u32) -> Option<String> {
    if number == 0 || (0xd800..=0xdfff).contains(&number) {
        return Some("\u{fffd}".to_string());
    }
    if (0x80..=0x9f).contains(&number) {
        // Bytes 0x80-0x9F are read as Windows-1252; the five bytes that
        // encoding leaves undefined are a decode error there, which makes
        // `w3lib` fall back to dropping the reference.
        return windows_1252(number as u8).map(|ch| ch.to_string());
    }
    char::from_u32(number).map(|ch| ch.to_string())
}

/// The defined bytes of Windows-1252 in the C1 range.
fn windows_1252(byte: u8) -> Option<char> {
    let ch = match byte {
        0x80 => '€',
        0x82 => '‚',
        0x83 => 'ƒ',
        0x84 => '„',
        0x85 => '…',
        0x86 => '†',
        0x87 => '‡',
        0x88 => 'ˆ',
        0x89 => '‰',
        0x8a => 'Š',
        0x8b => '‹',
        0x8c => 'Œ',
        0x8e => 'Ž',
        0x91 => '‘',
        0x92 => '’',
        0x93 => '“',
        0x94 => '”',
        0x95 => '•',
        0x96 => '–',
        0x97 => '—',
        0x98 => '˜',
        0x99 => '™',
        0x9a => 'š',
        0x9b => '›',
        0x9c => 'œ',
        0x9e => 'ž',
        0x9f => 'Ÿ',
        _ => return None,
    };
    Some(ch)
}

/// Failure modes of the ported text helpers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TextError {
    /// The pattern is invalid for the Rust `regex` crate. Upstream raises
    /// `re.error`; patterns that only Python's engine accepts (look-around,
    /// backreferences, conditionals) land here too.
    Pattern(String),
    /// A `ValueError` upstream, such as an empty separator or a zero slice
    /// step.
    Value(String),
    /// A Python feature this crate does not implement yet.
    Unsupported(&'static str),
}

impl fmt::Display for TextError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            TextError::Pattern(message) => write!(f, "invalid pattern: {message}"),
            TextError::Value(message) => write!(f, "invalid value: {message}"),
            TextError::Unsupported(feature) => write!(f, "unsupported: {feature}"),
        }
    }
}

impl std::error::Error for TextError {}

/// Keywords of [`TextHandler::re`], in upstream order.
///
/// Upstream defaults are `replace_entities=True`, `clean_match=False`,
/// `case_sensitive=True`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReOpts {
    pub replace_entities: bool,
    pub clean_match: bool,
    pub case_sensitive: bool,
}

impl Default for ReOpts {
    fn default() -> Self {
        ReOpts {
            replace_entities: true,
            clean_match: false,
            case_sensitive: true,
        }
    }
}

impl ReOpts {
    /// `case_sensitive=False`: compile with `re.IGNORECASE`.
    pub fn ignore_case() -> Self {
        ReOpts {
            case_sensitive: false,
            ..ReOpts::default()
        }
    }
}

/// Ordinal-keyed character table for [`TextHandler::translate`], the Rust
/// shape of `str.maketrans`: a value of `None` deletes the character.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TranslateTable {
    entries: Vec<(char, Option<String>)>,
}

impl TranslateTable {
    pub fn new<I, S>(entries: I) -> Self
    where
        I: IntoIterator<Item = (char, Option<S>)>,
        S: Into<String>,
    {
        TranslateTable {
            entries: entries
                .into_iter()
                .map(|(key, value)| (key, value.map(Into::into)))
                .collect(),
        }
    }

    /// `str.maketrans({key: None})` for one character.
    pub fn delete(key: char) -> Self {
        TranslateTable {
            entries: vec![(key, None)],
        }
    }

    /// The replacement for `key`, or `None` when the table says nothing.
    /// Later entries win, as they would in the `dict` `str.maketrans` builds.
    fn lookup(&self, key: char) -> Option<Option<&str>> {
        let mut found = None;
        for (entry, value) in &self.entries {
            if *entry == key {
                found = Some(value.as_deref());
            }
        }
        found
    }
}

/// Scrapling's `TextHandler`: a string that stays a `TextHandler` through the
/// operations upstream overrides, plus `re`, `clean`, `json` and `sort`.
#[derive(Debug, Clone, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct TextHandler(String);

impl TextHandler {
    pub fn new(value: impl Into<String>) -> Self {
        TextHandler(value.into())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub fn into_string(self) -> String {
        self.0
    }

    /// Python `len()`: characters, not bytes.
    pub fn char_len(&self) -> usize {
        self.0.chars().count()
    }

    /// `handler[index]` with Python's meaning: a character, negative indices
    /// counted from the end, `None` where Python raises `IndexError`.
    pub fn item(&self, index: i64) -> Option<TextHandler> {
        let position = resolve_index(index, i64::try_from(self.char_len()).ok()?)?;
        let found = self.0.chars().nth(position)?;
        Some(TextHandler(found.to_string()))
    }

    /// `handler[start:stop:step]` with Python's slice rules, including
    /// negative bounds and a negative step. A zero step is a `ValueError`
    /// upstream.
    pub fn slice(
        &self,
        start_bound: Option<i64>,
        stop_bound: Option<i64>,
        step_bound: Option<i64>,
    ) -> Result<TextHandler, TextError> {
        let characters: Vec<char> = self.0.chars().collect();
        let length = i64::try_from(characters.len())
            .map_err(|_| TextError::Value("string is too long to slice".to_string()))?;
        let step = step_bound.unwrap_or(1);
        if step == 0 {
            return Err(TextError::Value("slice step cannot be zero".to_string()));
        }
        let negative_step = step < 0;
        let mut start = default_slice_start(length, negative_step);
        let mut stop = default_slice_stop(length, negative_step);
        if let Some(value) = start_bound {
            start = adjust_slice_index(value, length, negative_step);
        }
        if let Some(value) = stop_bound {
            stop = adjust_slice_index(value, length, negative_step);
        }
        let mut out = String::with_capacity(self.0.len());
        let mut index = start;
        loop {
            let in_range = if negative_step {
                index > stop
            } else {
                index < stop
            };
            if !in_range {
                break;
            }
            let Ok(position) = usize::try_from(index) else {
                break;
            };
            let Some(ch) = characters.get(position) else {
                break;
            };
            out.push(*ch);
            let Some(next) = index.checked_add(step) else {
                break;
            };
            index = next;
        }
        Ok(TextHandler(out))
    }

    /// `split()`. `sep=None` splits on runs of whitespace and drops empty
    /// fields; `maxsplit=0` splits nothing and a negative value is unlimited.
    pub fn split(&self, sep: Option<&str>, maxsplit: i64) -> Result<TextHandlers, TextError> {
        let Some(sep) = sep else {
            return Ok(TextHandlers(split_whitespace(&self.0, maxsplit)));
        };
        if sep.is_empty() {
            return Err(TextError::Value("empty separator".to_string()));
        }
        if maxsplit < 0 {
            let parts: Vec<TextHandler> = self.0.split(sep).map(TextHandler::new).collect();
            return Ok(TextHandlers(parts));
        }
        if maxsplit == 0 {
            return Ok(TextHandlers(vec![self.clone()]));
        }
        let limit = usize::try_from(maxsplit).unwrap_or(usize::MAX);
        let limit = limit.saturating_add(1);
        let parts: Vec<TextHandler> = self.0.splitn(limit, sep).map(TextHandler::new).collect();
        Ok(TextHandlers(parts))
    }

    pub fn strip(&self, chars: Option<&str>) -> TextHandler {
        let trimmed = match chars {
            None => py_strip(&self.0),
            Some(set) => self.0.trim_matches(|ch| set.contains(ch)),
        };
        TextHandler(trimmed.to_string())
    }

    pub fn lstrip(&self, chars: Option<&str>) -> TextHandler {
        let trimmed = match chars {
            None => self.0.trim_start_matches(is_python_space),
            Some(set) => self.0.trim_start_matches(|ch| set.contains(ch)),
        };
        TextHandler(trimmed.to_string())
    }

    pub fn rstrip(&self, chars: Option<&str>) -> TextHandler {
        let trimmed = match chars {
            None => self.0.trim_end_matches(is_python_space),
            Some(set) => self.0.trim_end_matches(|ch| set.contains(ch)),
        };
        TextHandler(trimmed.to_string())
    }

    /// `capitalize()`: titlecase the first character, lowercase the rest.
    pub fn capitalize(&self) -> TextHandler {
        let mut characters = self.0.chars();
        let Some(first) = characters.next() else {
            return TextHandler::new("");
        };
        let mut out = String::with_capacity(self.0.len());
        match case::title(first) {
            Some(expansion) => out.push_str(expansion),
            None => out.extend(first.to_uppercase()),
        }
        for ch in characters {
            out.extend(ch.to_lowercase());
        }
        TextHandler(out)
    }

    /// `casefold()`: Unicode full case folding, so `ß` folds to `ss`.
    pub fn casefold(&self) -> TextHandler {
        let mut out = String::with_capacity(self.0.len());
        for ch in self.0.chars() {
            match case::casefold(ch) {
                Some(expansion) => out.push_str(expansion),
                None => out.push(ch),
            }
        }
        TextHandler(out)
    }

    /// `center(width, fillchar)`, including CPython's odd-margin rule.
    pub fn center(&self, width: i64, fill: char) -> TextHandler {
        let len = i64::try_from(self.char_len()).unwrap_or(i64::MAX);
        if width <= len {
            return self.clone();
        }
        let margin = width - len;
        let left = margin / 2 + (margin & width & 1);
        let right = margin - left;
        let mut out = String::with_capacity(self.0.len() + usize::try_from(margin).unwrap_or(0));
        for _ in 0..left {
            out.push(fill);
        }
        out.push_str(&self.0);
        for _ in 0..right {
            out.push(fill);
        }
        TextHandler(out)
    }

    /// `expandtabs(tabsize)`: a non-positive size removes tabs.
    pub fn expandtabs(&self, tabsize: i64) -> TextHandler {
        let mut out = String::with_capacity(self.0.len());
        let mut column: i64 = 0;
        for ch in self.0.chars() {
            match ch {
                '\t' => {
                    if tabsize > 0 {
                        let padding = tabsize - column % tabsize;
                        out.push_str(&" ".repeat(usize::try_from(padding).unwrap_or(0)));
                    }
                }
                '\n' | '\r' => {
                    out.push(ch);
                    column = 0;
                }
                other => {
                    out.push(other);
                    column += 1;
                }
            }
        }
        TextHandler(out)
    }

    /// `join(iterable)`.
    pub fn join<S: AsRef<str>>(&self, parts: &[S]) -> TextHandler {
        let mut out = String::new();
        for (index, part) in parts.iter().enumerate() {
            if index > 0 {
                out.push_str(&self.0);
            }
            out.push_str(part.as_ref());
        }
        TextHandler(out)
    }

    pub fn ljust(&self, width: i64, fill: char) -> TextHandler {
        self.pad(width, fill, false)
    }

    pub fn rjust(&self, width: i64, fill: char) -> TextHandler {
        self.pad(width, fill, true)
    }

    /// Padding goes before the text when `padding_first`, after it otherwise.
    fn pad(&self, width: i64, fill: char, padding_first: bool) -> TextHandler {
        let len = i64::try_from(self.char_len()).unwrap_or(i64::MAX);
        if width <= len {
            return self.clone();
        }
        let padding = usize::try_from(width - len).unwrap_or(0);
        let mut out = String::with_capacity(self.0.len() + padding);
        if !padding_first {
            out.push_str(&self.0);
        }
        for _ in 0..padding {
            out.push(fill);
        }
        if padding_first {
            out.push_str(&self.0);
        }
        TextHandler(out)
    }

    /// `swapcase()`: uppercase characters are lowercased, lowercase ones
    /// uppercased, and uncased ones (including titlecase letters) keep as is.
    pub fn swapcase(&self) -> TextHandler {
        let mut out = String::with_capacity(self.0.len());
        for ch in self.0.chars() {
            if ch.is_uppercase() {
                out.extend(ch.to_lowercase());
            } else if ch.is_lowercase() {
                out.extend(ch.to_uppercase());
            } else {
                out.push(ch);
            }
        }
        TextHandler(out)
    }

    /// `title()`: titlecase every character that does not follow a cased one.
    pub fn title(&self) -> TextHandler {
        let mut out = String::with_capacity(self.0.len());
        let mut previous_is_cased = false;
        for ch in self.0.chars() {
            if previous_is_cased {
                out.extend(ch.to_lowercase());
            } else {
                match case::title(ch) {
                    Some(expansion) => out.push_str(expansion),
                    None => out.extend(ch.to_uppercase()),
                }
            }
            previous_is_cased = ch.is_uppercase() || ch.is_lowercase() || case::is_titlecase(ch);
        }
        TextHandler(out)
    }

    /// `translate(table)` with the ordinal-keyed table `str.maketrans` builds.
    pub fn translate(&self, table: &TranslateTable) -> TextHandler {
        let mut out = String::with_capacity(self.0.len());
        for ch in self.0.chars() {
            match table.lookup(ch) {
                Some(None) => {}
                Some(Some(replacement)) => out.push_str(replacement),
                None => out.push(ch),
            }
        }
        TextHandler(out)
    }

    /// `zfill(width)`: zero padding after a leading sign.
    pub fn zfill(&self, width: i64) -> TextHandler {
        let len = i64::try_from(self.char_len()).unwrap_or(i64::MAX);
        if width <= len {
            return self.clone();
        }
        let padding = "0".repeat(usize::try_from(width - len).unwrap_or(0));
        match self.0.chars().next() {
            Some(sign @ ('+' | '-')) => TextHandler(format!("{sign}{padding}{}", &self.0[1..])),
            _ => TextHandler(format!("{padding}{}", self.0)),
        }
    }

    /// `replace(old, new, count)`: a negative count replaces every occurrence.
    pub fn replace(&self, old: &str, new: &str, count: i64) -> TextHandler {
        if count < 0 {
            return TextHandler(self.0.replace(old, new));
        }
        if count == 0 {
            return self.clone();
        }
        let limit = usize::try_from(count).unwrap_or(usize::MAX);
        TextHandler(self.0.replacen(old, new, limit))
    }

    pub fn upper(&self) -> TextHandler {
        TextHandler(self.0.to_uppercase())
    }

    pub fn lower(&self) -> TextHandler {
        TextHandler(self.0.to_lowercase())
    }

    /// `sort(reverse)`: the characters in code-point order.
    pub fn sort(&self, reverse: bool) -> TextHandler {
        let mut characters: Vec<char> = self.0.chars().collect();
        characters.sort_unstable();
        if reverse {
            characters.reverse();
        }
        TextHandler(characters.into_iter().collect())
    }

    /// `clean(remove_entities)`: tabs, CR and LF become spaces, runs of
    /// spaces collapse, the ends are stripped, and optionally character
    /// references are decoded first.
    pub fn clean(&self, remove_entities: bool) -> TextHandler {
        let mut collapsed = String::with_capacity(self.0.len());
        if remove_entities && self.0.contains('&') {
            let mut spaced = String::with_capacity(self.0.len());
            for ch in self.0.chars() {
                spaced.push(match ch {
                    '\t' | '\r' | '\n' => ' ',
                    other => other,
                });
            }
            let decoded = replace_entities(&spaced);
            let mut previous_was_space = false;
            for ch in decoded.chars() {
                if ch == ' ' {
                    if !previous_was_space {
                        collapsed.push(' ');
                    }
                    previous_was_space = true;
                } else {
                    collapsed.push(ch);
                    previous_was_space = false;
                }
            }
        } else {
            let mut previous_was_space = false;
            for ch in self.0.chars() {
                let ch = match ch {
                    '\t' | '\r' | '\n' => ' ',
                    other => other,
                };
                if ch == ' ' {
                    if !previous_was_space {
                        collapsed.push(' ');
                    }
                    previous_was_space = true;
                } else {
                    collapsed.push(ch);
                    previous_was_space = false;
                }
            }
        }
        let trimmed = py_strip(&collapsed);
        if trimmed.len() == collapsed.len() {
            TextHandler(collapsed)
        } else {
            TextHandler(trimmed.to_owned())
        }
    }

    /// `get()`: parsel compatibility, the handler itself.
    pub fn get(&self) -> &Self {
        self
    }

    /// `getall()`: parsel compatibility, the handler itself.
    pub fn getall(&self) -> &Self {
        self
    }

    /// `extract()`, an alias of `getall()` upstream.
    pub fn extract(&self) -> &Self {
        self
    }

    /// `json()`: parse the handler as JSON, as `orjson.loads` does.
    pub fn json(&self) -> Result<JsonValue, JsonError> {
        parse_json(&self.0)
    }

    /// `re(regex, check_match=False)`: every match, or every capture group of
    /// every match, flattened, with character references optionally decoded.
    pub fn re(&self, regex: &str, opts: ReOpts) -> Result<TextHandlers, TextError> {
        let compiled = compile(regex, opts)?;
        self.re_compiled(&compiled, opts)
    }

    /// [`TextHandler::re`] with an already compiled pattern, the shape of
    /// upstream's `Pattern` argument.
    pub fn re_compiled(&self, regex: &Regex, opts: ReOpts) -> Result<TextHandlers, TextError> {
        let found = self.matches(regex, opts);
        let handlers: Vec<TextHandler> = found.into_iter().map(TextHandler).collect();
        Ok(TextHandlers(handlers))
    }

    /// `re(regex, check_match=True)`: whether the pattern matches at all.
    pub fn re_check(&self, regex: &str, opts: ReOpts) -> Result<bool, TextError> {
        let compiled = compile(regex, opts)?;
        let input = self.regex_input(opts.clean_match);
        Ok(compiled.is_match(input.as_ref()))
    }

    /// `re_first(regex, default)`: the first match, or `None` where upstream
    /// returns `default`.
    pub fn re_first(&self, regex: &str, opts: ReOpts) -> Result<Option<TextHandler>, TextError> {
        let compiled = compile(regex, opts)?;
        Ok(self.re_first_compiled(&compiled, opts))
    }

    /// `format(*args)`: Python's format-spec mini-language is not implemented.
    pub fn format<S: AsRef<str>>(&self, _args: &[S]) -> Result<TextHandler, TextError> {
        Err(TextError::Unsupported(
            "str.format (Python format-spec mini-language)",
        ))
    }

    /// `format_map(mapping)`: not implemented, for the same reason.
    pub fn format_map<S: AsRef<str>>(&self, _mapping: &S) -> Result<TextHandler, TextError> {
        Err(TextError::Unsupported(
            "str.format_map (Python format-spec mini-language)",
        ))
    }

    #[inline]
    fn regex_input(&self, clean_match: bool) -> Cow<'_, str> {
        if clean_match {
            Cow::Owned(self.clean(false).0)
        } else {
            Cow::Borrowed(&self.0)
        }
    }

    fn re_first_compiled(&self, pattern: &Regex, opts: ReOpts) -> Option<TextHandler> {
        let input = self.regex_input(opts.clean_match);
        let groups = pattern.captures_len().saturating_sub(1);
        let matched = if groups == 0 {
            pattern.find(input.as_ref()).map(|m| m.as_str())
        } else {
            pattern
                .captures(input.as_ref())
                .map(|caps| caps.get(1).map_or("", |m| m.as_str()))
        }?;
        let text = if opts.replace_entities {
            replace_entities(matched)
        } else {
            matched.to_owned()
        };
        Some(TextHandler(text))
    }

    fn matches(&self, pattern: &Regex, opts: ReOpts) -> Vec<String> {
        let input = self.regex_input(opts.clean_match);
        find_all(pattern, input.as_ref(), opts.replace_entities)
    }
}

impl Deref for TextHandler {
    type Target = str;

    fn deref(&self) -> &str {
        &self.0
    }
}

impl AsRef<str> for TextHandler {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for TextHandler {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl From<&str> for TextHandler {
    fn from(value: &str) -> Self {
        TextHandler(value.to_string())
    }
}

impl From<String> for TextHandler {
    fn from(value: String) -> Self {
        TextHandler(value)
    }
}

impl From<TextHandler> for String {
    fn from(value: TextHandler) -> Self {
        value.0
    }
}

impl PartialEq<str> for TextHandler {
    fn eq(&self, other: &str) -> bool {
        self.0 == other
    }
}

impl PartialEq<&str> for TextHandler {
    fn eq(&self, other: &&str) -> bool {
        self.0 == *other
    }
}

impl FromIterator<char> for TextHandler {
    fn from_iter<I: IntoIterator<Item = char>>(source: I) -> Self {
        TextHandler(source.into_iter().collect())
    }
}

/// Scrapling's `TextHandlers`: the `list[TextHandler]` every `.re()` returns.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TextHandlers(Vec<TextHandler>);

impl TextHandlers {
    pub fn new(handlers: Vec<TextHandler>) -> Self {
        TextHandlers(handlers)
    }

    pub fn as_slice(&self) -> &[TextHandler] {
        &self.0
    }

    pub fn into_vec(self) -> Vec<TextHandler> {
        self.0
    }

    /// `handlers[index]` with Python's meaning, `None` instead of
    /// `IndexError`.
    pub fn item(&self, index: i64) -> Option<&TextHandler> {
        let position = resolve_index(index, i64::try_from(self.0.len()).ok()?)?;
        self.0.get(position)
    }

    /// `handlers[start:stop]`, which returns a `TextHandlers` upstream.
    /// Bounds are clamped the way Python slice indices are.
    pub fn slice<R: RangeBounds<usize>>(&self, range: R) -> TextHandlers {
        let len = self.0.len();
        let start = match range.start_bound() {
            Bound::Included(&value) => value,
            Bound::Excluded(&value) => value.saturating_add(1),
            Bound::Unbounded => 0,
        };
        let end = match range.end_bound() {
            Bound::Included(&value) => value.saturating_add(1),
            Bound::Excluded(&value) => value,
            Bound::Unbounded => len,
        };
        let start = start.min(len);
        let mut end = end.min(len);
        if end < start {
            end = start;
        }
        TextHandlers(self.0[start..end].to_vec())
    }

    /// `get()`: the first handler, or `None`.
    pub fn get(&self) -> Option<&TextHandler> {
        self.0.first()
    }

    /// `get(default)`: the first handler, or `default`.
    pub fn get_or<'a>(&'a self, default: &'a TextHandler) -> &'a TextHandler {
        self.0.first().unwrap_or(default)
    }

    /// `extract()`: the list itself.
    pub fn extract(&self) -> &Self {
        self
    }

    /// `getall()`, an alias of `extract()` upstream.
    pub fn getall(&self) -> &Self {
        self
    }

    /// `extract_first()`, an alias of `get()` upstream.
    pub fn extract_first(&self) -> Option<&TextHandler> {
        self.0.first()
    }

    /// `re(regex)`: each element's matches, flattened.
    pub fn re(&self, regex: &str, opts: ReOpts) -> Result<TextHandlers, TextError> {
        let compiled = compile(regex, opts)?;
        let mut out = Vec::new();
        for handler in &self.0 {
            out.extend(handler.re_compiled(&compiled, opts)?.into_vec());
        }
        Ok(TextHandlers(out))
    }

    /// `re_first(regex, default)`: the first non-empty result, or `None`
    /// where upstream returns `default`.
    pub fn re_first(&self, regex: &str, opts: ReOpts) -> Result<Option<TextHandler>, TextError> {
        let compiled = compile(regex, opts)?;
        for handler in &self.0 {
            if let Some(first) = handler.re_first_compiled(&compiled, opts) {
                return Ok(Some(first));
            }
        }
        Ok(None)
    }
}

impl Deref for TextHandlers {
    type Target = [TextHandler];

    fn deref(&self) -> &[TextHandler] {
        &self.0
    }
}

impl AsRef<[TextHandler]> for TextHandlers {
    fn as_ref(&self) -> &[TextHandler] {
        &self.0
    }
}

impl From<Vec<TextHandler>> for TextHandlers {
    fn from(handlers: Vec<TextHandler>) -> Self {
        TextHandlers(handlers)
    }
}

impl FromIterator<TextHandler> for TextHandlers {
    fn from_iter<I: IntoIterator<Item = TextHandler>>(source: I) -> Self {
        TextHandlers(source.into_iter().collect())
    }
}

/// Scrapling's `AttributesHandler`: the read-only, insertion-ordered mapping
/// behind `Selector.attrib`, with attribute-value search and JSON bytes.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct AttributesHandler(Vec<(String, TextHandler)>);

impl AttributesHandler {
    /// Build from `(key, value)` pairs, keeping the first position of a
    /// repeated key and replacing its value, as a `dict` would.
    pub fn new<I, K, V>(entries: I) -> Self
    where
        I: IntoIterator<Item = (K, V)>,
        K: Into<String>,
        V: Into<TextHandler>,
    {
        let mut pairs: Vec<(String, TextHandler)> = Vec::new();
        for (key, value) in entries {
            let key = key.into();
            let value = value.into();
            match pairs.iter_mut().find(|(existing, _)| *existing == key) {
                Some(slot) => slot.1 = value,
                None => pairs.push((key, value)),
            }
        }
        AttributesHandler(pairs)
    }

    /// `get(key)`, and with a default [`AttributesHandler::get_or`].
    pub fn get(&self, key: &str) -> Option<&TextHandler> {
        for (existing, value) in &self.0 {
            if existing == key {
                return Some(value);
            }
        }
        None
    }

    pub fn get_or<'a>(&'a self, key: &str, default: &'a TextHandler) -> &'a TextHandler {
        self.get(key).unwrap_or(default)
    }

    /// `attributes[key]`, without the panic of [`Index`]: `None` where Python
    /// raises `KeyError`.
    pub fn item(&self, key: &str) -> Option<&TextHandler> {
        self.get(key)
    }

    /// `iter(attributes)`: the keys, in insertion order.
    pub fn keys(&self) -> impl Iterator<Item = &str> + '_ {
        self.0.iter().map(|(key, _)| key.as_str())
    }

    /// `attributes.values()`.
    pub fn values(&self) -> impl Iterator<Item = &TextHandler> + '_ {
        self.0.iter().map(|(_, value)| value)
    }

    /// `attributes.items()`.
    pub fn iter(&self) -> impl Iterator<Item = (&str, &TextHandler)> + '_ {
        self.0.iter().map(|(key, value)| (key.as_str(), value))
    }

    /// `len(attributes)`.
    pub fn len(&self) -> usize {
        self.0.len()
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// `key in attributes`: exact, case-sensitive.
    pub fn contains_key(&self, key: &str) -> bool {
        self.0.iter().any(|(existing, _)| existing == key)
    }

    /// `search_values(keyword, partial)`: every entry whose value matches,
    /// each as its own one-entry handler. Matching is case-sensitive and
    /// respects insertion order. Upstream is a generator; the matches are
    /// collected here, which the immutable handler makes indistinguishable.
    pub fn search_values(&self, keyword: &str, partial: bool) -> IntoIter<AttributesHandler> {
        let mut found = Vec::new();
        for (key, value) in &self.0 {
            let matched = if partial {
                value.as_str().contains(keyword)
            } else {
                value.as_str() == keyword
            };
            if matched {
                found.push(AttributesHandler(vec![(key.clone(), value.clone())]));
            }
        }
        found.into_iter()
    }

    /// `json_string`: the attributes as compact UTF-8 JSON bytes.
    pub fn json_string(&self) -> Vec<u8> {
        let mut entries: Vec<(String, JsonValue)> = Vec::with_capacity(self.0.len());
        for (key, value) in &self.0 {
            let item = JsonValue::Str(value.as_str().to_string());
            entries.push((key.clone(), item));
        }
        encode_json(&JsonValue::Object(entries)).into_bytes()
    }

    /// `dict(attributes)`.
    pub fn to_pairs(&self) -> Vec<(&str, &TextHandler)> {
        self.iter().collect()
    }
}

impl Index<&str> for AttributesHandler {
    type Output = TextHandler;

    /// `attributes[key]`: panics where Python raises `KeyError`; use
    /// [`AttributesHandler::item`] for the non-panicking form.
    fn index(&self, key: &str) -> &TextHandler {
        match self.get(key) {
            Some(value) => value,
            None => panic!("KeyError: {key}"),
        }
    }
}

impl fmt::Display for AttributesHandler {
    /// `str(attributes)`: a Python `dict` repr, insertion order included.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("{")?;
        for (index, (key, value)) in self.0.iter().enumerate() {
            if index > 0 {
                f.write_str(", ")?;
            }
            write!(f, "{}: {}", python_repr(key), python_repr(value.as_str()))?;
        }
        f.write_str("}")
    }
}

impl fmt::Debug for AttributesHandler {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "AttributesHandler({self})")
    }
}

/// `repr(str)` for the values a Python `dict` repr prints.
fn python_repr(text: &str) -> String {
    let quote = if text.contains('\'') && !text.contains('"') {
        '"'
    } else {
        '\''
    };
    let mut out = String::with_capacity(text.len() + 2);
    out.push(quote);
    for ch in text.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            ch if ch == quote => {
                out.push('\\');
                out.push(ch);
            }
            ch if (ch as u32) < 0x20 => out.push_str(&format!("\\x{:02x}", ch as u32)),
            ch => out.push(ch),
        }
    }
    out.push(quote);
    out
}

/// Python's negative index rule: `-1` is the last character.
fn resolve_index(index: i64, len: i64) -> Option<usize> {
    if index < 0 {
        return usize::try_from(index.checked_add(len)?).ok();
    }
    usize::try_from(index).ok()
}

/// Default lower bound of a slice: the end of the text, not the start, when
/// the step is negative.
fn default_slice_start(length: i64, negative_step: bool) -> i64 {
    if negative_step {
        return length - 1;
    }
    0
}

/// Default upper bound of a slice; `-1` is a sentinel for a negative step,
/// not the last index.
fn default_slice_stop(length: i64, negative_step: bool) -> i64 {
    if negative_step {
        return -1;
    }
    length
}

/// `PySlice_AdjustIndices` for one bound.
fn adjust_slice_index(index: i64, length: i64, negative_step: bool) -> i64 {
    let empty = if negative_step { -1 } else { 0 };
    if index < 0 {
        return index.saturating_add(length).max(empty);
    }
    if index >= length {
        return if negative_step { length - 1 } else { length };
    }
    index
}

/// `str.split(None, maxsplit)`: whitespace runs separate fields, leading
/// whitespace is skipped, and the remainder keeps everything after the last
/// split, trailing whitespace included.
fn split_whitespace(text: &str, maxsplit: i64) -> Vec<TextHandler> {
    let characters: Vec<char> = text.chars().collect();
    let mut out = Vec::new();
    let mut index = 0;
    while index < characters.len() && is_python_space(characters[index]) {
        index += 1;
    }
    let limited = maxsplit >= 0;
    let mut remaining = maxsplit;
    while index < characters.len() {
        if limited && remaining == 0 {
            out.push(TextHandler(characters[index..].iter().collect()));
            break;
        }
        let mut end = index;
        while end < characters.len() && !is_python_space(characters[end]) {
            end += 1;
        }
        out.push(TextHandler(characters[index..end].iter().collect()));
        remaining -= 1;
        index = end;
        while index < characters.len() && is_python_space(characters[index]) {
            index += 1;
        }
    }
    out
}

/// Python `str.isspace()`: Unicode whitespace plus the C0 separators
/// `\x1c`-`\x1f`, which `char::is_whitespace` does not cover.
fn is_python_space(ch: char) -> bool {
    ch.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&ch)
}

/// Compile a pattern the way `TextHandler.re` does: Python's `UNICODE` flag
/// has no Rust equivalent because Unicode is the default, and
/// `case_sensitive=False` is `re.IGNORECASE`.
fn compile(pattern: &str, opts: ReOpts) -> Result<Rc<Regex>, TextError> {
    get_or_compile_regex(pattern, opts.case_sensitive)
        .map_err(|error| TextError::Pattern(error.to_string()))
}

/// `re.findall`, flattened: without groups the whole matches, with groups the
/// group values of every match, and empty text for a group that did not take
/// part, exactly as `findall` reports it.
fn find_all(pattern: &Regex, input: &str, decode_entities: bool) -> Vec<String> {
    let groups = pattern.captures_len().saturating_sub(1);
    let mut out = Vec::new();
    if groups == 0 {
        for found in pattern.find_iter(input) {
            let s = found.as_str();
            out.push(if decode_entities {
                replace_entities(s)
            } else {
                s.to_owned()
            });
        }
        return out;
    }
    for captures in pattern.captures_iter(input) {
        for group in 1..=groups {
            let text = match captures.get(group) {
                Some(found) => {
                    let s = found.as_str();
                    if decode_entities {
                        replace_entities(s)
                    } else {
                        s.to_owned()
                    }
                }
                None => String::new(),
            };
            out.push(text);
        }
    }
    out
}

/// A parsed JSON document, the return type of [`TextHandler::json`].
///
/// `orjson.loads` reports Python `int` for 64-bit values and `float` beyond
/// them, so the two integer variants are both present.
#[derive(Debug, Clone, PartialEq)]
pub enum JsonValue {
    Null,
    Bool(bool),
    Int(i64),
    Uint(u64),
    Float(f64),
    Str(String),
    Array(Vec<JsonValue>),
    Object(Vec<(String, JsonValue)>),
}

impl JsonValue {
    pub fn is_null(&self) -> bool {
        matches!(self, JsonValue::Null)
    }

    pub fn as_bool(&self) -> Option<bool> {
        match self {
            JsonValue::Bool(value) => Some(*value),
            _ => None,
        }
    }

    pub fn as_str(&self) -> Option<&str> {
        match self {
            JsonValue::Str(value) => Some(value),
            _ => None,
        }
    }

    pub fn as_i64(&self) -> Option<i64> {
        match self {
            JsonValue::Int(value) => Some(*value),
            _ => None,
        }
    }

    pub fn as_u64(&self) -> Option<u64> {
        match self {
            JsonValue::Int(value) => u64::try_from(*value).ok(),
            JsonValue::Uint(value) => Some(*value),
            _ => None,
        }
    }

    pub fn as_f64(&self) -> Option<f64> {
        match self {
            JsonValue::Float(value) => Some(*value),
            _ => None,
        }
    }

    pub fn as_array(&self) -> Option<&[JsonValue]> {
        match self {
            JsonValue::Array(items) => Some(items),
            _ => None,
        }
    }

    pub fn as_object(&self) -> Option<&[(String, JsonValue)]> {
        match self {
            JsonValue::Object(entries) => Some(entries),
            _ => None,
        }
    }

    /// `value[key]` for an object.
    pub fn get(&self, key: &str) -> Option<&JsonValue> {
        let entries = self.as_object()?;
        for (existing, value) in entries {
            if existing == key {
                return Some(value);
            }
        }
        None
    }

    /// `len(value)` for an array or an object, `0` for a scalar.
    pub fn len(&self) -> usize {
        match self {
            JsonValue::Array(items) => items.len(),
            JsonValue::Object(entries) => entries.len(),
            JsonValue::Str(value) => value.chars().count(),
            _ => 0,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// A JSON document `orjson` would reject.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JsonError {
    message: String,
}

impl JsonError {
    pub fn message(&self) -> &str {
        &self.message
    }
}

impl fmt::Display for JsonError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for JsonError {}

/// `orjson.loads`. Strict JSON, duplicate keys resolved in favour of the last
/// value at the first key position, and integers beyond 64 bits read as
/// doubles the way `orjson` reports them.
fn parse_json(text: &str) -> Result<JsonValue, JsonError> {
    let mut parser = JsonParser::new(text);
    parser.skip_whitespace();
    let value = parser.value()?;
    parser.skip_whitespace();
    if parser.position != text.len() {
        return Err(parser.error("unexpected content after document"));
    }
    Ok(value)
}

/// Nesting limit so that a hostile document cannot exhaust the stack.
const MAX_JSON_DEPTH: u32 = 256;

struct JsonParser<'a> {
    text: &'a str,
    bytes: &'a [u8],
    position: usize,
    depth: u32,
}

impl<'a> JsonParser<'a> {
    fn new(text: &'a str) -> Self {
        JsonParser {
            text,
            bytes: text.as_bytes(),
            position: 0,
            depth: 0,
        }
    }

    fn error(&self, message: &str) -> JsonError {
        JsonError {
            message: format!("{message} at character {}", self.position),
        }
    }

    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.position).copied()
    }

    fn skip_whitespace(&mut self) {
        while matches!(self.peek(), Some(b' ' | b'\t' | b'\n' | b'\r')) {
            self.position += 1;
        }
    }

    fn expect(&mut self, byte: u8) -> Result<(), JsonError> {
        if self.peek() == Some(byte) {
            self.position += 1;
            Ok(())
        } else {
            Err(self.error("unexpected character"))
        }
    }

    fn enter(&mut self) -> Result<(), JsonError> {
        self.depth += 1;
        if self.depth > MAX_JSON_DEPTH {
            return Err(self.error("recursion limit exceeded"));
        }
        Ok(())
    }

    fn value(&mut self) -> Result<JsonValue, JsonError> {
        match self.peek() {
            None => Err(self.error("unexpected end of data")),
            Some(b'{') => self.object(),
            Some(b'[') => self.array(),
            Some(b'"') => self.string().map(JsonValue::Str),
            Some(b't') => self.literal("true", JsonValue::Bool(true)),
            Some(b'f') => self.literal("false", JsonValue::Bool(false)),
            Some(b'n') => self.literal("null", JsonValue::Null),
            Some(b'-' | b'0'..=b'9') => self.number(),
            Some(_) => Err(self.error("unexpected character")),
        }
    }

    fn literal(&mut self, word: &str, value: JsonValue) -> Result<JsonValue, JsonError> {
        if self.bytes[self.position..].starts_with(word.as_bytes()) {
            self.position += word.len();
            Ok(value)
        } else {
            Err(self.error("unexpected character"))
        }
    }

    fn object(&mut self) -> Result<JsonValue, JsonError> {
        self.enter()?;
        self.expect(b'{')?;
        let mut entries: Vec<(String, JsonValue)> = Vec::new();
        self.skip_whitespace();
        if self.peek() == Some(b'}') {
            self.position += 1;
            self.depth -= 1;
            return Ok(JsonValue::Object(entries));
        }
        loop {
            self.skip_whitespace();
            if self.peek() != Some(b'"') {
                return Err(self.error("expected a string key"));
            }
            let key = self.string()?;
            self.skip_whitespace();
            self.expect(b':')?;
            self.skip_whitespace();
            let value = self.value()?;
            match entries.iter_mut().find(|(existing, _)| *existing == key) {
                Some(slot) => slot.1 = value,
                None => entries.push((key, value)),
            }
            self.skip_whitespace();
            match self.peek() {
                Some(b',') => self.position += 1,
                Some(b'}') => {
                    self.position += 1;
                    self.depth -= 1;
                    return Ok(JsonValue::Object(entries));
                }
                _ => return Err(self.error("expected ',' or '}'")),
            }
        }
    }

    fn array(&mut self) -> Result<JsonValue, JsonError> {
        self.enter()?;
        self.expect(b'[')?;
        let mut items = Vec::new();
        self.skip_whitespace();
        if self.peek() == Some(b']') {
            self.position += 1;
            self.depth -= 1;
            return Ok(JsonValue::Array(items));
        }
        loop {
            self.skip_whitespace();
            items.push(self.value()?);
            self.skip_whitespace();
            match self.peek() {
                Some(b',') => self.position += 1,
                Some(b']') => {
                    self.position += 1;
                    self.depth -= 1;
                    return Ok(JsonValue::Array(items));
                }
                _ => return Err(self.error("expected ',' or ']'")),
            }
        }
    }

    fn string(&mut self) -> Result<String, JsonError> {
        self.expect(b'"')?;
        let mut out = String::new();
        loop {
            let Some(byte) = self.peek() else {
                return Err(self.error("unexpected end of data"));
            };
            match byte {
                b'"' => {
                    self.position += 1;
                    return Ok(out);
                }
                b'\\' => {
                    self.position += 1;
                    out.push(self.escape()?);
                }
                byte if byte < 0x20 => return Err(self.error("control character in string")),
                _ => {
                    let start = self.position;
                    let Some(ch) = self.text[start..].chars().next() else {
                        return Err(self.error("invalid UTF-8"));
                    };
                    self.position = start + ch.len_utf8();
                    out.push(ch);
                }
            }
        }
    }

    fn escape(&mut self) -> Result<char, JsonError> {
        let Some(byte) = self.peek() else {
            return Err(self.error("unexpected end of data"));
        };
        self.position += 1;
        match byte {
            b'"' => Ok('"'),
            b'\\' => Ok('\\'),
            b'/' => Ok('/'),
            b'b' => Ok('\u{8}'),
            b'f' => Ok('\u{c}'),
            b'n' => Ok('\n'),
            b'r' => Ok('\r'),
            b't' => Ok('\t'),
            b'u' => self.unicode_escape(),
            _ => Err(self.error("invalid escape")),
        }
    }

    fn unicode_escape(&mut self) -> Result<char, JsonError> {
        let first = self.hex_digits()?;
        let code = if (0xd800..=0xdbff).contains(&first) {
            if self.bytes.get(self.position) != Some(&b'\\')
                || self.bytes.get(self.position + 1) != Some(&b'u')
            {
                return Err(self.error("lone leading surrogate"));
            }
            self.position += 2;
            let second = self.hex_digits()?;
            if !(0xdc00..=0xdfff).contains(&second) {
                return Err(self.error("invalid surrogate pair"));
            }
            0x1_0000 + ((first - 0xd800) << 10) + (second - 0xdc00)
        } else if (0xdc00..=0xdfff).contains(&first) {
            return Err(self.error("lone trailing surrogate"));
        } else {
            first
        };
        match char::from_u32(code) {
            Some(ch) => Ok(ch),
            None => Err(self.error("invalid unicode escape")),
        }
    }

    fn hex_digits(&mut self) -> Result<u32, JsonError> {
        let mut value = 0u32;
        for _ in 0..4 {
            let Some(byte) = self.peek() else {
                return Err(self.error("unexpected end of data"));
            };
            let Some(digit) = (byte as char).to_digit(16) else {
                return Err(self.error("invalid unicode escape"));
            };
            value = value * 16 + digit;
            self.position += 1;
        }
        Ok(value)
    }

    fn number(&mut self) -> Result<JsonValue, JsonError> {
        let start = self.position;
        if self.peek() == Some(b'-') {
            self.position += 1;
        }
        match self.peek() {
            Some(b'0') => self.position += 1,
            Some(b'1'..=b'9') => {
                while matches!(self.peek(), Some(b'0'..=b'9')) {
                    self.position += 1;
                }
            }
            _ => return Err(self.error("invalid number")),
        }
        let mut is_float = false;
        if self.peek() == Some(b'.') {
            self.position += 1;
            is_float = true;
            let digits = self.position;
            while matches!(self.peek(), Some(b'0'..=b'9')) {
                self.position += 1;
            }
            if self.position == digits {
                return Err(self.error("invalid number"));
            }
        }
        if matches!(self.peek(), Some(b'e' | b'E')) {
            self.position += 1;
            is_float = true;
            if matches!(self.peek(), Some(b'+' | b'-')) {
                self.position += 1;
            }
            let digits = self.position;
            while matches!(self.peek(), Some(b'0'..=b'9')) {
                self.position += 1;
            }
            if self.position == digits {
                return Err(self.error("invalid number"));
            }
        }
        let literal = &self.text[start..self.position];
        if is_float {
            return self.float(literal);
        }
        if let Ok(value) = literal.parse::<i64>() {
            return Ok(JsonValue::Int(value));
        }
        if let Ok(value) = literal.parse::<u64>() {
            return Ok(JsonValue::Uint(value));
        }
        self.float(literal)
    }

    fn float(&self, literal: &str) -> Result<JsonValue, JsonError> {
        match literal.parse::<f64>() {
            Ok(value) if value.is_finite() => Ok(JsonValue::Float(value)),
            Ok(_) => Err(self.error("number is infinity when parsed as double")),
            Err(_) => Err(self.error("invalid number")),
        }
    }
}

/// `orjson.dumps` for the values [`TextHandler::json`] can produce: compact,
/// UTF-8, insertion order preserved.
fn encode_json(value: &JsonValue) -> String {
    match value {
        JsonValue::Null => "null".to_string(),
        JsonValue::Bool(flag) => flag.to_string(),
        JsonValue::Int(number) => number.to_string(),
        JsonValue::Uint(number) => number.to_string(),
        JsonValue::Float(number) => encode_float(*number),
        JsonValue::Str(text) => encode_json_string(text),
        JsonValue::Array(items) => {
            let encoded: Vec<String> = items.iter().map(encode_json).collect();
            format!("[{}]", encoded.join(","))
        }
        JsonValue::Object(entries) => {
            let mut parts: Vec<String> = Vec::with_capacity(entries.len());
            for (key, item) in entries {
                let pair = format!("{}:{}", encode_json_string(key), encode_json(item));
                parts.push(pair);
            }
            format!("{{{}}}", parts.join(","))
        }
    }
}

fn encode_float(value: f64) -> String {
    let mut text = format!("{value:?}");
    if !text.contains('.') && !text.contains('e') && !text.contains('E') {
        text.push_str(".0");
    }
    text
}

fn encode_json_string(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 2);
    out.push('"');
    for ch in text.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\u{8}' => out.push_str("\\b"),
            '\u{c}' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            ch if (ch as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", ch as u32)),
            ch => out.push(ch),
        }
    }
    out.push('"');
    out
}
