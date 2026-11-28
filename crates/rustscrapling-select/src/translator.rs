//! `scrapling.core.translator.css_to_xpath`: CSS to XPath translation with
//! the `cssselect.HTMLTranslator` shape Scrapling exposes.
//!
//! The supported subset is the one Selector.css relies on upstream and whose
//! output is stable in cssselect: type/universal selectors, `#id`, `.class`,
//! attribute presence/equality/substring (`[a]`, `[a="v"]`, `[a*="v"]`), the
//! four combinators, selector unions and the `::text` / `::attr(name)`
//! pseudo-elements. Everything else (pseudo-classes, other attribute
//! operators, escapes, namespaces) returns a typed error instead of a
//! guessed XPath.

use crate::{syntax, Result, SelectError};

#[derive(Debug, Clone, Copy, PartialEq)]
enum Combinator {
    Descendant,
    Child,
    Adjacent,
    Sibling,
}

#[derive(Debug, Default)]
struct Compound {
    tag: Option<String>,
    universal: bool,
    conditions: Vec<String>,
    text: bool,
    attribute: Option<String>,
}

impl Compound {
    fn path(&self) -> String {
        let mut path = self.tag.clone().unwrap_or_else(|| "*".to_owned());
        if !self.conditions.is_empty() {
            path.push('[');
            path.push_str(&self.conditions.join(" and "));
            path.push(']');
        }
        path
    }
}

/// Translate a CSS selector list the way `cssselect.HTMLTranslator` does,
/// with the default `descendant-or-self::` prefix.
pub fn css_to_xpath(query: &str) -> Result<String> {
    let mut translated = Vec::new();
    for selector in split_commas(query)? {
        translated.push(translate_complex(&selector)?);
    }
    if translated.is_empty() {
        return syntax("empty CSS selector");
    }
    Ok(translated.join(" | "))
}

fn split_commas(query: &str) -> Result<Vec<String>> {
    let mut parts = Vec::new();
    let mut current = String::new();
    let mut depth = 0i32;
    let mut quote: Option<char> = None;
    for character in query.chars() {
        match quote {
            Some(open) => {
                current.push(character);
                if character == open {
                    quote = None;
                }
            }
            None => match character {
                '\'' | '"' => {
                    quote = Some(character);
                    current.push(character);
                }
                '(' | '[' => {
                    depth += 1;
                    current.push(character);
                }
                ')' | ']' => {
                    depth -= 1;
                    current.push(character);
                }
                ',' if depth == 0 => {
                    parts.push(current.trim().to_owned());
                    current.clear();
                }
                _ => current.push(character),
            },
        }
    }
    if quote.is_some() || depth != 0 {
        return syntax("unterminated string or bracket in CSS selector");
    }
    if !current.trim().is_empty() || parts.is_empty() {
        parts.push(current.trim().to_owned());
    }
    if parts.iter().any(|part| part.is_empty()) {
        return syntax("empty selector in CSS selector list");
    }
    Ok(parts)
}

fn translate_complex(selector: &str) -> Result<String> {
    let mut chars: Vec<char> = selector.chars().collect();
    let mut pos = 0usize;
    let mut compounds: Vec<(Combinator, Compound)> = Vec::new();
    let mut combinator = Combinator::Descendant;
    loop {
        while pos < chars.len() && chars[pos].is_whitespace() {
            pos += 1;
        }
        if pos >= chars.len() {
            break;
        }
        if !compounds.is_empty() {
            combinator = match chars[pos] {
                '>' => {
                    pos += 1;
                    Combinator::Child
                }
                '+' => {
                    pos += 1;
                    Combinator::Adjacent
                }
                '~' => {
                    pos += 1;
                    Combinator::Sibling
                }
                _ => Combinator::Descendant,
            };
            while pos < chars.len() && chars[pos].is_whitespace() {
                pos += 1;
            }
            if pos >= chars.len() {
                return syntax("CSS selector ends with a combinator");
            }
        }
        let compound = parse_compound(&mut chars, &mut pos)?;
        compounds.push((combinator, compound));
    }
    if compounds.is_empty() {
        return syntax("empty CSS selector");
    }

    let (_, first) = &compounds[0];
    let mut path = first.path();
    for (combinator, compound) in &compounds[1..] {
        match combinator {
            Combinator::Child => path.push('/'),
            Combinator::Descendant => path.push_str("/descendant-or-self::*/"),
            Combinator::Adjacent => path.push_str("/following-sibling::*[1]/self::"),
            Combinator::Sibling => path.push_str("/following-sibling::"),
        }
        path.push_str(&compound.path());
    }
    let (_, last) = compounds.last().expect("at least one compound");
    if last.text {
        path.push_str("/text()");
    }
    if let Some(name) = &last.attribute {
        path.push_str("/@");
        path.push_str(name);
    }
    Ok(format!("descendant-or-self::{path}"))
}

