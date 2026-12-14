//! XPath 1.0 engine over the arena DOM (Plan section 5: own
//! implementation for the default mode; compat mode uses libxml2 in
//! `rustscrapling-dom::compat`).
//!
//! Implements location paths, all axes, node tests, predicates, the
//! union operator, variables, and the XPath 1.0 core function library.
//! Final node-sets are returned in document order, as lxml does, while
//! predicates on reverse axes see nodes nearest-first, as the spec
//! requires.

use crate::cache::{BoundedStrCache, MAX_ENTRIES};
use crate::{syntax, Result, SelectError, Selection, SelectionNode};
use rustscrapling_dom::{Dom, NodeId, NodeKind};
use std::cell::RefCell;
use std::rc::Rc;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum XNode {
    Node(NodeId),
    Attr(NodeId, usize),
}

#[derive(Debug, Clone, PartialEq)]
enum Value {
    Nodes(Vec<XNode>),
    Str(String),
    Num(f64),
    Bool(bool),
}

impl Value {
    fn to_bool(&self, _dom: &Dom) -> bool {
        match self {
            Value::Bool(b) => *b,
            Value::Num(n) => *n != 0.0 && !n.is_nan(),
            Value::Str(s) => !s.is_empty(),
            Value::Nodes(ns) => !ns.is_empty(),
        }
    }
    fn to_number(&self, dom: &Dom) -> f64 {
        match self {
            Value::Num(n) => *n,
            Value::Bool(b) => {
                if *b {
                    1.0
                } else {
                    0.0
                }
            }
            Value::Str(s) => parse_xpath_number(s),
            Value::Nodes(ns) => ns
                .first()
                .map(|n| parse_xpath_number(&string_value(dom, *n)))
                .unwrap_or(f64::NAN),
        }
    }
    fn to_string(&self, dom: &Dom) -> String {
        match self {
            Value::Str(s) => s.clone(),
            Value::Num(n) => format_xpath_number(*n),
            Value::Bool(b) => b.to_string(),
            Value::Nodes(ns) => ns
                .first()
                .map(|n| string_value(dom, *n))
                .unwrap_or_default(),
        }
    }
}

fn parse_xpath_number(s: &str) -> f64 {
    let t = s.trim_matches(|c| matches!(c, ' ' | '\t' | '\n' | '\r'));
    // XPath numbers: optional minus, digits with optional fraction.
    let mut chars = t.chars().peekable();
    if chars.peek() == Some(&'-') {
        chars.next();
    }
    let mut seen_digit = false;
    let mut seen_dot = false;
    for c in chars {
        if c.is_ascii_digit() {
            seen_digit = true;
        } else if c == '.' && !seen_dot {
            seen_dot = true;
        } else {
            return f64::NAN;
        }
    }
    if !seen_digit {
        return f64::NAN;
    }
    t.parse().unwrap_or(f64::NAN)
}

fn format_xpath_number(n: f64) -> String {
    if n.is_nan() {
        return "NaN".to_string();
    }
    if n.is_infinite() {
        return if n > 0.0 { "Infinity" } else { "-Infinity" }.to_string();
    }
    if n == n.trunc() && n.abs() < 1e15 {
        format!("{}", n as i64)
    } else {
        format!("{}", n)
    }
}

fn string_value(dom: &Dom, n: XNode) -> String {
    match n {
        XNode::Attr(owner, idx) => dom
            .node(owner)
            .attrs
            .get(idx)
            .map(|(_, v)| v.to_string())
            .unwrap_or_default(),
        XNode::Node(id) => {
            let node = dom.node(id);
            match node.kind {
                NodeKind::Text | NodeKind::Comment => node.data.to_string(),
                _ => dom.text_content(id),
            }
        }
    }
}

fn order_key(n: XNode) -> (u64, u64) {
    match n {
        XNode::Node(id) => (id as u64, 0),
        XNode::Attr(owner, idx) => (owner as u64, idx as u64 + 1),
    }
}

fn sort_document_order(nodes: &mut Vec<XNode>) {
    if nodes.len() <= 1 {
        return;
    }
    let mut prev = order_key(nodes[0]);
    let mut sorted = true;
    for &n in &nodes[1..] {
        let k = order_key(n);
        if k <= prev {
            sorted = false;
            break;
        }
        prev = k;
    }
    if !sorted {
        nodes.sort_unstable_by_key(|n| order_key(*n));
        nodes.dedup();
    }
}

// ---------- lexer ----------

#[derive(Debug, Clone, PartialEq)]
enum Tok {
    Slash,
    SlashSlash,
    LParen,
    RParen,
    LBracket,
    RBracket,
    At,
    Dot,
    DotDot,
    ColonColon,
    Pipe,
    Plus,
    Minus,
    Star,
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
    Comma,
    Dollar,
    Name(String),
    Literal(String),
    Number(f64),
    Eof,
}

fn lex(src: &str) -> Result<Vec<Tok>> {
    let b = src.as_bytes();
    let mut i = 0usize;
    let mut out = Vec::new();
    while i < b.len() {
        let c = b[i];
        match c {
            b' ' | b'\t' | b'\n' | b'\r' => i += 1,
            b'/' => {
                if b.get(i + 1) == Some(&b'/') {
                    out.push(Tok::SlashSlash);
                    i += 2;
                } else {
                    out.push(Tok::Slash);
                    i += 1;
                }
            }
            b'(' => {
                out.push(Tok::LParen);
                i += 1;
            }
            b')' => {
                out.push(Tok::RParen);
                i += 1;
            }
            b'[' => {
                out.push(Tok::LBracket);
                i += 1;
            }
            b']' => {
                out.push(Tok::RBracket);
                i += 1;
            }
            b'@' => {
                out.push(Tok::At);
                i += 1;
            }
            b'|' => {
                out.push(Tok::Pipe);
                i += 1;
            }
            b'+' => {
                out.push(Tok::Plus);
                i += 1;
            }
            b'-' => {
                out.push(Tok::Minus);
                i += 1;
            }
            b'*' => {
                out.push(Tok::Star);
                i += 1;
            }
            b',' => {
                out.push(Tok::Comma);
                i += 1;
            }
            b'$' => {
                out.push(Tok::Dollar);
                i += 1;
            }
            b'=' => {
                out.push(Tok::Eq);
                i += 1;
            }
            b'!' => {
                if b.get(i + 1) == Some(&b'=') {
                    out.push(Tok::Ne);
                    i += 2;
                } else {
                    return syntax("unexpected '!'");
                }
            }
            b'<' => {
                if b.get(i + 1) == Some(&b'=') {
                    out.push(Tok::Le);
                    i += 2;
                } else {
                    out.push(Tok::Lt);
                    i += 1;
                }
            }
            b'>' => {
                if b.get(i + 1) == Some(&b'=') {
                    out.push(Tok::Ge);
                    i += 2;
                } else {
                    out.push(Tok::Gt);
                    i += 1;
                }
            }
            b':' => {
                if b.get(i + 1) == Some(&b':') {
                    out.push(Tok::ColonColon);
                    i += 2;
                } else {
                    // Namespace colon inside a name; handled by name reader.
                    return syntax("unexpected ':'");
                }
            }
            b'.' => {
                if b.get(i + 1) == Some(&b'.') {
                    out.push(Tok::DotDot);
                    i += 2;
                } else if b.get(i + 1).map(|d| d.is_ascii_digit()).unwrap_or(false) {
                    let (n, ni) = lex_number(src, i)?;
                    out.push(Tok::Number(n));
                    i = ni;
                } else {
                    out.push(Tok::Dot);
                    i += 1;
                }
            }
            b'"' | b'\'' => {
                let q = c;
                let mut j = i + 1;
                let mut s = String::new();
                while j < b.len() && b[j] != q {
                    let ch_len = utf8_len(b[j]);
                    s.push_str(&src[j..(j + ch_len).min(src.len())]);
                    j += ch_len;
                }
                if j >= b.len() {
                    return syntax("unterminated literal");
                }
                out.push(Tok::Literal(s));
                i = j + 1;
            }
            _ if c.is_ascii_digit() => {
                let (n, ni) = lex_number(src, i)?;
                out.push(Tok::Number(n));
                i = ni;
            }
            _ if is_name_start(c) => {
                let mut j = i;
                let mut name = String::new();
                while j < b.len() {
                    let cj = b[j];
                    if is_name_char(cj) {
                        let ch_len = utf8_len(cj);
                        name.push_str(&src[j..(j + ch_len).min(src.len())]);
                        j += ch_len;
                    } else if cj == b':' && b.get(j + 1) != Some(&b':') {
                        name.push(':');
                        j += 1;
                    } else {
                        break;
                    }
                }
                out.push(Tok::Name(name));
                i = j;
            }
            _ => return syntax(format!("unexpected character '{}' in xpath", c as char)),
        }
    }
    out.push(Tok::Eof);
    Ok(out)
}

