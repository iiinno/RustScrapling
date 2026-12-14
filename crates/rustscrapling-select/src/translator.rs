//! `scrapling.core.translator.css_to_xpath`: CSS to XPath translation with
//! the `cssselect.HTMLTranslator` rules Scrapling exposes.
//!
//! Scrapling's translator is `cssselect.HTMLTranslator` plus the Parsel-style
//! pseudo-elements `::text` and `::attr(name)`, always with the
//! `descendant-or-self::` prefix. This module ports that translator: the
//! tokenizer, the selector parser and the XPath expression builder keep the
//! upstream control flow, so the generated strings are identical.
//!
//! The reference is cssselect 1.5.0, the version the Scrapling v0.5 pin
//! (`cssselect>=1.5.0`) was written against and the output format the rest of
//! this crate already produces. `oracle/css_to_xpath_oracle.py` records the
//! pinned output in `fixtures/oracle/css_to_xpath/expected.json` and
//! `tests/css_to_xpath_oracle.rs` compares it with this implementation.
//!
//! Constructs cssselect rejects are typed errors here: syntax errors keep
//! `SelectError::Syntax` (upstream `SelectorSyntaxError`) and expression
//! errors keep `SelectError::Type` (upstream `ExpressionError`). Nothing is
//! guessed.
//!
//! Known deltas, all outside what cssselect can express as XPath:
//!
//! * `:nth-child()` series are parsed as `i64`; cssselect uses Python's
//!   arbitrary precision integers.
//! * A numeric escape for a lone surrogate (`\d800`) becomes U+FFFD, because
//!   Rust strings cannot hold it (cssselect 1.6 makes it U+FFFD too).
//! * Nesting deeper than `MAX_NESTING` is rejected instead of exhausting the
//!   stack.

use crate::cache::{BoundedStrCache, MAX_ENTRIES};
use crate::{syntax, Result, SelectError};
use std::cell::RefCell;

/// Maximum selector nesting (`:not(:is(...))`, `:has(...)` and friends).
///
/// Upstream recurses until Python's recursion limit, so the exact depth is
/// interpreter state rather than part of the contract. A fixed limit keeps a
/// hostile selector from exhausting the stack.
const MAX_NESTING: usize = 64;

// ---------------------------------------------------------------- tokenizer

#[derive(Debug, Clone, PartialEq)]
enum Token {
    Ident(String),
    Hash(String),
    Str(String),
    Space,
    Number(String),
    Delim(char),
    Eof,
}

impl Token {
    fn is_delim(&self, delimiter: char) -> bool {
        matches!(self, Token::Delim(found) if *found == delimiter)
    }

    fn value(&self) -> String {
        match self {
            Token::Ident(value) | Token::Hash(value) | Token::Str(value) | Token::Number(value) => {
                value.clone()
            }
            Token::Delim(delimiter) => delimiter.to_string(),
            Token::Space => " ".to_string(),
            Token::Eof => String::new(),
        }
    }
}

fn describe(token: &Token) -> String {
    match token {
        Token::Ident(value) => format!("IDENT {:?}", value),
        Token::Hash(value) => format!("HASH {:?}", value),
        Token::Str(value) => format!("STRING {:?}", value),
        Token::Space => "whitespace".to_string(),
        Token::Number(value) => format!("NUMBER {:?}", value),
        Token::Delim(delimiter) => format!("{:?}", delimiter),
        Token::Eof => "end of selector".to_string(),
    }
}

fn is_css_whitespace(character: char) -> bool {
    matches!(character, ' ' | '\t' | '\r' | '\n' | '\u{c}')
}

/// `nmstart`: `[_a-z]|escape|nonascii`, ASCII-case-insensitive.
fn is_name_start(character: char) -> bool {
    character == '_' || character.is_ascii_alphabetic() || !character.is_ascii()
}

/// `nmchar`: `[_a-z0-9-]|escape|nonascii`, ASCII-case-insensitive.
fn is_name_char(character: char) -> bool {
    character == '_'
        || character == '-'
        || character.is_ascii_alphanumeric()
        || !character.is_ascii()
}

/// End index of a CSS escape starting at `start`, if one starts there.
///
/// `escape = unicode_escape | \\[^\n\r\f0-9a-f]`, where `unicode_escape` is
/// `\\([0-9a-f]{1,6})(?:\r\n|[ \n\r\t\f])?`.
fn scan_escape(chars: &[char], start: usize) -> Option<usize> {
    if chars.get(start) != Some(&'\\') {
        return None;
    }
    let next = *chars.get(start + 1)?;
    if next.is_ascii_hexdigit() {
        let mut end = start + 1;
        let mut digits = 0;
        while digits < 6 && chars.get(end).is_some_and(|c| c.is_ascii_hexdigit()) {
            end += 1;
            digits += 1;
        }
        if chars.get(end) == Some(&'\r') && chars.get(end + 1) == Some(&'\n') {
            end += 2;
        } else if chars.get(end).is_some_and(|c| is_css_whitespace(*c)) {
            end += 1;
        }
        return Some(end);
    }
    if matches!(next, '\n' | '\r' | '\u{c}') {
        return None;
    }
    Some(start + 2)
}

/// Read one `unicode_escape` at `start`, returning the character it denotes.
fn read_unicode_escape(chars: &[char], start: usize) -> Option<(char, usize)> {
    if chars.get(start) != Some(&'\\') {
        return None;
    }
    let mut end = start + 1;
    let mut value: u32 = 0;
    let mut digits = 0;
    while digits < 6 {
        match chars.get(end) {
            Some(c) if c.is_ascii_hexdigit() => {
                value = value * 16 + c.to_digit(16)?;
                end += 1;
                digits += 1;
            }
            _ => break,
        }
    }
    if digits == 0 {
        return None;
    }
    if chars.get(end) == Some(&'\r') && chars.get(end + 1) == Some(&'\n') {
        end += 2;
    } else if chars.get(end).is_some_and(|c| is_css_whitespace(*c)) {
        end += 1;
    }
    let character = char::from_u32(value).unwrap_or('\u{fffd}');
    Some((character, end))
}

/// cssselect's `unescape_ident` / string unescaping: unicode escapes first,
/// then simple escapes over the result (which is why `\5c 41` turns into `A`).
fn unescape(chars: &[char]) -> String {
    let mut first = Vec::with_capacity(chars.len());
    let mut position = 0;
    while position < chars.len() {
        if chars[position] == '\\' {
            if let Some((character, end)) = read_unicode_escape(chars, position) {
                first.push(character);
                position = end;
                continue;
            }
        }
        first.push(chars[position]);
        position += 1;
    }
    let mut out = String::new();
    let mut position = 0;
    while position < first.len() {
        if first[position] == '\\' && position + 1 < first.len() && first[position + 1] != '\n' {
            out.push(first[position + 1]);
            position += 2;
            continue;
        }
        out.push(first[position]);
        position += 1;
    }
    out
}