fn parse_compound(chars: &mut [char], pos: &mut usize) -> Result<Compound> {
    let mut compound = Compound::default();
    if *pos < chars.len() && chars[*pos] == '*' {
        compound.universal = true;
        *pos += 1;
    } else if *pos < chars.len() && is_ident_start(chars[*pos]) {
        compound.tag = Some(read_ident(chars, pos)?);
    }
    loop {
        if *pos >= chars.len() {
            break;
        }
        match chars[*pos] {
            '#' => {
                *pos += 1;
                let id = read_ident(chars, pos)?;
                compound
                    .conditions
                    .push(format!("@id = {}", xpath_literal(&id)));
            }
            '.' => {
                *pos += 1;
                let class = read_ident(chars, pos)?;
                compound.conditions.push(format!(
                    "@class and contains(concat(' ', normalize-space(@class), ' '), {})",
                    xpath_literal(&format!(" {class} "))
                ));
            }
            '[' => {
                *pos += 1;
                compound.conditions.push(read_attribute(chars, pos)?);
            }
            ':' => {
                *pos += 1;
                if *pos < chars.len() && chars[*pos] == ':' {
                    *pos += 1;
                    read_pseudo_element(chars, pos, &mut compound)?;
                    break;
                }
                return Err(SelectError::Type(
                    "css_to_xpath: pseudo-classes are not translated".to_owned(),
                ));
            }
            character if is_combinator(character) => break,
            other => {
                return Err(SelectError::Type(format!(
                    "css_to_xpath: unexpected character {other:?} in CSS selector"
                )));
            }
        }
    }
    let empty = compound.tag.is_none()
        && !compound.universal
        && compound.conditions.is_empty()
        && !compound.text;
    if empty {
        return Err(SelectError::Type(
            "css_to_xpath: empty compound selector".to_owned(),
        ));
    }
    Ok(compound)
}

fn read_ident(chars: &[char], pos: &mut usize) -> Result<String> {
    let start = *pos;
    while *pos < chars.len() && is_ident_char(chars[*pos]) {
        *pos += 1;
    }
    if start == *pos {
        return syntax("css_to_xpath: expected an identifier");
    }
    Ok(chars[start..*pos].iter().collect())
}

fn is_ident_start(character: char) -> bool {
    character.is_ascii_alphabetic() || character == '_' || !character.is_ascii()
}

fn is_ident_char(character: char) -> bool {
    character.is_ascii_alphanumeric()
        || character == '-'
        || character == '_'
        || !character.is_ascii()
}

fn is_combinator(character: char) -> bool {
    character.is_whitespace() || matches!(character, '>' | '+' | '~' | ',')
}

fn read_attribute(chars: &[char], pos: &mut usize) -> Result<String> {
    let name = read_ident(chars, pos)?;
    skip_spaces(chars, pos);
    if *pos >= chars.len() {
        return syntax("css_to_xpath: unterminated attribute selector");
    }
    let condition = match chars[*pos] {
        ']' => format!("@{name}"),
        '=' => {
            *pos += 1;
            skip_spaces(chars, pos);
            let value = read_string_or_ident(chars, pos)?;
            format!("@{name} = {}", xpath_literal(&value))
        }
        '*' => {
            *pos += 1;
            if *pos >= chars.len() || chars[*pos] != '=' {
                return Err(SelectError::Type(
                    "css_to_xpath: only the *= attribute operator is translated".to_owned(),
                ));
            }
            *pos += 1;
            skip_spaces(chars, pos);
            let value = read_string_or_ident(chars, pos)?;
            format!("contains(@{name}, {})", xpath_literal(&value))
        }
        other => {
            return Err(SelectError::Type(format!(
                "css_to_xpath: attribute operator {other:?} is not translated"
            )));
        }
    };
    skip_spaces(chars, pos);
    if *pos >= chars.len() || chars[*pos] != ']' {
        return syntax("css_to_xpath: unterminated attribute selector");
    }
    *pos += 1;
    Ok(condition)
}

fn read_string_or_ident(chars: &[char], pos: &mut usize) -> Result<String> {
    if *pos < chars.len() && matches!(chars[*pos], '\'' | '"') {
        let quote = chars[*pos];
        *pos += 1;
        let start = *pos;
        while *pos < chars.len() && chars[*pos] != quote {
            *pos += 1;
        }
        if *pos >= chars.len() {
            return syntax("css_to_xpath: unterminated string");
        }
        let value: String = chars[start..*pos].iter().collect();
        *pos += 1;
        Ok(value)
    } else {
        read_ident(chars, pos)
    }
}

fn read_pseudo_element(chars: &[char], pos: &mut usize, compound: &mut Compound) -> Result<()> {
    let name = read_ident(chars, pos)?;
    match name.as_str() {
        "text" if *pos >= chars.len() || chars[*pos] != '(' => {
            compound.text = true;
            Ok(())
        }
        "attr" => {
            if *pos >= chars.len() || chars[*pos] != '(' {
                return syntax("css_to_xpath: expected an argument for ::attr()");
            }
            *pos += 1;
            skip_spaces(chars, pos);
            let attribute = read_string_or_ident(chars, pos)?;
            skip_spaces(chars, pos);
            if *pos >= chars.len() || chars[*pos] != ')' {
                return syntax("css_to_xpath: unterminated ::attr()");
            }
            *pos += 1;
            skip_spaces(chars, pos);
            if *pos < chars.len() && chars[*pos] != ',' {
                return Err(SelectError::Type(
                    "css_to_xpath: ::attr() must end the selector".to_owned(),
                ));
            }
            compound.attribute = Some(attribute);
            Ok(())
        }
        other => Err(SelectError::Type(format!(
            "css_to_xpath: pseudo-element ::{other} is not translated"
        ))),
    }
}

fn skip_spaces(chars: &[char], pos: &mut usize) {
    while *pos < chars.len() && chars[*pos].is_whitespace() {
        *pos += 1;
    }
}

/// cssselect's `xpath_literal`: single quotes unless the value contains one.
fn xpath_literal(value: &str) -> String {
    if !value.contains('\'') {
        return format!("'{value}'");
    }
    if !value.contains('"') {
        return format!("\"{value}\"");
    }
    let pieces: Vec<String> = value
        .split('\'')
        .map(|piece| format!("'{piece}'"))
        .collect();
    format!("concat({})", pieces.join(", \"'\", "))
}