fn lex_number(src: &str, start: usize) -> Result<(f64, usize)> {
    let b = src.as_bytes();
    let mut j = start;
    while j < b.len() && (b[j].is_ascii_digit() || b[j] == b'.') {
        j += 1;
    }
    let text = &src[start..j];
    text.parse::<f64>()
        .map(|n| (n, j))
        .map_err(|_| SelectError::Syntax(format!("bad number {}", text)))
}

fn is_name_start(c: u8) -> bool {
    c.is_ascii_alphabetic() || c == b'_' || c >= 0x80
}

fn is_name_char(c: u8) -> bool {
    c.is_ascii_alphanumeric() || c == b'_' || c == b'-' || c == b'.' || c >= 0x80
}

fn utf8_len(b: u8) -> usize {
    if b < 0x80 {
        1
    } else if b >> 5 == 0b110 {
        2
    } else if b >> 4 == 0b1110 {
        3
    } else {
        4
    }
}

// ---------- AST ----------

#[derive(Debug, Clone, PartialEq)]
enum Expr {
    Or(Box<Expr>, Box<Expr>),
    And(Box<Expr>, Box<Expr>),
    Eq(Box<Expr>, Box<Expr>, bool), // bool: true for '=', false for '!='
    Rel(Box<Expr>, Box<Expr>, RelOp),
    Add(Box<Expr>, Box<Expr>, bool), // true '+', false '-'
    Mul(Box<Expr>, Box<Expr>, MulOp),
    Neg(Box<Expr>),
    Union(Box<Expr>, Box<Expr>),
    Path { absolute: bool, steps: Vec<Step> },
    Filter(Box<Expr>, Vec<Expr>),
    SlashPath(Box<Expr>, Vec<Step>), // FilterExpr followed by a relative path
    Variable(String),
    Literal(String),
    Number(f64),
    Func(String, Vec<Expr>),
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum RelOp {
    Lt,
    Le,
    Gt,
    Ge,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum MulOp {
    Mul,
    Div,
    Mod,
}

#[derive(Debug, Clone, PartialEq)]
struct Step {
    axis: Axis,
    test: NodeTest,
    predicates: Vec<Expr>,
    /// True when this step was preceded by '//' (descendant-or-self
    /// expansion applies before the step).
    via_slashslash: bool,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Axis {
    Child,
    Descendant,
    DescendantOrSelf,
    Ancestor,
    AncestorOrSelf,
    Parent,
    Current,
    FollowingSibling,
    PrecedingSibling,
    Following,
    Preceding,
    Attribute,
    Namespace,
}

#[derive(Debug, Clone, PartialEq)]
enum NodeTest {
    Name(String),
    Wildcard,
    PrefixWildcard(String),
    Node,
    Text,
    Comment,
    Pi(Option<String>),
}

// ---------- parser ----------

struct XParser {
    toks: Vec<Tok>,
    pos: usize,
}

impl XParser {
    fn peek(&self) -> &Tok {
        &self.toks[self.pos]
    }
    fn peek2(&self) -> &Tok {
        self.toks.get(self.pos + 1).unwrap_or(&Tok::Eof)
    }
    fn next(&mut self) -> Tok {
        let t = self.toks[self.pos].clone();
        if self.pos < self.toks.len() - 1 {
            self.pos += 1;
        }
        t
    }
    fn eat(&mut self, t: &Tok) -> bool {
        if self.peek() == t {
            self.next();
            true
        } else {
            false
        }
    }
    fn expect(&mut self, t: &Tok) -> Result<()> {
        if self.eat(t) {
            Ok(())
        } else {
            syntax(format!("expected {:?}, got {:?}", t, self.peek()))
        }
    }
    fn peek_name(&self, name: &str) -> bool {
        matches!(self.peek(), Tok::Name(n) if n == name)
    }

    fn parse_expr(&mut self) -> Result<Expr> {
        self.parse_or()
    }

    fn parse_or(&mut self) -> Result<Expr> {
        let mut left = self.parse_and()?;
        while self.peek_name("or") {
            self.next();
            let right = self.parse_and()?;
            left = Expr::Or(Box::new(left), Box::new(right));
        }
        Ok(left)
    }

    fn parse_and(&mut self) -> Result<Expr> {
        let mut left = self.parse_equality()?;
        while self.peek_name("and") {
            self.next();
            let right = self.parse_equality()?;
            left = Expr::And(Box::new(left), Box::new(right));
        }
        Ok(left)
    }

    fn parse_equality(&mut self) -> Result<Expr> {
        let mut left = self.parse_relational()?;
        loop {
            if self.eat(&Tok::Eq) {
                let r = self.parse_relational()?;
                left = Expr::Eq(Box::new(left), Box::new(r), true);
            } else if self.eat(&Tok::Ne) {
                let r = self.parse_relational()?;
                left = Expr::Eq(Box::new(left), Box::new(r), false);
            } else {
                break;
            }
        }
        Ok(left)
    }

    fn parse_relational(&mut self) -> Result<Expr> {
        let mut left = self.parse_additive()?;
        loop {
            let op = match self.peek() {
                Tok::Lt => RelOp::Lt,
                Tok::Le => RelOp::Le,
                Tok::Gt => RelOp::Gt,
                Tok::Ge => RelOp::Ge,
                _ => break,
            };
            self.next();
            let r = self.parse_additive()?;
            left = Expr::Rel(Box::new(left), Box::new(r), op);
        }
        Ok(left)
    }

    fn parse_additive(&mut self) -> Result<Expr> {
        let mut left = self.parse_multiplicative()?;
        loop {
            if self.eat(&Tok::Plus) {
                let r = self.parse_multiplicative()?;
                left = Expr::Add(Box::new(left), Box::new(r), true);
            } else if self.eat(&Tok::Minus) {
                let r = self.parse_multiplicative()?;
                left = Expr::Add(Box::new(left), Box::new(r), false);
            } else {
                break;
            }
        }
        Ok(left)
    }

    fn parse_multiplicative(&mut self) -> Result<Expr> {
        let mut left = self.parse_unary()?;
        loop {
            let op = if self.eat(&Tok::Star) {
                MulOp::Mul
            } else if self.peek_name("div") {
                self.next();
                MulOp::Div
            } else if self.peek_name("mod") {
                self.next();
                MulOp::Mod
            } else {
                break;
            };
            let r = self.parse_unary()?;
            left = Expr::Mul(Box::new(left), Box::new(r), op);
        }
        Ok(left)
    }

    fn parse_unary(&mut self) -> Result<Expr> {
        if self.eat(&Tok::Minus) {
            let inner = self.parse_unary()?;
            return Ok(Expr::Neg(Box::new(inner)));
        }
        self.parse_union()
    }

    fn parse_union(&mut self) -> Result<Expr> {
        let mut left = self.parse_path_expr()?;
        while self.eat(&Tok::Pipe) {
            let right = self.parse_path_expr()?;
            left = Expr::Union(Box::new(left), Box::new(right));
        }
        Ok(left)
    }

    fn parse_path_expr(&mut self) -> Result<Expr> {
        match self.peek().clone() {
            Tok::Slash => {
                self.next();
                if self.at_step_start() {
                    let steps = self.parse_relative_path(false)?;
                    Ok(Expr::Path {
                        absolute: true,
                        steps,
                    })
                } else {
                    Ok(Expr::Path {
                        absolute: true,
                        steps: Vec::new(),
                    })
                }
            }
            Tok::SlashSlash => {
                self.next();
                let steps = self.parse_relative_path(true)?;
                Ok(Expr::Path {
                    absolute: true,
                    steps,
                })
            }
            _ => {
                // Either a location path (relative) or a filter expression.
                if self.at_step_start() && !self.at_function_call() {
                    let steps = self.parse_relative_path(false)?;
                    return Ok(Expr::Path {
                        absolute: false,
                        steps,
                    });
                }
                let primary = self.parse_primary()?;
                let mut expr = primary;
                // Predicates on a filter expression.
                let preds = self.parse_predicates()?;
                if !preds.is_empty() {
                    expr = Expr::Filter(Box::new(expr), preds);
                }
                // Optional continuation path.
                match self.peek().clone() {
                    Tok::Slash => {
                        self.next();
                        let steps = self.parse_relative_path(false)?;
                        expr = Expr::SlashPath(Box::new(expr), steps);
                    }
                    Tok::SlashSlash => {
                        self.next();
                        let steps = self.parse_relative_path(true)?;
                        expr = Expr::SlashPath(Box::new(expr), steps);
                    }
                    _ => {}
                }
                Ok(expr)
            }
        }
    }

    fn at_function_call(&self) -> bool {
        // Name '(' where the name is not a node-type test is a function
        // call; node tests are handled as steps instead.
        if let Tok::Name(name) = self.peek() {
            if matches!(self.peek2(), Tok::LParen) {
                return !matches!(
                    name.as_str(),
                    "node" | "text" | "comment" | "processing-instruction"
                );
            }
        }
        false
    }

    fn at_step_start(&self) -> bool {
        matches!(self.peek(), Tok::Dot | Tok::DotDot | Tok::At | Tok::Star)
            || matches!(self.peek(), Tok::Name(_))
    }

    fn parse_relative_path(&mut self, first_via_slashslash: bool) -> Result<Vec<Step>> {
        let mut steps = Vec::new();
        let mut via = first_via_slashslash;
        loop {
            let mut step = self.parse_step()?;
            step.via_slashslash = via;
            steps.push(step);
            match self.peek().clone() {
                Tok::Slash => {
                    self.next();
                    via = false;
                }
                Tok::SlashSlash => {
                    self.next();
                    via = true;
                }
                _ => break,
            }
        }
        Ok(steps)
    }

    fn parse_step(&mut self) -> Result<Step> {
        // Abbreviated steps.
        if self.eat(&Tok::Dot) {
            return Ok(Step {
                axis: Axis::Current,
                test: NodeTest::Node,
                predicates: Vec::new(),
                via_slashslash: false,
            });
        }
        if self.eat(&Tok::DotDot) {
            return Ok(Step {
                axis: Axis::Parent,
                test: NodeTest::Node,
                predicates: Vec::new(),
                via_slashslash: false,
            });
        }
        let mut axis = Axis::Child;
        if self.eat(&Tok::At) {
            axis = Axis::Attribute;
        } else if let Tok::Name(name) = self.peek().clone() {
            if self.peek2() == &Tok::ColonColon {
                axis = match name.as_str() {
                    "child" => Axis::Child,
                    "descendant" => Axis::Descendant,
                    "descendant-or-self" => Axis::DescendantOrSelf,
                    "ancestor" => Axis::Ancestor,
                    "ancestor-or-self" => Axis::AncestorOrSelf,
                    "parent" => Axis::Parent,
                    "self" => Axis::Current,
                    "following-sibling" => Axis::FollowingSibling,
                    "preceding-sibling" => Axis::PrecedingSibling,
                    "following" => Axis::Following,
                    "preceding" => Axis::Preceding,
                    "attribute" => Axis::Attribute,
                    "namespace" => Axis::Namespace,
                    _ => return syntax(format!("unknown axis {}", name)),
                };
                self.next();
                self.next();
            }
        }
        let test = self.parse_node_test()?;
        let predicates = self.parse_predicates()?;
        Ok(Step {
            axis,
            test,
            predicates,
            via_slashslash: false,
        })
    }

    fn parse_node_test(&mut self) -> Result<NodeTest> {
        match self.next() {
            Tok::Star => Ok(NodeTest::Wildcard),
            Tok::Name(name) => {
                if self.peek() == &Tok::LParen {
                    match name.as_str() {
                        "node" => {
                            self.next();
                            self.expect(&Tok::RParen)?;
                            Ok(NodeTest::Node)
                        }
                        "text" => {
                            self.next();
                            self.expect(&Tok::RParen)?;
                            Ok(NodeTest::Text)
                        }
                        "comment" => {
                            self.next();
                            self.expect(&Tok::RParen)?;
                            Ok(NodeTest::Comment)
                        }
                        "processing-instruction" => {
                            self.next();
                            let arg = match self.next() {
                                Tok::Literal(s) => Some(s),
                                Tok::RParen => return Ok(NodeTest::Pi(None)),
                                _ => return syntax("bad processing-instruction test"),
                            };
                            self.expect(&Tok::RParen)?;
                            Ok(NodeTest::Pi(arg))
                        }
                        _ => syntax(format!("{} is not a node test", name)),
                    }
                } else if let Some((prefix, _)) = name.split_once(':') {
                    if self.eat(&Tok::Star) {
                        Ok(NodeTest::PrefixWildcard(prefix.to_string()))
                    } else {
                        Ok(NodeTest::Name(name))
                    }
                } else {
                    Ok(NodeTest::Name(name))
                }
            }
            t => syntax(format!("expected node test, got {:?}", t)),
        }
    }

    fn parse_predicates(&mut self) -> Result<Vec<Expr>> {
        let mut preds = Vec::new();
        while self.eat(&Tok::LBracket) {
            let e = self.parse_expr()?;
            self.expect(&Tok::RBracket)?;
            preds.push(e);
        }
        Ok(preds)
    }

    fn parse_primary(&mut self) -> Result<Expr> {
        match self.next() {
            Tok::Dollar => match self.next() {
                Tok::Name(name) => Ok(Expr::Variable(name)),
                t => syntax(format!("expected variable name, got {:?}", t)),
            },
            Tok::LParen => {
                let e = self.parse_expr()?;
                self.expect(&Tok::RParen)?;
                Ok(e)
            }
            Tok::Literal(s) => Ok(Expr::Literal(s)),
            Tok::Number(n) => Ok(Expr::Number(n)),
            Tok::Name(name) => {
                if self.eat(&Tok::LParen) {
                    let mut args = Vec::new();
                    if self.peek() != &Tok::RParen {
                        loop {
                            args.push(self.parse_expr()?);
                            if !self.eat(&Tok::Comma) {
                                break;
                            }
                        }
                    }
                    self.expect(&Tok::RParen)?;
                    Ok(Expr::Func(name, args))
                } else {
                    syntax(format!("unexpected bare name {}", name))
                }
            }
            t => syntax(format!("unexpected token {:?}", t)),
        }
    }
}

// ---------- evaluation ----------

thread_local! {
    static XPATH_CACHE: RefCell<BoundedStrCache<Rc<Expr>>> =
        RefCell::new(BoundedStrCache::with_capacity(MAX_ENTRIES));
}

fn compile_cached(expr: &str) -> Result<Rc<Expr>> {
    if let Some(hit) = XPATH_CACHE.with(|c| c.borrow().lookup(expr).cloned()) {
        return Ok(hit);
    }
    let toks = lex(expr)?;
    let mut parser = XParser { toks, pos: 0 };
    let ast = parser.parse_expr()?;
    if parser.peek() != &Tok::Eof {
        return syntax(format!("trailing tokens in xpath: {:?}", parser.peek()));
    }
    let compiled = Rc::new(ast);
    XPATH_CACHE.with(|c| {
        c.borrow_mut()
            .store_entry(expr.to_owned(), Rc::clone(&compiled));
    });
    Ok(compiled)
}

#[derive(Clone, Copy)]
struct Ctx<'a> {
    node: XNode,
    position: usize,
    size: usize,
    vars: &'a [(String, String)],
}

fn eval_xpath_nodes(
    dom: &Dom,
    scope: NodeId,
    expr: &str,
    vars: &[(String, String)],
) -> Result<Vec<XNode>> {
    let ast = compile_cached(expr)?;
    let ctx = Ctx {
        node: XNode::Node(scope),
        position: 1,
        size: 1,
        vars,
    };
    match eval(dom, &ast, &ctx)? {
        Value::Nodes(nodes) => Ok(nodes),
        other => Err(SelectError::Type(format!(
            "xpath result is not a node-set (got {})",
            other.to_string(dom)
        ))),
    }
}

pub fn xpath(
    dom: &Dom,
    scope: NodeId,
    expr: &str,
    vars: &[(String, String)],
) -> Result<Vec<Selection>> {
    let nodes = eval_xpath_nodes(dom, scope, expr, vars)?;
    let mut out = Vec::with_capacity(nodes.len());
    for n in nodes {
        match n {
            XNode::Node(id) => {
                let node = &dom.nodes[id as usize];
                match node.kind {
                    NodeKind::Text | NodeKind::Comment => {
                        out.push(Selection::Text(node.data.to_string()));
                    }
                    _ => out.push(Selection::Element(id)),
                }
            }
            XNode::Attr(owner, idx) => {
                out.push(Selection::Text(
                    dom.nodes[owner as usize].attrs[idx].1.to_string(),
                ));
            }
        }
    }
    Ok(out)
}

pub(crate) fn select_each(
    dom: &Dom,
    scope: NodeId,
    expr: &str,
    vars: &[(String, String)],
    mut emit: impl FnMut(SelectionNode),
) -> Result<()> {
    let nodes = eval_xpath_nodes(dom, scope, expr, vars)?;
    for n in nodes {
        match n {
            XNode::Node(id) => emit(SelectionNode::Node(id)),
            XNode::Attr(owner, idx) => {
                emit(SelectionNode::Attribute(
                    owner,
                    dom.nodes[owner as usize].attrs[idx].0.to_string(),
                ));
            }
        }
    }
    Ok(())
}

fn eval(dom: &Dom, expr: &Expr, ctx: &Ctx<'_>) -> Result<Value> {
    match expr {
        Expr::Literal(s) => Ok(Value::Str(s.clone())),
        Expr::Number(n) => Ok(Value::Num(*n)),
        Expr::Variable(name) => ctx
            .vars
            .iter()
            .rev()
            .find(|(k, _)| k == name)
            .map(|(_, v)| Value::Str(v.clone()))
            .ok_or_else(|| SelectError::Syntax(format!("undefined variable ${}", name))),
        Expr::Neg(e) => {
            let v = eval(dom, e, ctx)?;
            Ok(Value::Num(-v.to_number(dom)))
        }
        Expr::Or(a, b) => {
            if eval(dom, a, ctx)?.to_bool(dom) {
                return Ok(Value::Bool(true));
            }
            Ok(Value::Bool(eval(dom, b, ctx)?.to_bool(dom)))
        }
        Expr::And(a, b) => {
            if !eval(dom, a, ctx)?.to_bool(dom) {
                return Ok(Value::Bool(false));
            }
            Ok(Value::Bool(eval(dom, b, ctx)?.to_bool(dom)))
        }
        Expr::Add(a, b, plus) => {
            let x = eval(dom, a, ctx)?.to_number(dom);
            let y = eval(dom, b, ctx)?.to_number(dom);
            Ok(Value::Num(if *plus { x + y } else { x - y }))
        }
        Expr::Mul(a, b, op) => {
            let x = eval(dom, a, ctx)?.to_number(dom);
            let y = eval(dom, b, ctx)?.to_number(dom);
            Ok(Value::Num(match op {
                MulOp::Mul => x * y,
                MulOp::Div => x / y,
                MulOp::Mod => x % y,
            }))
        }
        Expr::Eq(a, b, is_eq) => {
            let va = eval(dom, a, ctx)?;
            let vb = eval(dom, b, ctx)?;
            let eq = values_equal(dom, &va, &vb);
            Ok(Value::Bool(if *is_eq { eq } else { !eq }))
        }
        Expr::Rel(a, b, op) => {
            let va = eval(dom, a, ctx)?;
            let vb = eval(dom, b, ctx)?;
            Ok(Value::Bool(values_rel(dom, &va, &vb, *op)))
        }
        Expr::Union(a, b) => {
            let va = eval(dom, a, ctx)?;
            let vb = eval(dom, b, ctx)?;
            match (va, vb) {
                (Value::Nodes(mut x), Value::Nodes(y)) => {
                    x.extend(y);
                    sort_document_order(&mut x);
                    Ok(Value::Nodes(x))
                }
                _ => Err(SelectError::Type("union operands must be node-sets".into())),
            }
        }
        Expr::Path { absolute, steps } => {
            let start = if *absolute {
                vec![XNode::Node(dom.root)]
            } else {
                vec![ctx.node]
            };
            let nodes = eval_steps(dom, start, steps, ctx)?;
            Ok(Value::Nodes(nodes))
        }
        Expr::Filter(base, preds) => {
            let base_val = eval(dom, base, ctx)?;
            let nodes = match base_val {
                Value::Nodes(n) => n,
                _ => return Err(SelectError::Type("predicates need a node-set".into())),
            };
            let filtered = apply_predicates(dom, nodes, preds, ctx)?;
            Ok(Value::Nodes(filtered))
        }
        Expr::SlashPath(base, steps) => {
            let base_val = eval(dom, base, ctx)?;
            let nodes = match base_val {
                Value::Nodes(n) => n,
                _ => return Err(SelectError::Type("path base must be a node-set".into())),
            };
            let out = eval_steps_from_bases(dom, nodes, steps, ctx)?;
            Ok(Value::Nodes(out))
        }
        Expr::Func(name, args) => eval_function(dom, name, args, ctx),
    }
}

fn eval_steps(dom: &Dom, start: Vec<XNode>, steps: &[Step], ctx: &Ctx<'_>) -> Result<Vec<XNode>> {
    eval_steps_from_bases(dom, start, steps, ctx)
}

fn eval_steps_from_bases(
    dom: &Dom,
    start: Vec<XNode>,
    steps: &[Step],
    ctx: &Ctx<'_>,
) -> Result<Vec<XNode>> {
    let mut current = start;
    for step in steps {
        if step.via_slashslash
            && step.axis == Axis::Child
            && !current.is_empty()
            && step.predicates.iter().all(is_non_positional_predicate)
        {
            if current.len() == 1 {
                if let XNode::Node(base_id) = current[0] {
                    let mut next = Vec::new();
                    eval_fused_descendant_step(
                        dom,
                        base_id,
                        &step.test,
                        &step.predicates,
                        ctx,
                        &mut next,
                    )?;
                    current = next;
                    continue;
                }
            } else {
                let mut next = Vec::new();
                for &n in &current {
                    if let XNode::Node(base_id) = n {
                        eval_fused_descendant_step(
                            dom,
                            base_id,
                            &step.test,
                            &step.predicates,
                            ctx,
                            &mut next,
                        )?;
                    }
                }
                sort_document_order(&mut next);
                current = next;
                continue;
            }
        }
        if step.via_slashslash {
            // '//' expands to descendant-or-self::node() before the step.
            let mut expanded = Vec::new();
            for n in &current {
                push_descendants_or_self_xnodes(dom, *n, &mut expanded);
            }
            sort_document_order(&mut expanded);
            current = expanded;
        }
        let mut next: Vec<XNode> = Vec::new();
        if step.predicates.is_empty() {
            for n in &current {
                push_axis_matching(dom, *n, step.axis, &step.test, &mut next);
            }
        } else {
            let mut axis_list: Vec<XNode> = Vec::new();
            for n in &current {
                axis_list.clear();
                push_axis_matching(dom, *n, step.axis, &step.test, &mut axis_list);
                if axis_list.is_empty() {
                    continue;
                }
                let filtered =
                    apply_predicates(dom, std::mem::take(&mut axis_list), &step.predicates, ctx)?;
                next.extend(filtered);
            }
        }
        sort_document_order(&mut next);
        current = next;
    }
    Ok(current)
}

fn apply_predicates(
    dom: &Dom,
    mut nodes: Vec<XNode>,
    preds: &[Expr],
    ctx: &Ctx<'_>,
) -> Result<Vec<XNode>> {
    for pred in preds {
        let size = nodes.len();
        let mut kept = Vec::new();
        for (i, n) in nodes.iter().enumerate() {
            let mut sub = *ctx;
            sub.node = *n;
            sub.position = i + 1;
            sub.size = size;
            let keep = if let Some(b) = eval_fast_bool(dom, pred, &sub) {
                b
            } else {
                let v = eval(dom, pred, &sub)?;
                match v {
                    Value::Num(num) => (i + 1) as f64 == num,
                    other => other.to_bool(dom),
                }
            };
            if keep {
                kept.push(*n);
            }
        }
        nodes = kept;
    }
    Ok(nodes)
}

fn push_descendants_or_self_xnodes(dom: &Dom, base: XNode, out: &mut Vec<XNode>) {
    let XNode::Node(id) = base else {
        return;
    };
    fn walk(dom: &Dom, id: NodeId, out: &mut Vec<XNode>) {
        out.push(XNode::Node(id));
        for &child in dom.children(id) {
            walk(dom, child, out);
        }
    }
    walk(dom, id, out);
}

fn push_axis_matching(dom: &Dom, base: XNode, axis: Axis, test: &NodeTest, out: &mut Vec<XNode>) {
    let id = match base {
        XNode::Node(id) => id,
        XNode::Attr(owner, _) => {
            match axis {
                Axis::Parent => {
                    let cand = XNode::Node(owner);
                    if node_test_matches(dom, cand, test) {
                        out.push(cand);
                    }
                }
                Axis::Ancestor => {
                    let mut cur = Some(owner);
                    while let Some(a) = cur {
                        let cand = XNode::Node(a);
                        if node_test_matches(dom, cand, test) {
                            out.push(cand);
                        }
                        cur = dom.parent(a);
                    }
                }
                Axis::Current if node_test_matches(dom, base, test) => {
                    out.push(base);
                }
                _ => {}
            }
            return;
        }
    };
    match axis {
        Axis::Current => {
            let cand = XNode::Node(id);
            if node_test_matches(dom, cand, test) {
                out.push(cand);
            }
        }
        Axis::Parent => {
            if let Some(p) = dom.parent(id) {
                let cand = XNode::Node(p);
                if node_test_matches(dom, cand, test) {
                    out.push(cand);
                }
            }
        }
        Axis::Child => {
            for &c in dom.children(id) {
                let cand = XNode::Node(c);
                if node_test_matches(dom, cand, test) {
                    out.push(cand);
                }
            }
        }
        Axis::Descendant => {
            fn walk(dom: &Dom, id: NodeId, test: &NodeTest, out: &mut Vec<XNode>) {
                for &child in dom.children(id) {
                    let cand = XNode::Node(child);
                    if node_test_matches(dom, cand, test) {
                        out.push(cand);
                    }
                    walk(dom, child, test, out);
                }
            }
            walk(dom, id, test, out);
        }
        Axis::DescendantOrSelf => {
            fn walk(dom: &Dom, id: NodeId, test: &NodeTest, out: &mut Vec<XNode>) {
                let cand = XNode::Node(id);
                if node_test_matches(dom, cand, test) {
                    out.push(cand);
                }
                for &child in dom.children(id) {
                    walk(dom, child, test, out);
                }
            }
            walk(dom, id, test, out);
        }
        Axis::Ancestor => {
            let mut cur = dom.parent(id);
            while let Some(a) = cur {
                let cand = XNode::Node(a);
                if node_test_matches(dom, cand, test) {
                    out.push(cand);
                }
                cur = dom.parent(a);
            }
        }
        Axis::AncestorOrSelf => {
            let mut cur = Some(id);
            while let Some(a) = cur {
                let cand = XNode::Node(a);
                if node_test_matches(dom, cand, test) {
                    out.push(cand);
                }
                cur = dom.parent(a);
            }
        }
        Axis::FollowingSibling => {
            if let Some(p) = dom.parent(id) {
                let sibs = dom.children(p);
                if let Some(pos) = sibs.iter().position(|&s| s == id) {
                    for &s in &sibs[pos + 1..] {
                        let cand = XNode::Node(s);
                        if node_test_matches(dom, cand, test) {
                            out.push(cand);
                        }
                    }
                }
            }
        }
        Axis::PrecedingSibling => {
            if let Some(p) = dom.parent(id) {
                let sibs = dom.children(p);
                if let Some(pos) = sibs.iter().position(|&s| s == id) {
                    for &s in sibs[..pos].iter().rev() {
                        let cand = XNode::Node(s);
                        if node_test_matches(dom, cand, test) {
                            out.push(cand);
                        }
                    }
                }
            }
        }
        Axis::Following => {
            fn last_descendant(dom: &Dom, mut id: NodeId) -> NodeId {
                while let Some(&last) = dom.children(id).last() {
                    id = last;
                }
                id
            }
            let last = last_descendant(dom, id);
            for i in (last as usize + 1)..dom.nodes.len() {
                let cand = XNode::Node(i as NodeId);
                if node_test_matches(dom, cand, test) {
                    out.push(cand);
                }
            }
        }
        Axis::Preceding => {
            let ancestors = dom.ancestors(id);
            for n in (0..id).rev() {
                if !ancestors.contains(&n) {
                    let cand = XNode::Node(n);
                    if node_test_matches(dom, cand, test) {
                        out.push(cand);
                    }
                }
            }
        }
        Axis::Attribute => {
            for i in 0..dom.node(id).attrs.len() {
                let cand = XNode::Attr(id, i);
                if node_test_matches(dom, cand, test) {
                    out.push(cand);
                }
            }
        }
        Axis::Namespace => {}
    }
}

fn node_test_matches(dom: &Dom, n: XNode, test: &NodeTest) -> bool {
    match (n, test) {
        (XNode::Attr(owner, idx), NodeTest::Name(name)) => dom
            .node(owner)
            .attrs
            .get(idx)
            .map(|(k, _)| k == name)
            .unwrap_or(false),
        (XNode::Attr(_, _), NodeTest::Wildcard) => true,
        (XNode::Attr(_, _), NodeTest::Node) => true,
        (XNode::Attr(_, _), _) => false,
        (XNode::Node(id), NodeTest::Wildcard) => dom.node(id).is_element(),
        (XNode::Node(id), NodeTest::Name(name)) => {
            let node = dom.node(id);
            if let Some((prefix, local)) = name.split_once(':') {
                let _ = prefix;
                node.is_element() && node.tag == local
            } else {
                node.is_element() && node.tag == *name
            }
        }
        (XNode::Node(id), NodeTest::PrefixWildcard(_)) => dom.node(id).is_element(),
        (XNode::Node(_), NodeTest::Node) => true,
        (XNode::Node(id), NodeTest::Text) => dom.node(id).kind == NodeKind::Text,
        (XNode::Node(id), NodeTest::Comment) => dom.node(id).kind == NodeKind::Comment,
        (XNode::Node(_), NodeTest::Pi(_)) => false,
    }
}

fn values_equal(dom: &Dom, a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Nodes(x), Value::Nodes(y)) => x.iter().any(|nx| {
            y.iter()
                .any(|ny| string_value(dom, *nx) == string_value(dom, *ny))
        }),
        (Value::Nodes(x), Value::Bool(bb)) => (!x.is_empty()) == *bb,
        (Value::Bool(bb), Value::Nodes(x)) => (!x.is_empty()) == *bb,
        (Value::Nodes(x), Value::Num(n)) => x
            .iter()
            .any(|nx| parse_xpath_number(&string_value(dom, *nx)) == *n),
        (Value::Num(n), Value::Nodes(x)) => x
            .iter()
            .any(|nx| parse_xpath_number(&string_value(dom, *nx)) == *n),
        (Value::Nodes(x), Value::Str(s)) => x.iter().any(|nx| string_value(dom, *nx) == *s),
        (Value::Str(s), Value::Nodes(x)) => x.iter().any(|nx| string_value(dom, *nx) == *s),
        (Value::Bool(x), _) => *x == b.to_bool(dom),
        (_, Value::Bool(y)) => a.to_bool(dom) == *y,
        (Value::Num(_), _) | (_, Value::Num(_)) => {
            let x = a.to_number(dom);
            let y = b.to_number(dom);
            x == y
        }
        _ => a.to_string(dom) == b.to_string(dom),
    }
}