fn scan_ident(chars: &[char], start: usize) -> Option<usize> {
    let mut end = start;
    if chars.get(end) == Some(&'-') {
        end += 1;
    }
    match chars.get(end) {
        Some(c) if is_name_start(*c) => end += 1,
        Some(&'\\') => end = scan_escape(chars, end)?,
        _ => return None,
    }
    loop {
        match chars.get(end) {
            Some(c) if is_name_char(*c) => end += 1,
            Some(&'\\') => end = scan_escape(chars, end)?,
            _ => break,
        }
    }
    Some(end)
}

fn scan_hash(chars: &[char], start: usize) -> Option<usize> {
    if chars.get(start) != Some(&'#') {
        return None;
    }
    let mut end = start + 1;
    let mut chars_seen = 0;
    loop {
        match chars.get(end) {
            Some(c) if is_name_char(*c) => {
                end += 1;
                chars_seen += 1;
            }
            Some(&'\\') => {
                end = scan_escape(chars, end)?;
                chars_seen += 1;
            }
            _ => break,
        }
    }
    if chars_seen == 0 {
        None
    } else {
        Some(end)
    }
}

fn scan_number(chars: &[char], start: usize) -> Option<usize> {
    let mut end = start;
    if matches!(chars.get(end), Some(&'+') | Some(&'-')) {
        end += 1;
    }
    let integer_start = end;
    while chars.get(end).is_some_and(|c| c.is_ascii_digit()) {
        end += 1;
    }
    let integer_digits = end - integer_start;
    if chars.get(end) == Some(&'.') {
        let mut fraction = end + 1;
        while chars.get(fraction).is_some_and(|c| c.is_ascii_digit()) {
            fraction += 1;
        }
        if fraction > end + 1 {
            return Some(fraction);
        }
    }
    if integer_digits > 0 {
        Some(end)
    } else {
        None
    }
}

/// End index and value of a quoted string starting at `start`.
fn scan_string(chars: &[char], start: usize) -> Result<(String, usize)> {
    let quote = chars[start];
    let mut raw: Vec<char> = Vec::new();
    let mut position = start + 1;
    loop {
        match chars.get(position) {
            None => return syntax(format!("Unclosed string at {start}")),
            Some(&character) if character == quote => {
                position += 1;
                break;
            }
            Some(&('\n' | '\r' | '\u{c}')) => return syntax(format!("Invalid string at {start}")),
            Some(&'\\') => match chars.get(position + 1) {
                // `string_escape` accepts a line continuation, which is
                // dropped instead of unescaped.
                Some('\n') => position += 2,
                Some('\r') => {
                    position += if chars.get(position + 2) == Some(&'\n') {
                        3
                    } else {
                        2
                    }
                }
                Some('\u{c}') => position += 2,
                _ => match scan_escape(chars, position) {
                    Some(end) => {
                        raw.extend_from_slice(&chars[position..end]);
                        position = end;
                    }
                    None => return syntax(format!("Invalid string at {start}")),
                },
            },
            Some(&character) => {
                raw.push(character);
                position += 1;
            }
        }
    }
    Ok((unescape(&raw), position))
}

fn tokenize(query: &str) -> Result<Vec<Token>> {
    let chars: Vec<char> = query.chars().collect();
    let mut tokens = Vec::new();
    let mut position = 0;
    while position < chars.len() {
        let character = chars[position];
        if is_css_whitespace(character) {
            while position < chars.len() && is_css_whitespace(chars[position]) {
                position += 1;
            }
            tokens.push(Token::Space);
            continue;
        }
        if let Some(end) = scan_ident(&chars, position) {
            tokens.push(Token::Ident(unescape(&chars[position..end])));
            position = end;
            continue;
        }
        if let Some(end) = scan_hash(&chars, position) {
            tokens.push(Token::Hash(unescape(&chars[position + 1..end])));
            position = end;
            continue;
        }
        if character == '\'' || character == '"' {
            let (value, end) = scan_string(&chars, position)?;
            tokens.push(Token::Str(value));
            position = end;
            continue;
        }
        if let Some(end) = scan_number(&chars, position) {
            tokens.push(Token::Number(
                chars[position..end].iter().copied().collect(),
            ));
            position = end;
            continue;
        }
        if character == '/' && chars.get(position + 1) == Some(&'*') {
            let mut end = position + 2;
            let mut close = None;
            while end + 1 < chars.len() {
                if chars[end] == '*' && chars[end + 1] == '/' {
                    close = Some(end + 2);
                    break;
                }
                end += 1;
            }
            position = close.unwrap_or(chars.len());
            continue;
        }
        tokens.push(Token::Delim(character));
        position += 1;
    }
    tokens.push(Token::Eof);
    Ok(tokens)
}

// ------------------------------------------------------------------- parser

#[derive(Debug, Clone, PartialEq)]
enum PseudoElement {
    Simple(String),
    Functional(String, Vec<Token>),
}