fn values_rel(dom: &Dom, a: &Value, b: &Value, op: RelOp) -> bool {
    let cmp = |x: f64, y: f64| match op {
        RelOp::Lt => x < y,
        RelOp::Le => x <= y,
        RelOp::Gt => x > y,
        RelOp::Ge => x >= y,
    };
    match (a, b) {
        (Value::Nodes(x), Value::Nodes(y)) => x.iter().any(|nx| {
            y.iter().any(|ny| {
                cmp(
                    parse_xpath_number(&string_value(dom, *nx)),
                    parse_xpath_number(&string_value(dom, *ny)),
                )
            })
        }),
        (Value::Nodes(x), other) => {
            let y = other.to_number(dom);
            x.iter()
                .any(|nx| cmp(parse_xpath_number(&string_value(dom, *nx)), y))
        }
        (other, Value::Nodes(y)) => {
            let x = other.to_number(dom);
            y.iter()
                .any(|ny| cmp(x, parse_xpath_number(&string_value(dom, *ny))))
        }
        _ => cmp(a.to_number(dom), b.to_number(dom)),
    }
}

fn eval_function(dom: &Dom, name: &str, arg_exprs: &[Expr], ctx: &Ctx) -> Result<Value> {
    // last() and position() take no arguments and use the context.
    match name {
        "last" => return Ok(Value::Num(ctx.size as f64)),
        "position" => return Ok(Value::Num(ctx.position as f64)),
        "true" => return Ok(Value::Bool(true)),
        "false" => return Ok(Value::Bool(false)),
        _ => {}
    }
    let mut args: Vec<Value> = Vec::new();
    for e in arg_exprs {
        args.push(eval(dom, e, ctx)?);
    }
    let arg_str = |i: usize| -> String {
        args.get(i)
            .map(|v| v.to_string(dom))
            .unwrap_or_else(|| string_value(dom, ctx.node))
    };
    let arg_num = |i: usize| -> f64 {
        args.get(i)
            .map(|v| v.to_number(dom))
            .unwrap_or_else(|| ctx.node_string_number(dom))
    };
    match name {
        "count" => match args.into_iter().next() {
            Some(Value::Nodes(ns)) => Ok(Value::Num(ns.len() as f64)),
            _ => Err(SelectError::Type("count() needs a node-set".into())),
        },
        "sum" => match args.into_iter().next() {
            Some(Value::Nodes(ns)) => Ok(Value::Num(
                ns.iter()
                    .map(|n| parse_xpath_number(&string_value(dom, *n)))
                    .sum(),
            )),
            _ => Err(SelectError::Type("sum() needs a node-set".into())),
        },
        "string" => Ok(Value::Str(arg_str(0))),
        "concat" => Ok(Value::Str(
            args.iter()
                .map(|v| v.to_string(dom))
                .collect::<Vec<_>>()
                .join(""),
        )),
        "starts-with" => Ok(Value::Bool(arg_str(0).starts_with(&arg_str(1)))),
        "contains" => Ok(Value::Bool(arg_str(0).contains(&arg_str(1)))),
        "substring-before" => {
            let s = arg_str(0);
            let needle = arg_str(1);
            Ok(Value::Str(
                s.split(&needle).next().unwrap_or("").to_string(),
            ))
        }
        "substring-after" => {
            let s = arg_str(0);
            let needle = arg_str(1);
            if needle.is_empty() {
                return Ok(Value::Str(s));
            }
            Ok(Value::Str(match s.find(&needle) {
                Some(pos) => s[pos + needle.len()..].to_string(),
                None => String::new(),
            }))
        }
        "substring" => {
            let s = arg_str(0);
            let start = xpath_round(arg_num(1));
            let chars: Vec<char> = s.chars().collect();
            let out: String = chars
                .iter()
                .enumerate()
                .filter(|(i, _)| {
                    let pos = (*i as f64) + 1.0;
                    if args.len() >= 3 {
                        let len = xpath_round(arg_num(2));
                        pos >= start && pos < start + len
                    } else {
                        pos >= start
                    }
                })
                .map(|(_, c)| c)
                .collect();
            Ok(Value::Str(out))
        }
        "string-length" => Ok(Value::Num(arg_str(0).chars().count() as f64)),
        "normalize-space" => Ok(Value::Str(normalize_space(&arg_str(0)))),
        "translate" => {
            let s = arg_str(0);
            let from: Vec<char> = arg_str(1).chars().collect();
            let to: Vec<char> = arg_str(2).chars().collect();
            let mut out = String::new();
            for c in s.chars() {
                if let Some(pos) = from.iter().position(|&f| f == c) {
                    if let Some(t) = to.get(pos) {
                        out.push(*t);
                    }
                    // No counterpart: the character is removed.
                } else {
                    out.push(c);
                }
            }
            Ok(Value::Str(out))
        }
        "boolean" => Ok(Value::Bool(
            args.into_iter()
                .next()
                .map(|v| v.to_bool(dom))
                .unwrap_or(false),
        )),
        "not" => Ok(Value::Bool(
            !args
                .into_iter()
                .next()
                .map(|v| v.to_bool(dom))
                .unwrap_or(false),
        )),
        "number" => Ok(Value::Num(arg_num(0))),
        "floor" => Ok(Value::Num(arg_num(0).floor())),
        "ceiling" => Ok(Value::Num(arg_num(0).ceil())),
        "round" => Ok(Value::Num(xpath_round(arg_num(0)))),
        "name" | "local-name" | "namespace-uri" => {
            let node = match args.into_iter().next() {
                Some(Value::Nodes(ns)) => ns.first().copied(),
                _ => Some(ctx.node),
            };
            let value = match (name, node) {
                (_, None) => String::new(),
                ("namespace-uri", _) => String::new(),
                ("name", Some(XNode::Attr(owner, idx))) => dom
                    .node(owner)
                    .attrs
                    .get(idx)
                    .map(|(k, _)| k.to_string())
                    .unwrap_or_default(),
                ("name", Some(XNode::Node(id))) => {
                    let n = dom.node(id);
                    if n.is_element() {
                        n.tag.to_string()
                    } else {
                        String::new()
                    }
                }
                ("local-name", Some(XNode::Attr(owner, idx))) => dom
                    .node(owner)
                    .attrs
                    .get(idx)
                    .map(|(k, _)| k.rsplit(':').next().unwrap_or(k).to_string())
                    .unwrap_or_default(),
                ("local-name", Some(XNode::Node(id))) => {
                    let n = dom.node(id);
                    if n.is_element() {
                        n.tag.to_string()
                    } else {
                        String::new()
                    }
                }
                _ => String::new(),
            };
            Ok(Value::Str(value))
        }
        "id" => {
            let wanted: Vec<String> = arg_str(0)
                .split_whitespace()
                .map(|s| s.to_string())
                .collect();
            let mut out = Vec::new();
            for el in dom.descendants_or_self(dom.root) {
                if let Some(v) = dom.attr(el, "id") {
                    if wanted.iter().any(|w| w == v) {
                        out.push(XNode::Node(el));
                    }
                }
            }
            Ok(Value::Nodes(out))
        }
        "lang" => {
            let lang = arg_str(0);
            let mut cur = match ctx.node {
                XNode::Node(id) => Some(id),
                XNode::Attr(owner, _) => Some(owner),
            };
            let mut result = false;
            while let Some(n) = cur {
                if let Some(v) = dom.attr(n, "lang").or_else(|| dom.attr(n, "xml:lang")) {
                    let v_lower = v.to_ascii_lowercase();
                    let l_lower = lang.to_ascii_lowercase();
                    result = v_lower == l_lower || v_lower.starts_with(&format!("{}-", l_lower));
                    break;
                }
                cur = dom.parent(n);
            }
            Ok(Value::Bool(result))
        }
        _ => syntax(format!("unknown function {}()", name)),
    }
}

fn xpath_round(x: f64) -> f64 {
    // XPath round(): nearest integer, .5 rounds towards positive infinity.
    (x + 0.5).floor()
}

fn normalize_space(s: &str) -> String {
    s.split([' ', '\t', '\n', '\r'])
        .filter(|w| !w.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

trait CtxNum {
    fn node_string_number(&self, dom: &Dom) -> f64;
}

impl CtxNum for Ctx<'_> {
    fn node_string_number(&self, dom: &Dom) -> f64 {
        parse_xpath_number(&string_value(dom, self.node))
    }
}

/// Returns true when a predicate cannot depend on context `position()`, `last()`,
/// or numeric positional indexing (so evaluating it per descendant yields the
/// exact same result as grouping by parent first).
fn is_non_positional_predicate(expr: &Expr) -> bool {
    match expr {
        Expr::Eq(a, b, _) | Expr::Rel(a, b, _) | Expr::And(a, b) | Expr::Or(a, b) => {
            !expr_uses_position(a) && !expr_uses_position(b)
        }
        Expr::Func(name, args) => {
            matches!(
                name.as_str(),
                "not" | "contains" | "starts-with" | "boolean" | "string" | "normalize-space"
            ) && args.iter().all(|a| !expr_uses_position(a))
        }
        Expr::Path {
            absolute: false,
            steps,
        } => steps
            .iter()
            .all(|s| s.predicates.iter().all(|p| !expr_uses_position(p))),
        _ => false,
    }
}

fn expr_uses_position(expr: &Expr) -> bool {
    match expr {
        Expr::Literal(_) | Expr::Number(_) | Expr::Variable(_) => false,
        Expr::Neg(e) => expr_uses_position(e),
        Expr::Or(a, b)
        | Expr::And(a, b)
        | Expr::Eq(a, b, _)
        | Expr::Rel(a, b, _)
        | Expr::Add(a, b, _)
        | Expr::Mul(a, b, _)
        | Expr::Union(a, b) => expr_uses_position(a) || expr_uses_position(b),
        Expr::Func(name, args) => {
            matches!(name.as_str(), "position" | "last") || args.iter().any(expr_uses_position)
        }
        Expr::Path { steps, .. } => steps
            .iter()
            .any(|s| s.predicates.iter().any(expr_uses_position)),
        Expr::Filter(base, preds) => {
            expr_uses_position(base) || preds.iter().any(expr_uses_position)
        }
        Expr::SlashPath(base, steps) => {
            expr_uses_position(base)
                || steps
                    .iter()
                    .any(|s| s.predicates.iter().any(expr_uses_position))
        }
    }
}

#[inline]
fn extract_single_attr(expr: &Expr) -> Option<&str> {
    if let Expr::Path {
        absolute: false,
        steps,
    } = expr
    {
        if steps.len() == 1 {
            let s = &steps[0];
            if !s.via_slashslash && s.axis == Axis::Attribute && s.predicates.is_empty() {
                if let NodeTest::Name(ref name) = s.test {
                    return Some(name.as_str());
                }
            }
        }
    }
    None
}

#[inline]
fn xnode_attr<'a>(dom: &'a Dom, node: XNode, attr_name: &str) -> Option<&'a str> {
    let XNode::Node(id) = node else {
        return None;
    };
    for (k, v) in &dom.nodes[id as usize].attrs {
        if k.as_ref() == attr_name {
            return Some(v.as_str());
        }
    }
    None
}