impl PseudoElement {
    fn label(&self) -> String {
        match self {
            PseudoElement::Simple(name) => format!("::{}", name),
            PseudoElement::Functional(name, _) => format!("::{}()", name),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum AttrOp {
    Exists,
    Equals,
    Includes,
    DashMatch,
    Prefix,
    Suffix,
    Substring,
    Different,
}

#[derive(Debug, Clone, PartialEq)]
enum Tree {
    Element {
        namespace: Option<String>,
        element: Option<String>,
    },
    Hash(Box<Tree>, String),
    Class(Box<Tree>, String),
    Pseudo(Box<Tree>, String),
    Function(Box<Tree>, String, Vec<Token>),
    Attrib(Box<Tree>, Option<String>, String, AttrOp, Option<String>),
    Negation(Box<Tree>, Box<Tree>),
    /// `:has()`: the combinator of the relative selector and its tree.
    Relation(Box<Tree>, char, Box<Tree>),
    Matching(Box<Tree>, Vec<Tree>),
    SpecificityAdjustment(Box<Tree>, Vec<Tree>),
    /// A combinator between two selectors: `' '`, `'>'`, `'+'` or `'~'`.
    Combined(Box<Tree>, char, Box<Tree>),
}

struct Parser {
    tokens: Vec<Token>,
    position: usize,
}

impl Parser {
    fn new(tokens: Vec<Token>) -> Self {
        Self {
            tokens,
            position: 0,
        }
    }

    fn peek(&self) -> Token {
        self.tokens
            .get(self.position)
            .cloned()
            .unwrap_or(Token::Eof)
    }

    fn bump(&mut self) -> Token {
        let token = self.peek();
        if self.position + 1 < self.tokens.len() {
            self.position += 1;
        }
        token
    }

    fn skip_whitespace(&mut self) {
        while self.peek() == Token::Space {
            self.bump();
        }
    }

    fn next_ident(&mut self) -> Result<String> {
        match self.bump() {
            Token::Ident(value) => Ok(value),
            other => syntax(format!("Expected ident, got {}", describe(&other))),
        }
    }

    /// `None` is the `*` of a universal selector.
    fn next_ident_or_star(&mut self) -> Result<Option<String>> {
        match self.bump() {
            Token::Ident(value) => Ok(Some(value)),
            Token::Delim('*') => Ok(None),
            other => syntax(format!("Expected ident or '*', got {}", describe(&other))),
        }
    }

    fn parse_group(&mut self) -> Result<Vec<(Tree, Option<PseudoElement>)>> {
        self.skip_whitespace();
        let mut selectors = Vec::new();
        loop {
            selectors.push(self.parse_selector()?);
            if self.peek().is_delim(',') {
                self.bump();
                self.skip_whitespace();
            } else {
                break;
            }
        }
        Ok(selectors)
    }

    fn parse_selector(&mut self) -> Result<(Tree, Option<PseudoElement>)> {
        let (mut result, mut pseudo_element) = self.parse_simple_selector(false, false, 0)?;
        loop {
            self.skip_whitespace();
            let peek = self.peek();
            if peek == Token::Eof || peek.is_delim(',') {
                break;
            }
            if let Some(element) = &pseudo_element {
                return syntax(format!(
                    "Got pseudo-element {} not at the end of a selector",
                    element.label()
                ));
            }
            let combinator = match peek {
                Token::Delim(delimiter) if matches!(delimiter, '+' | '>' | '~') => {
                    self.bump();
                    self.skip_whitespace();
                    delimiter
                }
                _ => ' ',
            };
            let (next, next_pseudo_element) = self.parse_simple_selector(false, false, 0)?;
            result = Tree::Combined(Box::new(result), combinator, Box::new(next));
            pseudo_element = next_pseudo_element;
        }
        Ok((result, pseudo_element))
    }

    fn parse_simple_selector(
        &mut self,
        inside_negation: bool,
        inside_selector_list: bool,
        depth: usize,
    ) -> Result<(Tree, Option<PseudoElement>)> {
        if depth > MAX_NESTING {
            return syntax("css_to_xpath: selector nesting is too deep");
        }
        self.skip_whitespace();
        let selector_start = self.position;
        let (namespace, element) = match self.peek() {
            Token::Ident(_) => {
                let namespace = match self.bump() {
                    Token::Ident(value) => value,
                    other => return syntax(format!("Expected ident, got {}", describe(&other))),
                };
                if self.peek().is_delim('|') {
                    self.bump();
                    let element = self.next_ident_or_star()?;
                    (Some(namespace), element)
                } else {
                    (None, Some(namespace))
                }
            }
            Token::Delim('*') => {
                self.bump();
                if self.peek().is_delim('|') {
                    self.bump();
                    let element = self.next_ident_or_star()?;
                    (None, element)
                } else {
                    (None, None)
                }
            }
            _ => (None, None),
        };
        let mut result = Tree::Element { namespace, element };
        let mut pseudo_element: Option<PseudoElement> = None;
        loop {
            let peek = self.peek();
            let stop = match &peek {
                Token::Space | Token::Eof => true,
                Token::Delim(delimiter) => {
                    matches!(*delimiter, ',' | '+' | '>' | '~')
                        || (inside_negation && *delimiter == ')')
                }
                _ => false,
            };
            if stop {
                break;
            }
            if pseudo_element.is_some() {
                return syntax("Got pseudo-element not at the end of a selector");
            }
            match peek {
                Token::Hash(_) => {
                    let value = match self.bump() {
                        Token::Hash(value) => value,
                        other => return syntax(format!("Expected hash, got {}", describe(&other))),
                    };
                    result = Tree::Hash(Box::new(result), value);
                }
                Token::Delim('.') => {
                    self.bump();
                    let name = self.next_ident()?;
                    result = Tree::Class(Box::new(result), name);
                }
                Token::Delim('|') => {
                    // The explicit "no namespace" syntax, only valid at the
                    // very start of a compound selector.
                    if self.position != selector_start {
                        return syntax("Expected selector, got |");
                    }
                    self.bump();
                    let element = self.next_ident_or_star()?;
                    result = Tree::Element {
                        namespace: None,
                        element,
                    };
                }
                Token::Delim('[') => {
                    self.bump();
                    result = self.parse_attrib(result)?;
                }
                Token::Delim(':') => {
                    self.bump();
                    if self.peek().is_delim(':') {
                        self.bump();
                        let name = self.next_ident()?.to_ascii_lowercase();
                        if self.peek().is_delim('(') {
                            self.bump();
                            let arguments = self.parse_arguments()?;
                            pseudo_element = Some(PseudoElement::Functional(name, arguments));
                        } else {
                            pseudo_element = Some(PseudoElement::Simple(name));
                        }
                        continue;
                    }
                    let ident = self.next_ident()?;
                    let name = ident.to_ascii_lowercase();
                    if matches!(
                        name.as_str(),
                        "first-line" | "first-letter" | "before" | "after"
                    ) {
                        // CSS 2.1 pseudo-elements may keep a single colon.
                        pseudo_element = Some(PseudoElement::Simple(name));
                        continue;
                    }
                    if !self.peek().is_delim('(') {
                        if name == "scope" {
                            // `:scope` is only supported at the start of a
                            // selector, i.e. not inside `:is()` and not after
                            // anything but a comma.
                            let mut preceding = selector_start;
                            while preceding > 0 && self.tokens[preceding - 1] == Token::Space {
                                preceding -= 1;
                            }
                            let after_comma =
                                preceding > 0 && self.tokens[preceding - 1].is_delim(',');
                            if inside_selector_list || (preceding > 0 && !after_comma) {
                                return syntax(
                                    "Got pseudo-class \":scope\" not at the start of a selector",
                                );
                            }
                        }
                        result = Tree::Pseudo(Box::new(result), name);
                        continue;
                    }
                    self.bump();
                    self.skip_whitespace();
                    match name.as_str() {
                        "not" => {
                            if inside_selector_list {
                                return syntax(
                                    ":not() is not supported inside :is(), :where() and :matches()",
                                );
                            }
                            if inside_negation {
                                return syntax("Got nested :not()");
                            }
                            let (argument, argument_pseudo_element) =
                                self.parse_simple_selector(true, false, depth + 1)?;
                            self.skip_whitespace();
                            let next = self.bump();
                            if let Some(element) = argument_pseudo_element {
                                return syntax(format!(
                                    "Got pseudo-element {} inside :not()",
                                    element.label()
                                ));
                            }
                            if !next.is_delim(')') {
                                return syntax(format!("Expected ')', got {}", describe(&next)));
                            }
                            result = Tree::Negation(Box::new(result), Box::new(argument));
                        }
                        "has" => {
                            let (combinator, subselector) =
                                self.parse_relative_selector(depth + 1)?;
                            result =
                                Tree::Relation(Box::new(result), combinator, Box::new(subselector));
                        }
                        "matches" | "is" => {
                            let selectors = self.parse_simple_selector_arguments(depth + 1)?;
                            result = Tree::Matching(Box::new(result), selectors);
                        }
                        "where" => {
                            let selectors = self.parse_simple_selector_arguments(depth + 1)?;
                            result = Tree::SpecificityAdjustment(Box::new(result), selectors);
                        }
                        _ => {
                            let arguments = self.parse_arguments()?;
                            result = Tree::Function(Box::new(result), name, arguments);
                        }
                    }
                }
                other => return syntax(format!("Expected selector, got {}", describe(&other))),
            }
        }
        if self.position == selector_start {
            return syntax(format!("Expected selector, got {}", describe(&self.peek())));
        }
        Ok((result, pseudo_element))
    }

    /// Arguments of a functional pseudo-class: idents, strings, numbers and
    /// the `+`/`-` of the `an+b` microsyntax.
    fn parse_arguments(&mut self) -> Result<Vec<Token>> {
        let mut arguments = Vec::new();
        loop {
            self.skip_whitespace();
            let next = self.bump();
            let is_argument = matches!(
                &next,
                Token::Ident(_)
                    | Token::Str(_)
                    | Token::Number(_)
                    | Token::Delim('+')
                    | Token::Delim('-')
            );
            if is_argument {
                arguments.push(next);
                continue;
            }
            if next.is_delim(')') {
                return Ok(arguments);
            }
            return syntax(format!("Expected an argument, got {}", describe(&next)));
        }
    }

    fn parse_relative_selector(&mut self, depth: usize) -> Result<(char, Tree)> {
        self.skip_whitespace();
        let mut next = self.bump();
        let combinator = match &next {
            Token::Delim(delimiter) if matches!(*delimiter, '+' | '>' | '~') => *delimiter,
            _ => ' ',
        };
        if combinator != ' ' {
            self.skip_whitespace();
            next = self.bump();
        }
        let mut collected: Vec<Token> = Vec::new();
        let mut seen_whitespace = false;
        loop {
            match &next {
                Token::Space => seen_whitespace = true,
                Token::Ident(_) | Token::Delim('.') | Token::Delim('*') => {
                    if seen_whitespace {
                        return syntax(format!("Expected an argument, got {}", describe(&next)));
                    }
                    collected.push(next.clone());
                }
                Token::Delim(')') => break,
                other => return syntax(format!("Expected an argument, got {}", describe(other))),
            }
            next = self.bump();
        }
        collected.push(Token::Eof);
        let mut sub = Parser::new(collected);
        let (tree, _) = sub.parse_simple_selector(false, false, depth)?;
        Ok((combinator, tree))
    }

    fn parse_simple_selector_arguments(&mut self, depth: usize) -> Result<Vec<Tree>> {
        let mut arguments = Vec::new();
        loop {
            let (result, pseudo_element) = self.parse_simple_selector(true, true, depth)?;
            if let Some(element) = pseudo_element {
                return syntax(format!(
                    "Got pseudo-element {} inside a function",
                    element.label()
                ));
            }
            self.skip_whitespace();
            let next = self.bump();
            if next.is_delim(',') {
                self.skip_whitespace();
                arguments.push(result);
            } else if next.is_delim(')') {
                arguments.push(result);
                break;
            } else {
                return syntax(format!("Expected an argument, got {}", describe(&next)));
            }
        }
        Ok(arguments)
    }

    fn parse_attrib(&mut self, selector: Tree) -> Result<Tree> {
        self.skip_whitespace();
        let mut attrib = self.next_ident_or_star()?;
        if attrib.is_none() && !self.peek().is_delim('|') {
            return syntax(format!("Expected '|', got {}", describe(&self.peek())));
        }
        let mut namespace: Option<String> = None;
        let mut operator: Option<AttrOp> = None;
        if self.peek().is_delim('|') {
            self.bump();
            if self.peek().is_delim('=') {
                self.bump();
                operator = Some(AttrOp::DashMatch);
            } else {
                namespace = attrib.take();
                attrib = Some(self.next_ident()?);
            }
        }
        if operator.is_none() {
            self.skip_whitespace();
            let next = self.bump();
            if next.is_delim(']') {
                let name = match attrib {
                    Some(name) => name,
                    None => return syntax("Expected an attribute name"),
                };
                return Ok(Tree::Attrib(
                    Box::new(selector),
                    namespace,
                    name,
                    AttrOp::Exists,
                    None,
                ));
            }
            if next.is_delim('=') {
                operator = Some(AttrOp::Equals);
            } else {
                let delimiter = match next {
                    Token::Delim(delimiter) => delimiter,
                    other => return syntax(format!("Operator expected, got {}", describe(&other))),
                };
                let mapped = match delimiter {
                    '^' => AttrOp::Prefix,
                    '$' => AttrOp::Suffix,
                    '*' => AttrOp::Substring,
                    '~' => AttrOp::Includes,
                    '|' => AttrOp::DashMatch,
                    '!' => AttrOp::Different,
                    _ => return syntax(format!("Operator expected, got {:?}", delimiter)),
                };
                if !self.peek().is_delim('=') {
                    return syntax(format!("Operator expected, got {}", describe(&self.peek())));
                }
                self.bump();
                operator = Some(mapped);
            }
        }
        self.skip_whitespace();
        let value = match self.bump() {
            Token::Ident(value) | Token::Str(value) => value,
            other => {
                return syntax(format!(
                    "Expected string or ident, got {}",
                    describe(&other)
                ))
            }
        };
        self.skip_whitespace();
        let next = self.bump();
        if !next.is_delim(']') {
            return syntax(format!("Expected ']', got {}", describe(&next)));
        }
        let name = match attrib {
            Some(name) => name,
            None => return syntax("Expected an attribute name"),
        };
        Ok(Tree::Attrib(
            Box::new(selector),
            namespace,
            name,
            operator.unwrap_or(AttrOp::Exists),
            Some(value),
        ))
    }
}

/// Multiple selectors in a `:nth-*()` series.
fn parse_series(arguments: &[Token]) -> Option<(i64, i64)> {
    if arguments.iter().any(|token| matches!(token, Token::Str(_))) {
        return None;
    }
    let text: String = arguments
        .iter()
        .map(|token| token.value())
        .collect::<String>();
    let text = text.trim().to_ascii_lowercase();
    match text.as_str() {
        "odd" => return Some((2, 1)),
        "even" => return Some((2, 0)),
        "n" => return Some((1, 0)),
        _ => {}
    }
    match text.split_once('n') {
        None => text.parse::<i64>().ok().map(|b| (0, b)),
        Some((a_part, b_part)) => {
            let a = match a_part {
                "" | "+" => 1,
                "-" => -1,
                other => other.parse::<i64>().ok()?,
            };
            let b = if b_part.is_empty() {
                0
            } else {
                b_part.parse::<i64>().ok()?
            };
            Some((a, b))
        }
    }
}

// --------------------------------------------------------------- translator

/// cssselect's `is_safe_name`: usable as an XPath name test.
fn is_safe_name(name: &str) -> bool {
    let mut characters = name.chars();
    let first = characters.next();
    if !matches!(first, Some(character) if character.is_ascii_alphabetic() || character == '_') {
        return false;
    }
    characters
        .all(|character| character.is_ascii_alphanumeric() || matches!(character, '_' | '.' | '-'))
}

/// `is_non_whitespace`: non-empty and without any CSS whitespace.
fn is_non_whitespace(value: &str) -> bool {
    !value.is_empty() && !value.chars().any(is_css_whitespace)
}

/// One `concat()` argument: the quoting cssselect picks per piece.
fn quote_piece(piece: &str) -> String {
    if piece.contains('\'') {
        format!("\"{}\"", piece)
    } else {
        format!("'{}'", piece)
    }
}

/// cssselect's `xpath_literal`.
fn xpath_literal(value: &str) -> String {
    if !value.contains('\'') {
        return format!("'{}'", value);
    }
    if !value.contains('"') {
        return format!("\"{}\"", value);
    }
    let bytes = value.as_bytes();
    let mut pieces: Vec<String> = Vec::new();
    let mut start = 0;
    let mut position = 0;
    while position < bytes.len() {
        if bytes[position] == b'\'' {
            if start < position {
                pieces.push(quote_piece(&value[start..position]));
            }
            let mut end = position;
            while end < bytes.len() && bytes[end] == b'\'' {
                end += 1;
            }
            pieces.push(quote_piece(&value[position..end]));
            position = end;
            start = end;
        } else {
            position += 1;
        }
    }
    if start < bytes.len() {
        pieces.push(quote_piece(&value[start..]));
    }
    format!("concat({})", pieces.join(","))
}

#[derive(Debug, Clone)]
struct XPathExpr {
    path: String,
    element: String,
    condition: String,
    textnode: bool,
    attribute: Option<String>,
}

impl XPathExpr {
    fn new() -> Self {
        Self {
            path: String::new(),
            element: "*".to_string(),
            condition: String::new(),
            textnode: false,
            attribute: None,
        }
    }

    fn with_element(element: &str) -> Self {
        Self {
            element: element.to_string(),
            ..Self::new()
        }
    }

    fn add_condition(&mut self, condition: &str) {
        if self.condition.is_empty() {
            self.condition = condition.to_string();
        } else {
            self.condition = format!("({}) and ({})", self.condition, condition);
        }
    }

    fn add_name_test(&mut self) {
        if self.element == "*" {
            return;
        }
        let mut parts = self.element.splitn(2, ':');
        let prefix = parts.next().unwrap_or("");
        let local = parts.next();
        let node_test = is_safe_name(prefix)
            && match local {
                None => true,
                Some(local) => local == "*" || is_safe_name(local),
            };
        let condition = if node_test {
            format!("self::{}", self.element)
        } else {
            format!("name() = {}", xpath_literal(&self.element))
        };
        self.add_condition(&condition);
        self.element = "*".to_string();
    }

    fn join(&mut self, combiner: &str, other: &XPathExpr) {
        let mut path = format!("{}{}", self.render(), combiner);
        if other.path != "*/" {
            path.push_str(&other.path);
        }
        self.path = path;
        self.element = other.element.clone();
        self.condition = other.condition.clone();
        self.textnode = other.textnode;
        self.attribute = other.attribute.clone();
    }

    /// Scrapling's `XPathExpr.__str__`, including `::text` / `::attr()`.
    fn render(&self) -> String {
        let mut path = format!("{}{}", self.path, self.element);
        if !self.condition.is_empty() {
            path = format!("{}[{}]", path, self.condition);
        }
        if self.textnode {
            if path == "*" {
                path = "text()".to_string();
            } else if path.ends_with("::*/*") {
                path.truncate(path.len() - 3);
                path.push_str("text()");
            } else {
                path.push_str("/text()");
            }
        }
        if let Some(attribute) = &self.attribute {
            if path.ends_with("::*/*") {
                path.truncate(path.len() - 2);
            }
            path.push_str(&format!("/@{}", attribute));
        }
        path
    }
}

fn xpath_element(namespace: Option<&str>, element: Option<&str>) -> XPathExpr {
    let mut name = match element {
        Some(element) => element.to_string(),
        None => "*".to_string(),
    };
    let mut safe = match element {
        Some(element) => is_safe_name(element),
        None => true,
    };
    if element.is_some() {
        // HTMLTranslator lower-cases element names unless it was built with
        // `xhtml=True`; Scrapling always uses the HTML translator.
        name = name.to_lowercase();
    }
    if let Some(namespace) = namespace {
        name = format!("{}:{}", namespace, name);
        safe = safe && is_safe_name(namespace);
    }
    let mut xpath = XPathExpr::with_element(&name);
    if !safe {
        let literal = xpath_literal(&name);
        xpath.add_condition(&format!("name() = {}", literal));
        xpath.element = "*".to_string();
    }
    xpath
}

fn check_of_type(xpath: &XPathExpr, pseudo: &str) -> Result<()> {
    let element = &xpath.element;
    if element == "*" || element.ends_with(":*") {
        return Err(SelectError::Type(format!(
            "{}:{} is not implemented",
            element.replace(':', "|"),
            pseudo
        )));
    }
    Ok(())
}

fn attribute_condition(
    xpath: &mut XPathExpr,
    namespace: Option<&str>,
    name: &str,
    operator: AttrOp,
    value: Option<&str>,
) {
    let name = name.to_lowercase();
    let mut safe = is_safe_name(&name);
    let mut full = name;
    if let Some(namespace) = namespace {
        full = format!("{}:{}", namespace, full);
        safe = safe && is_safe_name(namespace);
    }
    let attribute = if safe {
        format!("@{}", full)
    } else {
        format!("attribute::*[name() = {}]", xpath_literal(&full))
    };
    let value = value.unwrap_or("");
    match operator {
        AttrOp::Exists => xpath.add_condition(&attribute),
        AttrOp::Equals => xpath.add_condition(&format!("{} = {}", attribute, xpath_literal(value))),
        AttrOp::Different => {
            if !value.is_empty() {
                xpath.add_condition(&format!(
                    "not({}) or {} != {}",
                    attribute,
                    attribute,
                    xpath_literal(value)
                ));
            } else {
                xpath.add_condition(&format!("{} != {}", attribute, xpath_literal(value)));
            }
        }
        AttrOp::Includes => {
            if !value.is_empty() && is_non_whitespace(value) {
                xpath.add_condition(&format!(
                    "{} and contains(concat(' ', normalize-space({}), ' '), {})",
                    attribute,
                    attribute,
                    xpath_literal(&format!(" {} ", value))
                ));
            } else {
                xpath.add_condition("0");
            }
        }
        AttrOp::DashMatch => xpath.add_condition(&format!(
            "{} and ({} = {} or starts-with({}, {}))",
            attribute,
            attribute,
            xpath_literal(value),
            attribute,
            xpath_literal(&format!("{}-", value))
        )),
        AttrOp::Prefix => {
            if !value.is_empty() {
                xpath.add_condition(&format!(
                    "{} and starts-with({}, {})",
                    attribute,
                    attribute,
                    xpath_literal(value)
                ));
            } else {
                xpath.add_condition("0");
            }
        }
        AttrOp::Suffix => {
            if !value.is_empty() {
                let length = value.chars().count();
                xpath.add_condition(&format!(
                    "{} and substring({}, string-length({})-{}) = {}",
                    attribute,
                    attribute,
                    attribute,
                    length - 1,
                    xpath_literal(value)
                ));
            } else {
                xpath.add_condition("0");
            }
        }
        AttrOp::Substring => {
            if !value.is_empty() {
                xpath.add_condition(&format!(
                    "{} and contains({}, {})",
                    attribute,
                    attribute,
                    xpath_literal(value)
                ));
            } else {
                xpath.add_condition("0");
            }
        }
    }
}

fn pseudo(xpath: &mut XPathExpr, name: &str) -> Result<()> {
    match name {
        "root" => xpath.add_condition("not(parent::*)"),
        "scope" => {
            xpath.add_name_test();
            xpath.add_condition("position() = 1");
        }
        "first-child" => xpath.add_condition("count(preceding-sibling::*) = 0"),
        "last-child" => xpath.add_condition("count(following-sibling::*) = 0"),
        "first-of-type" => {
            check_of_type(xpath, "first-of-type")?;
            let element = xpath.element.clone();
            xpath.add_condition(&format!("count(preceding-sibling::{}) = 0", element));
        }
        "last-of-type" => {
            check_of_type(xpath, "last-of-type")?;
            let element = xpath.element.clone();
            xpath.add_condition(&format!("count(following-sibling::{}) = 0", element));
        }
        "only-child" => xpath
            .add_condition("count(preceding-sibling::*) = 0 and count(following-sibling::*) = 0"),
        "only-of-type" => {
            check_of_type(xpath, "only-of-type")?;
            let element = xpath.element.clone();
            xpath.add_condition(&format!(
                "count(preceding-sibling::{}) = 0 and count(following-sibling::{}) = 0",
                element, element
            ));
        }
        "empty" => xpath.add_condition("not(*) and not(string-length())"),
        "link" => {
            xpath.add_condition("@href and (name(.) = 'a' or name(.) = 'link' or name(.) = 'area')")
        }
        // CSS states an XPath 1.0 expression cannot observe.
        "visited" | "hover" | "active" | "focus" | "target" => xpath.add_condition("0"),
        "checked" => xpath.add_condition(
            "(@selected and name(.) = 'option') or \
             (@checked and (name(.) = 'input' or name(.) = 'command')\
             and (@type = 'checkbox' or @type = 'radio'))",
        ),
        "disabled" => xpath.add_condition(
            "
        (
            @disabled and
            (
                (name(.) = 'input' and @type != 'hidden') or
                name(.) = 'button' or
                name(.) = 'select' or
                name(.) = 'textarea' or
                name(.) = 'command' or
                name(.) = 'fieldset' or
                name(.) = 'optgroup' or
                name(.) = 'option'
            )
        ) or (
            (
                (name(.) = 'input' and @type != 'hidden') or
                name(.) = 'button' or
                name(.) = 'select' or
                name(.) = 'textarea'
            )
            and ancestor::fieldset[@disabled]
        )
        ",
        ),
        "enabled" => xpath.add_condition(
            "
        (
            @href and (
                name(.) = 'a' or
                name(.) = 'link' or
                name(.) = 'area'
            )
        ) or (
            (
                name(.) = 'command' or
                name(.) = 'fieldset' or
                name(.) = 'optgroup'
            )
            and not(@disabled)
        ) or (
            (
                (name(.) = 'input' and @type != 'hidden') or
                name(.) = 'button' or
                name(.) = 'select' or
                name(.) = 'textarea' or
                name(.) = 'keygen'
            )
            and not (@disabled or ancestor::fieldset[@disabled])
        ) or (
            name(.) = 'option' and not(
                @disabled or ancestor::optgroup[@disabled]
            )
        )
        ",
        ),
        other => {
            return Err(SelectError::Type(format!(
                "The pseudo-class :{} is unknown",
                other
            )))
        }
    }
    Ok(())
}

fn single_argument(arguments: &[Token], pseudo: &str) -> Result<String> {
    match arguments {
        [token] if matches!(token, Token::Str(_) | Token::Ident(_)) => Ok(token.value()),
        _ => Err(SelectError::Type(format!(
            "Expected a single string or ident for :{}()",
            pseudo
        ))),
    }
}

fn nth_child(
    xpath: &mut XPathExpr,
    arguments: &[Token],
    last: bool,
    add_name_test: bool,
) -> Result<()> {
    let (a, b) = parse_series(arguments)
        .ok_or_else(|| SelectError::Type("Invalid series for :nth-*()".to_string()))?;
    // An+B with a == 1 and b-1 <= 0 matches any number of siblings.
    let b_min_1 = b - 1;
    if a == 1 && b_min_1 <= 0 {
        return Ok(());
    }
    if a < 0 && b_min_1 < 0 {
        xpath.add_condition("0");
        return Ok(());
    }
    let node_test = if add_name_test {
        "*".to_string()
    } else {
        xpath.element.clone()
    };
    let siblings = if last {
        format!("count(following-sibling::{})", node_test)
    } else {
        format!("count(preceding-sibling::{})", node_test)
    };
    if a == 0 {
        xpath.add_condition(&format!("{} = {}", siblings, b_min_1));
        return Ok(());
    }
    let mut expressions: Vec<String> = Vec::new();
    if a > 0 {
        if b_min_1 > 0 {
            expressions.push(format!("{} >= {}", siblings, b_min_1));
        }
    } else {
        expressions.push(format!("{} <= {}", siblings, b_min_1));
    }
    if a.abs() != 1 {
        let mut left = siblings;
        let offset = (-b_min_1).rem_euclid(a.abs());
        if offset != 0 {
            left = format!("({} +{})", left, offset);
        }
        expressions.push(format!("{} mod {} = 0", left, a));
    }
    let joined = if expressions.len() > 1 {
        expressions
            .iter()
            .map(|expression| format!("({})", expression))
            .collect::<Vec<_>>()
            .join(" and ")
    } else {
        expressions.join(" and ")
    };
    xpath.add_condition(&joined);
    Ok(())
}

fn function(xpath: &mut XPathExpr, name: &str, arguments: &[Token]) -> Result<()> {
    match name {
        "nth-child" => nth_child(xpath, arguments, false, true),
        "nth-last-child" => nth_child(xpath, arguments, true, true),
        "nth-of-type" => {
            check_of_type(xpath, "nth-of-type()")?;
            nth_child(xpath, arguments, false, false)
        }
        "nth-last-of-type" => {
            check_of_type(xpath, "nth-last-of-type()")?;
            nth_child(xpath, arguments, true, false)
        }
        "contains" => {
            let value = single_argument(arguments, "contains")?;
            xpath.add_condition(&format!("contains(., {})", xpath_literal(&value)));
            Ok(())
        }
        "lang" => {
            let value = single_argument(arguments, "lang")?;
            // HTMLTranslator: inherited `lang`, matched as a prefix.
            xpath.add_condition(&format!(
                "ancestor-or-self::*[@lang][1][starts-with(concat(translate(@lang, \
                 'ABCDEFGHIJKLMNOPQRSTUVWXYZ', 'abcdefghijklmnopqrstuvwxyz'), '-'), {})]",
                xpath_literal(&format!("{}-", value.to_lowercase()))
            ));
            Ok(())
        }
        other => Err(SelectError::Type(format!(
            "The pseudo-class :{}() is unknown",
            other
        ))),
    }
}

fn selector_list_condition(xpath: &mut XPathExpr, selectors: &[Tree]) -> Result<()> {
    let mut condition = String::new();
    for selector in selectors {
        let mut expression = xpath_of(selector)?;
        if !expression.path.is_empty() {
            return Err(SelectError::Type(
                "Combined selectors are not supported inside :is(), :where() and :matches()"
                    .to_string(),
            ));
        }
        expression.add_name_test();
        if expression.condition.is_empty() {
            // This argument matches any element, so the list adds nothing.
            return Ok(());
        }
        condition = if condition.is_empty() {
            expression.condition
        } else {
            format!("({}) or ({})", condition, expression.condition)
        };
    }
    xpath.add_condition(&condition);
    Ok(())
}

fn combine(left: XPathExpr, combinator: char, right: XPathExpr) -> XPathExpr {
    let mut xpath = left;
    match combinator {
        '>' => {
            xpath.join("/", &right);
            xpath
        }
        '+' => {
            xpath.join("/following-sibling::", &right);
            xpath.add_name_test();
            xpath.add_condition("position() = 1");
            xpath
        }
        '~' => {
            xpath.join("/following-sibling::", &right);
            xpath
        }
        _ => {
            xpath.join("/descendant-or-self::*/", &right);
            xpath
        }
    }
}

fn xpath_simple(tree: &Tree) -> Result<XPathExpr> {
    match tree {
        Tree::Element { namespace, element } => {
            Ok(xpath_element(namespace.as_deref(), element.as_deref()))
        }
        Tree::Hash(inner, id) => {
            let mut xpath = xpath_of(inner)?;
            attribute_condition(&mut xpath, None, "id", AttrOp::Equals, Some(id));
            Ok(xpath)
        }
        Tree::Class(inner, name) => {
            let mut xpath = xpath_of(inner)?;
            attribute_condition(&mut xpath, None, "class", AttrOp::Includes, Some(name));
            Ok(xpath)
        }
        Tree::Pseudo(inner, name) => {
            let mut xpath = xpath_of(inner)?;
            pseudo(&mut xpath, name)?;
            Ok(xpath)
        }
        Tree::Function(inner, name, arguments) => {
            let mut xpath = xpath_of(inner)?;
            function(&mut xpath, name, arguments)?;
            Ok(xpath)
        }
        Tree::Attrib(inner, namespace, name, operator, value) => {
            let mut xpath = xpath_of(inner)?;
            attribute_condition(
                &mut xpath,
                namespace.as_deref(),
                name,
                *operator,
                value.as_deref(),
            );
            Ok(xpath)
        }
        Tree::Negation(inner, subselector) => {
            let mut xpath = xpath_of(inner)?;
            let mut sub = xpath_of(subselector)?;
            sub.add_name_test();
            if sub.condition.is_empty() {
                xpath.add_condition("0");
            } else {
                let condition = sub.condition.clone();
                xpath.add_condition(&format!("not({})", condition));
            }
            Ok(xpath)
        }
        Tree::Relation(inner, combinator, subselector) => {
            let mut xpath = xpath_of(inner)?;
            let right = xpath_of(subselector)?;
            match combinator {
                '>' => xpath.add_condition(&format!("./{}", right.render())),
                '+' => {
                    let mut sibling = right;
                    sibling.add_name_test();
                    sibling.add_condition("position() = 1");
                    xpath.add_condition(&format!("following-sibling::{}", sibling.render()));
                }
                '~' => xpath.add_condition(&format!("following-sibling::{}", right.render())),
                _ => xpath.add_condition(&format!("descendant::{}", right.render())),
            }
            Ok(xpath)
        }
        Tree::Matching(inner, selectors) => {
            let mut xpath = xpath_of(inner)?;
            selector_list_condition(&mut xpath, selectors)?;
            Ok(xpath)
        }
        Tree::SpecificityAdjustment(inner, selectors) => {
            let mut xpath = xpath_of(inner)?;
            selector_list_condition(&mut xpath, selectors)?;
            Ok(xpath)
        }
        Tree::Combined(..) => {
            unreachable!("xpath_of() flattens combined selectors")
        }
    }
}

/// Translate a selector tree. Combined selectors are flattened onto an
/// explicit stack so long chains do not grow the call stack.
fn xpath_of(tree: &Tree) -> Result<XPathExpr> {
    let mut spine: Vec<(char, &Tree)> = Vec::new();
    let mut current = tree;
    while let Tree::Combined(left, combinator, right) = current {
        spine.push((*combinator, right.as_ref()));
        current = left.as_ref();
    }
    let mut xpath = xpath_simple(current)?;
    for (combinator, right) in spine.into_iter().rev() {
        let right = xpath_of(right)?;
        xpath = combine(xpath, combinator, right);
    }
    Ok(xpath)
}

fn apply_pseudo_element(mut xpath: XPathExpr, pseudo_element: &PseudoElement) -> Result<XPathExpr> {
    match pseudo_element {
        PseudoElement::Simple(name) if name == "text" => {
            xpath.textnode = true;
            Ok(xpath)
        }
        PseudoElement::Simple(name) => Err(SelectError::Type(format!(
            "The pseudo-element ::{} is unknown",
            name
        ))),
        PseudoElement::Functional(name, arguments) if name == "attr" => {
            match arguments.as_slice() {
                [token] if matches!(token, Token::Str(_) | Token::Ident(_)) => {
                    xpath.attribute = Some(token.value());
                    Ok(xpath)
                }
                _ => Err(SelectError::Type(
                    "Expected a single string or ident for ::attr()".to_string(),
                )),
            }
        }
        PseudoElement::Functional(name, _) => Err(SelectError::Type(format!(
            "The functional pseudo-element ::{}() is unknown",
            name
        ))),
    }
}

thread_local! {
    static TRANSLATOR_CACHE: RefCell<BoundedStrCache<String>> =
        RefCell::new(BoundedStrCache::with_capacity(MAX_ENTRIES));
}

/// Translate a CSS selector list the way `cssselect.HTMLTranslator` does,
/// with the `descendant-or-self::` prefix Scrapling always uses and the
/// `::text` / `::attr(name)` pseudo-elements it adds.
pub fn css_to_xpath(query: &str) -> Result<String> {
    if let Some(hit) = TRANSLATOR_CACHE.with(|c| c.borrow().lookup(query).cloned()) {
        return Ok(hit);
    }
    let mut parser = Parser::new(tokenize(query)?);
    let selectors = parser.parse_group()?;
    let mut translated = Vec::with_capacity(selectors.len());
    for (tree, pseudo_element) in selectors {
        let mut xpath = xpath_of(&tree)?;
        if let Some(pseudo_element) = &pseudo_element {
            xpath = apply_pseudo_element(xpath, pseudo_element)?;
        }
        translated.push(format!("descendant-or-self::{}", xpath.render()));
    }
    let result = translated.join(" | ");
    TRANSLATOR_CACHE.with(|c| {
        c.borrow_mut().store_entry(query.to_owned(), result.clone());
    });
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn translate(query: &str) -> String {
        css_to_xpath(query).unwrap_or_else(|error| panic!("{query}: {error}"))
    }

    #[test]
    fn combinators_and_attributes_match_cssselect() {
        assert_eq!(translate("div > p"), "descendant-or-self::div/p");
        assert_eq!(
            translate("div + p"),
            "descendant-or-self::div/following-sibling::*[(self::p) and (position() = 1)]"
        );
        assert_eq!(
            translate("div ~ p"),
            "descendant-or-self::div/following-sibling::p"
        );
        assert_eq!(
            translate("a[href$='xy']"),
            "descendant-or-self::a[@href and substring(@href, string-length(@href)-1) = 'xy']"
        );
        assert_eq!(
            translate("a[href|='x']"),
            "descendant-or-self::a[@href and (@href = 'x' or starts-with(@href, 'x-'))]"
        );
        assert_eq!(
            translate("a[href!='x']"),
            "descendant-or-self::a[not(@href) or @href != 'x']"
        );
    }

    #[test]
    fn pseudo_classes_match_cssselect() {
        assert_eq!(
            translate("p:nth-child(3n)"),
            "descendant-or-self::p[(count(preceding-sibling::*) +1) mod 3 = 0]"
        );
        assert_eq!(
            translate("p:nth-child(-n+3)"),
            "descendant-or-self::p[count(preceding-sibling::*) <= 2]"
        );
        assert_eq!(
            translate("p:not(.a)"),
            "descendant-or-self::p[not(@class and contains(concat(' ', normalize-space(@class), ' '), ' a '))]"
        );
        assert_eq!(translate("div:has(> a)"), "descendant-or-self::div[./a]");
        assert_eq!(
            translate("p:contains(x)"),
            "descendant-or-self::p[contains(., 'x')]"
        );
        assert_eq!(translate("p:is(.a, .b)"),
            "descendant-or-self::p[(@class and contains(concat(' ', normalize-space(@class), ' '), ' a ')) or (@class and contains(concat(' ', normalize-space(@class), ' '), ' b '))]");
    }

    #[test]
    fn pseudo_elements_match_parsel() {
        assert_eq!(translate("p::text"), "descendant-or-self::p/text()");
        assert_eq!(translate("*::attr(href)"), "descendant-or-self::*/@href");
        assert_eq!(
            translate("div *::text"),
            "descendant-or-self::div/descendant-or-self::text()"
        );
    }

    #[test]
    fn unsupported_syntax_is_a_typed_error() {
        for query in [
            "",
            "p:visible",
            "p::before",
            "*:first-of-type",
            "p:not(a b)",
        ] {
            assert!(css_to_xpath(query).is_err(), "{query} should fail");
        }
        assert!(matches!(
            css_to_xpath("p:visible"),
            Err(SelectError::Type(_))
        ));
        assert!(matches!(css_to_xpath("p,"), Err(SelectError::Syntax(_))));
    }

    #[test]
    fn xpath_literal_escapes_quotes() {
        assert_eq!(xpath_literal("a"), "'a'");
        assert_eq!(xpath_literal("it's"), "\"it's\"");
        assert_eq!(xpath_literal("a'b\"c"), "concat('a',\"'\",'b\"c')");
    }
}