/// Zero-allocation fast evaluator for common boolean predicates (`@attr`,
/// `@attr = 'lit'`, `@attr != 'lit'`, `contains(@attr, 'lit')`,
/// `starts-with(@attr, 'lit')`, `not(...)`, `and`, `or`).
/// Returns `None` for anything not covered so the caller falls back to full `eval`.
#[inline]
fn eval_fast_bool(dom: &Dom, expr: &Expr, ctx: &Ctx<'_>) -> Option<bool> {
    match expr {
        Expr::Path { .. } => {
            let attr = extract_single_attr(expr)?;
            Some(xnode_attr(dom, ctx.node, attr).is_some())
        }
        Expr::Eq(a, b, is_eq) => {
            if let (Some(attr), Expr::Literal(lit)) = (extract_single_attr(a), b.as_ref()) {
                let eq = xnode_attr(dom, ctx.node, attr) == Some(lit.as_str());
                return Some(if *is_eq { eq } else { !eq });
            }
            if let (Expr::Literal(lit), Some(attr)) = (a.as_ref(), extract_single_attr(b)) {
                let eq = xnode_attr(dom, ctx.node, attr) == Some(lit.as_str());
                return Some(if *is_eq { eq } else { !eq });
            }
            None
        }
        Expr::Func(name, args) => match (name.as_str(), args.as_slice()) {
            ("contains", [a, Expr::Literal(lit)]) => {
                let attr = extract_single_attr(a)?;
                Some(
                    xnode_attr(dom, ctx.node, attr)
                        .unwrap_or("")
                        .contains(lit.as_str()),
                )
            }
            ("starts-with", [a, Expr::Literal(lit)]) => {
                let attr = extract_single_attr(a)?;
                Some(
                    xnode_attr(dom, ctx.node, attr)
                        .unwrap_or("")
                        .starts_with(lit.as_str()),
                )
            }
            ("not", [inner]) => eval_fast_bool(dom, inner, ctx).map(|b| !b),
            _ => None,
        },
        Expr::And(a, b) => {
            let va = eval_fast_bool(dom, a, ctx)?;
            if !va {
                return Some(false);
            }
            eval_fast_bool(dom, b, ctx)
        }
        Expr::Or(a, b) => {
            let va = eval_fast_bool(dom, a, ctx)?;
            if va {
                return Some(true);
            }
            eval_fast_bool(dom, b, ctx)
        }
        _ => None,
    }
}

#[inline]
fn node_attr_direct<'a>(node: &'a rustscrapling_dom::Node, attr_name: &str) -> Option<&'a str> {
    for (k, v) in &node.attrs {
        if k.as_ref() == attr_name {
            return Some(v.as_str());
        }
    }
    None
}

fn eval_fused_descendant_step(
    dom: &Dom,
    parent_id: NodeId,
    test: &NodeTest,
    predicates: &[Expr],
    ctx: &Ctx<'_>,
    out: &mut Vec<XNode>,
) -> Result<()> {
    let nodes = &dom.nodes;
    let parent = &nodes[parent_id as usize];
    if parent.children.is_empty() {
        return Ok(());
    }
    // Specialized zero-overhead walks for the most common `//tag`,
    // `//tag[@attr='lit']`, and `//tag[contains(@attr, 'lit')]` shapes.
    if let NodeTest::Name(name) = test {
        let tag = name
            .split_once(':')
            .map_or(name.as_str(), |(_, local)| local);
        match predicates {
            [] => {
                fn walk(
                    nodes: &[rustscrapling_dom::Node],
                    parent: &rustscrapling_dom::Node,
                    tag: &str,
                    out: &mut Vec<XNode>,
                ) {
                    for &child in &parent.children {
                        let cn = &nodes[child as usize];
                        if cn.kind == NodeKind::Element {
                            if cn.tag.as_ref() == tag {
                                out.push(XNode::Node(child));
                            }
                            if !cn.children.is_empty() {
                                walk(nodes, cn, tag, out);
                            }
                        } else if !cn.children.is_empty() {
                            walk(nodes, cn, tag, out);
                        }
                    }
                }
                walk(nodes, parent, tag, out);
                return Ok(());
            }
            [Expr::Eq(a, b, true)] => {
                let pair = if let (Some(attr), Expr::Literal(lit)) =
                    (extract_single_attr(a), b.as_ref())
                {
                    Some((attr, lit.as_str()))
                } else if let (Expr::Literal(lit), Some(attr)) =
                    (a.as_ref(), extract_single_attr(b))
                {
                    Some((attr, lit.as_str()))
                } else {
                    None
                };
                if let Some((attr, lit)) = pair {
                    fn walk(
                        nodes: &[rustscrapling_dom::Node],
                        parent: &rustscrapling_dom::Node,
                        tag: &str,
                        attr: &str,
                        lit: &str,
                        out: &mut Vec<XNode>,
                    ) {
                        for &child in &parent.children {
                            let cn = &nodes[child as usize];
                            if cn.kind == NodeKind::Element {
                                if cn.tag.as_ref() == tag && node_attr_direct(cn, attr) == Some(lit)
                                {
                                    out.push(XNode::Node(child));
                                }
                                if !cn.children.is_empty() {
                                    walk(nodes, cn, tag, attr, lit, out);
                                }
                            } else if !cn.children.is_empty() {
                                walk(nodes, cn, tag, attr, lit, out);
                            }
                        }
                    }
                    walk(nodes, parent, tag, attr, lit, out);
                    return Ok(());
                }
            }
            [Expr::Func(fname, args)] if fname == "contains" && args.len() == 2 => {
                if let (Some(attr), Expr::Literal(lit)) = (extract_single_attr(&args[0]), &args[1])
                {
                    let lit = lit.as_str();
                    fn walk(
                        nodes: &[rustscrapling_dom::Node],
                        parent: &rustscrapling_dom::Node,
                        tag: &str,
                        attr: &str,
                        lit: &str,
                        out: &mut Vec<XNode>,
                    ) {
                        for &child in &parent.children {
                            let cn = &nodes[child as usize];
                            if cn.kind == NodeKind::Element {
                                if cn.tag.as_ref() == tag
                                    && node_attr_direct(cn, attr).unwrap_or("").contains(lit)
                                {
                                    out.push(XNode::Node(child));
                                }
                                if !cn.children.is_empty() {
                                    walk(nodes, cn, tag, attr, lit, out);
                                }
                            } else if !cn.children.is_empty() {
                                walk(nodes, cn, tag, attr, lit, out);
                            }
                        }
                    }
                    walk(nodes, parent, tag, attr, lit, out);
                    return Ok(());
                }
            }
            _ => {}
        }
    }

    fn walk_general(
        dom: &Dom,
        nodes: &[rustscrapling_dom::Node],
        parent: &rustscrapling_dom::Node,
        test: &NodeTest,
        predicates: &[Expr],
        ctx: &Ctx<'_>,
        out: &mut Vec<XNode>,
    ) -> Result<()> {
        for &child in &parent.children {
            let xn = XNode::Node(child);
            if node_test_matches(dom, xn, test) {
                let mut keep = true;
                for pred in predicates {
                    let sub = Ctx {
                        node: xn,
                        position: 1,
                        size: 1,
                        vars: ctx.vars,
                    };
                    let ok = match eval_fast_bool(dom, pred, &sub) {
                        Some(b) => b,
                        None => eval(dom, pred, &sub)?.to_bool(dom),
                    };
                    if !ok {
                        keep = false;
                        break;
                    }
                }
                if keep {
                    out.push(xn);
                }
            }
            let cn = &nodes[child as usize];
            if !cn.children.is_empty() {
                walk_general(dom, nodes, cn, test, predicates, ctx, out)?;
            }
        }
        Ok(())
    }
    walk_general(dom, nodes, parent, test, predicates, ctx, out)
}
