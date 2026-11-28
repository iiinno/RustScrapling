//! Parity tests for Scrapling's text containers, ported from the pinned
//! upstream (`scrapling/core/custom_types.py` at v0.5) and from
//! `tests/parser/test_attributes_handler.py`.
//!
//! Every expectation here was taken from the upstream class, including the
//! `str` and `orjson` behaviour it delegates to, so a failure is a behaviour
//! difference rather than a preference.

use regex::Regex;
use rustscrapling_select::text_handler::{
    replace_entities, AttributesHandler, JsonValue, ReOpts, TextError, TextHandler, TextHandlers,
    TranslateTable,
};
use rustscrapling_select::text_search::clean_text;

fn handler(text: &str) -> TextHandler {
    TextHandler::new(text)
}

fn strings(handlers: &TextHandlers) -> Vec<String> {
    handlers
        .as_slice()
        .iter()
        .map(|item| item.as_str().to_string())
        .collect()
}

fn key_list(attributes: &AttributesHandler) -> Vec<String> {
    attributes.keys().map(str::to_string).collect()
}

fn clean_opts() -> ReOpts {
    ReOpts {
        clean_match: true,
        ..ReOpts::default()
    }
}

fn no_entity_opts() -> ReOpts {
    ReOpts {
        replace_entities: false,
        ..ReOpts::default()
    }
}

fn sample_attributes() -> AttributesHandler {
    AttributesHandler::new([
        ("id", "main"),
        ("class", "container active"),
        ("data-config", r#"{"theme": "dark", "version": 2.5}"#),
        ("data-number", "42"),
        ("data-empty", ""),
        ("data-encoded", "&lt;div&gt;HTML&lt;/div&gt;"),
        ("onclick", "handleClick()"),
        ("title", "Main Container"),
    ])
}

// ---- clean -------------------------------------------------------------

#[test]
fn text_handler_clean() {
    // TextHandler.clean() maps tab, CR and LF to spaces (the
    // custom_types table), unlike utils.clean_spaces, which deletes them.
    assert_eq!(handler("a\tb\nc\rd  e").clean(false), "a b c d e");
    assert_eq!(handler("  x  ").clean(false), "x");
    assert_eq!(handler("a   b").clean(false), "a b");
    assert_eq!(handler("").clean(false), "");
    assert_eq!(handler(" \t\n\r ").clean(false), "");
    // Only ASCII spaces collapse, and only the ends are stripped.
    assert_eq!(
        handler("\u{3000}a\u{3000}b\u{3000}").clean(false),
        "a\u{3000}b"
    );
    assert_eq!(handler("\u{a0}a\u{a0}").clean(false), "a");
    // The two upstream tables really do differ; text_search keeps the
    // utils.clean_spaces shape, so it deletes the newline.
    assert_eq!(clean_text("a\nb"), "ab");
}

#[test]
fn text_handler_clean_remove_entities() {
    assert_eq!(handler("a&lt;b&amp;c").clean(false), "a&lt;b&amp;c");
    assert_eq!(handler("a&lt;b&amp;c").clean(true), "a<b&c");
    assert_eq!(handler("a&nbsp;b").clean(true), "a\u{a0}b");
}

// ---- sort --------------------------------------------------------------

#[test]
fn text_handler_sort() {
    assert_eq!(handler("cba").sort(false), "abc");
    assert_eq!(handler("cba").sort(true), "cba");
    assert_eq!(handler("baba").sort(false), "aabb");
    assert_eq!(handler("").sort(false), "");
    // Python sorts characters by code point: HIRAGANA A, then the CJK
    // ideographs.
    assert_eq!(handler("日本あ").sort(false), "あ日本");
}

// ---- inherited str overrides ------------------------------------------

#[test]
fn text_handler_split() {
    // sep=None: whitespace runs separate fields, leading whitespace is
    // skipped, trailing whitespace is ignored.
    assert_eq!(
        strings(&handler("  a  b\tc\nd  ").split(None, -1).unwrap()),
        ["a", "b", "c", "d"]
    );
    assert_eq!(
        strings(&handler("a b  c").split(None, -1).unwrap()),
        ["a", "b", "c"]
    );
    // A reached maxsplit keeps the remainder exactly as it is.
    assert_eq!(
        strings(&handler("  a  b\tc\nd  ").split(None, 2).unwrap()),
        ["a", "b", "c\nd  "]
    );
    assert_eq!(
        strings(&handler("a b  c").split(None, 1).unwrap()),
        ["a", "b  c"]
    );
    assert_eq!(
        strings(&handler("  a  b  ").split(None, 1).unwrap()),
        ["a", "b  "]
    );
    assert_eq!(
        strings(&handler("a b  c").split(None, 0).unwrap()),
        ["a b  c"]
    );
    assert!(handler("   ").split(None, -1).unwrap().is_empty());
    assert!(handler("").split(None, -1).unwrap().is_empty());

    assert_eq!(
        strings(&handler("a,b,,c").split(Some(","), -1).unwrap()),
        ["a", "b", "", "c"]
    );
    assert_eq!(
        strings(&handler("a,b,c").split(Some(","), 1).unwrap()),
        ["a", "b,c"]
    );
    assert_eq!(
        strings(&handler("a,b,c").split(Some(","), 0).unwrap()),
        ["a,b,c"]
    );
    assert_eq!(
        strings(&handler("a,b,c").split(Some(","), 5).unwrap()),
        ["a", "b", "c"]
    );
    assert_eq!(strings(&handler("").split(Some(","), -1).unwrap()), [""]);
    assert_eq!(
        strings(&handler(",a,").split(Some(","), -1).unwrap()),
        ["", "a", ""]
    );
    assert_eq!(
        strings(&handler("あ、い").split(Some("、"), -1).unwrap()),
        ["あ", "い"]
    );
    assert_eq!(
        handler("abc").split(Some(""), -1),
        Err(TextError::Value("empty separator".to_string()))
    );
}

#[test]
fn text_handler_strip() {
    assert_eq!(handler("  a b  ").strip(None), "a b");
    assert_eq!(handler(" \t\n a b \r\n ").strip(None), "a b");
    assert_eq!(handler("xxaxx").strip(Some("x")), "a");
    assert_eq!(handler("xyzabcxyz").strip(Some("xz")), "yzabcxy");
    assert_eq!(handler("abc").strip(Some("x")), "abc");
    assert_eq!(handler("xxx").strip(Some("x")), "");
    assert_eq!(handler("").strip(None), "");
    // Python strips NBSP and the C0 separators too.
    assert_eq!(handler("\u{a0}a\u{a0}").strip(None), "a");
    assert_eq!(handler("\u{1c}a\u{1f}").strip(None), "a");
}

#[test]
fn text_handler_lstrip() {
    assert_eq!(handler("xxaxx").lstrip(Some("x")), "axx");
    assert_eq!(handler("  a  ").lstrip(None), "a  ");
    assert_eq!(handler("\u{3000}a").lstrip(None), "a");
}

#[test]
fn text_handler_rstrip() {
    assert_eq!(handler("xxaxx").rstrip(Some("x")), "xxa");
    assert_eq!(handler("  a  ").rstrip(None), "  a");
    assert_eq!(handler("a\u{a0}").rstrip(None), "a");
}

#[test]
fn text_handler_capitalize() {
    assert_eq!(handler("hello WORLD").capitalize(), "Hello world");
    assert_eq!(handler("1abc DEF").capitalize(), "1abc def");
    assert_eq!(handler("").capitalize(), "");
    // The first character gets the titlecase mapping, not the uppercase one.
    assert_eq!(handler("ßeta").capitalize(), "Sseta");
}

#[test]
fn text_handler_casefold() {
    assert_eq!(handler("HeLLo").casefold(), "hello");
    // Full case folding, which is not lowercasing.
    assert_eq!(handler("Straße").casefold(), "strasse");
    assert_eq!(handler("ẞ").casefold(), "ss");
    assert_eq!(handler("ﬁ").casefold(), "fi");
    assert_eq!(handler("ς Σ").casefold(), "σ σ");
    assert_eq!(handler("İ").casefold(), "i\u{307}");
    assert_eq!(handler("ǅǆ").casefold(), "ǆǆ");
}

#[test]
fn text_handler_center() {
    assert_eq!(handler("ab").center(7, '*'), "***ab**");
    assert_eq!(handler("a").center(4, ' '), " a  ");
    assert_eq!(handler("a").center(5, ' '), "  a  ");
    assert_eq!(handler("a").center(6, ' '), "  a   ");
    assert_eq!(handler("ab").center(4, '*'), "*ab*");
    assert_eq!(handler("ab").center(5, '*'), "**ab*");
    assert_eq!(handler("ab").center(9, '*'), "****ab***");
    // Shorter than the text, and negative: unchanged.
    assert_eq!(handler("abcd").center(3, ' '), "abcd");
    assert_eq!(handler("abc").center(-1, ' '), "abc");
}

#[test]
fn text_handler_expandtabs() {
    assert_eq!(handler("a\tb").expandtabs(8), "a       b");
    assert_eq!(handler("a\tb").expandtabs(4), "a   b");
    assert_eq!(handler("ab\tc\nd\te").expandtabs(4), "ab  c\nd   e");
    // CR also restarts the column, and a non-positive size removes tabs.
    assert_eq!(handler("ab\rc\td").expandtabs(4), "ab\rc   d");
    assert_eq!(handler("a\tb").expandtabs(0), "ab");
    assert_eq!(handler("a\tb").expandtabs(-2), "ab");
    // Columns count characters, not display width.
    assert_eq!(handler("日\tb").expandtabs(4), "日   b");
}

#[test]
fn text_handler_format_is_unsupported() {
    let result = handler("{} and {}").format(&["1", "two"]);
    assert!(matches!(result, Err(TextError::Unsupported(_))));
}

#[test]
fn text_handler_format_map_is_unsupported() {
    let result = handler("{a}-{b}").format_map(&"mapping");
    assert!(matches!(result, Err(TextError::Unsupported(_))));
}

#[test]
fn text_handler_join() {
    assert_eq!(handler("-").join(&["a", "b"]), "a-b");
    assert_eq!(handler("-").join(&["a"]), "a");
    assert_eq!(handler("-").join::<&str>(&[]), "");
    assert_eq!(handler("<>").join(&["a", "b", "c"]), "a<>b<>c");
}

#[test]
fn text_handler_ljust() {
    assert_eq!(handler("ab").ljust(5, '.'), "ab...");
    assert_eq!(handler("abcd").ljust(2, '.'), "abcd");
}

#[test]
fn text_handler_rjust() {
    assert_eq!(handler("ab").rjust(5, '.'), "...ab");
    assert_eq!(handler("abcd").rjust(2, '.'), "abcd");
}

#[test]
fn text_handler_swapcase() {
    assert_eq!(handler("Hello World").swapcase(), "hELLO wORLD");
    assert_eq!(handler("a1B2").swapcase(), "A1b2");
    assert_eq!(handler("µ").swapcase(), "Μ");
    assert_eq!(handler("ß ẞ").swapcase(), "SS ß");
    // Titlecase letters are cased but neither upper nor lower here.
    assert_eq!(handler("ǅǆ").swapcase(), "ǅǄ");
}

#[test]
fn text_handler_title() {
    assert_eq!(handler("hello world").title(), "Hello World");
    assert_eq!(handler("it's a test").title(), "It'S A Test");
    assert_eq!(handler("3rd place").title(), "3Rd Place");
    assert_eq!(handler("ßeta").title(), "Sseta");
    assert_eq!(handler("ǆ ǆx").title(), "ǅ ǅx");
    assert_eq!(handler("ǅABC").title(), "ǅabc");
    assert_eq!(handler("aǅB").title(), "Aǆb");
    assert_eq!(handler("日本語 hello").title(), "日本語 Hello");
    assert_eq!(handler("").title(), "");
}

#[test]
fn text_handler_translate() {
    let table = TranslateTable::new([('a', Some("X")), ('c', Some("YY"))]);
    assert_eq!(handler("abc").translate(&table), "XbYY");
    assert_eq!(handler("abc").translate(&TranslateTable::delete('b')), "ac");
    assert_eq!(handler("abc").translate(&TranslateTable::default()), "abc");
}

#[test]
fn text_handler_zfill() {
    assert_eq!(handler("42").zfill(5), "00042");
    assert_eq!(handler("-42").zfill(6), "-00042");
    assert_eq!(handler("+42").zfill(6), "+00042");
    assert_eq!(handler("abc").zfill(2), "abc");
    assert_eq!(handler("").zfill(3), "000");
    assert_eq!(handler("0").zfill(3), "000");
    assert_eq!(handler("000").zfill(6), "000000");
    assert_eq!(handler("-").zfill(3), "-00");
    assert_eq!(handler("000abc").zfill(8), "00000abc");
    assert_eq!(handler("  ab").zfill(6), "00  ab");
    assert_eq!(handler("ab").zfill(-1), "ab");
}

#[test]
fn text_handler_replace() {
    assert_eq!(handler("aaa").replace("a", "b", 2), "bba");
    assert_eq!(handler("aaa").replace("a", "b", -1), "bbb");
    assert_eq!(handler("aaa").replace("a", "b", 0), "aaa");
    assert_eq!(handler("abc").replace("", "-", -1), "-a-b-c-");
    assert_eq!(handler("abc").replace("z", "y", -1), "abc");
}

#[test]
fn text_handler_upper() {
    assert_eq!(handler("aßb").upper(), "ASSB");
    assert_eq!(handler("日本語").upper(), "日本語");
}

#[test]
fn text_handler_lower() {
    assert_eq!(handler("AİB").lower(), "ai\u{307}b");
}

#[test]
fn text_handler_get_getall_extract() {
    let text = handler("x");
    assert_eq!(text.get(), "x");
    assert_eq!(text.getall(), "x");
    assert_eq!(text.extract(), "x");
    // All three return the handler itself, not a copy.
    assert!(std::ptr::eq(text.get(), &text));
    assert!(std::ptr::eq(text.getall(), &text));
}

// ---- json --------------------------------------------------------------

#[test]
fn text_handler_json() {
    let config = handler(r#"{"theme": "dark", "version": 2.5}"#)
        .json()
        .unwrap();
    assert_eq!(
        config.get("theme").and_then(JsonValue::as_str),
        Some("dark")
    );
    assert_eq!(config.get("version").and_then(JsonValue::as_f64), Some(2.5));

    let items = handler("[1, 2, 3, 4, 5]").json().unwrap();
    let values: Vec<Option<i64>> = items
        .as_array()
        .unwrap()
        .iter()
        .map(JsonValue::as_i64)
        .collect();
    assert_eq!(values, [Some(1), Some(2), Some(3), Some(4), Some(5)]);

    let nested = handler(r#"{"user": {"name": "John", "age": 30}}"#)
        .json()
        .unwrap();
    let user = nested.get("user").unwrap();
    assert_eq!(user.get("name").and_then(JsonValue::as_str), Some("John"));
    assert_eq!(user.get("age").and_then(JsonValue::as_i64), Some(30));

    assert!(handler("null").json().unwrap().is_null());
    assert_eq!(handler("true").json().unwrap().as_bool(), Some(true));
    assert_eq!(handler(r#""x""#).json().unwrap().as_str(), Some("x"));
    assert_eq!(handler("42").json().unwrap().as_i64(), Some(42));
    assert_eq!(
        handler(r#""a\nb\"c""#).json().unwrap().as_str(),
        Some("a\nb\"c")
    );
    assert_eq!(
        handler(r#"{"k":"日本"}"#)
            .json()
            .unwrap()
            .get("k")
            .and_then(JsonValue::as_str),
        Some("日本")
    );
    assert_eq!(handler("1e5").json().unwrap().as_f64(), Some(100000.0));
    assert_eq!(handler("-0.0").json().unwrap().as_f64(), Some(-0.0));
}

#[test]
fn text_handler_json_matches_orjson_numbers() {
    // orjson reports 64-bit integers as int and wider literals as double.
    assert_eq!(
        handler("9223372036854775807").json().unwrap().as_i64(),
        Some(9223372036854775807)
    );
    assert_eq!(
        handler("18446744073709551615").json().unwrap().as_u64(),
        Some(18446744073709551615)
    );
    assert_eq!(
        handler("-9223372036854775809").json().unwrap().as_f64(),
        Some(-9223372036854775809.0)
    );
    assert_eq!(
        handler("123456789012345678901234567890")
            .json()
            .unwrap()
            .as_f64(),
        Some(1.2345678901234568e29)
    );
    // Duplicate keys keep the first position and the last value.
    let duplicate = handler(r#"{"a":1,"a":2}"#).json().unwrap();
    assert_eq!(duplicate.len(), 1);
    assert_eq!(duplicate.get("a").and_then(JsonValue::as_i64), Some(2));
}

#[test]
fn text_handler_json_rejects_invalid_documents() {
    assert!(handler(r#"{"broken: json}"#).json().is_err());
    assert!(handler(r#"{"a":1} x"#).json().is_err());
    assert!(handler("1e400").json().is_err());
    assert!(handler("").json().is_err());
    assert!(handler("01").json().is_err());
    let deep = format!("{}{}", "[".repeat(300), "]".repeat(300));
    assert!(handler(&deep).json().is_err());
}

// ---- re ----------------------------------------------------------------

#[test]
fn text_handler_re() {
    assert_eq!(
        strings(&handler("a1b22").re(r"\d+", ReOpts::default()).unwrap()),
        ["1", "22"]
    );
    assert_eq!(
        strings(&handler("日本語").re(r"\w+", ReOpts::default()).unwrap()),
        ["日本語"]
    );
    assert!(handler("abc")
        .re(r"\d", ReOpts::default())
        .unwrap()
        .is_empty());
    // findall reports groups instead of the whole match, one value per
    // group, flattened; a group that did not take part is empty.
    assert_eq!(
        strings(&handler("a1b22").re(r"(\d)(\d)", ReOpts::default()).unwrap()),
        ["2", "2"]
    );
    assert_eq!(
        strings(&handler("a1").re(r"(\d)(x)?", ReOpts::default()).unwrap()),
        ["1", ""]
    );
    assert_eq!(
        strings(&handler("<a><b>").re(r"<(\w)>", ReOpts::default()).unwrap()),
        ["a", "b"]
    );
    assert_eq!(
        strings(
            &handler("k=v")
                .re(r"(?P<k>\w)=(?P<v>\w)", ReOpts::default())
                .unwrap()
        ),
        ["k", "v"]
    );
    // An empty pattern matches at every position.
    assert_eq!(
        strings(&handler("abc").re("", ReOpts::default()).unwrap()),
        ["", "", "", ""]
    );
}

#[test]
fn text_handler_re_case_sensitivity() {
    assert!(handler("A1B")
        .re(r"a\d", ReOpts::default())
        .unwrap()
        .is_empty());
    assert_eq!(
        strings(&handler("A1B").re(r"a\d", ReOpts::ignore_case()).unwrap()),
        ["A1"]
    );
}

#[test]
fn text_handler_re_clean_match() {
    assert_eq!(
        strings(&handler("  x  ").re(r"^x$", clean_opts()).unwrap()),
        ["x"]
    );
    assert!(handler("  x  ")
        .re(r"^x$", ReOpts::default())
        .unwrap()
        .is_empty());
    // clean_match cleans before matching, so runs of spaces collapse.
    assert_eq!(
        strings(&handler(" a1  b2 ").re(r"a1 b2", clean_opts()).unwrap()),
        ["a1 b2"]
    );
}

#[test]
fn text_handler_re_replace_entities() {
    assert_eq!(
        strings(&handler("a&amp;b").re(r"a.*b", ReOpts::default()).unwrap()),
        ["a&b"]
    );
    assert_eq!(
        strings(&handler("a&amp;b").re(r"a.*b", no_entity_opts()).unwrap()),
        ["a&amp;b"]
    );
}

#[test]
fn text_handler_re_compiled_pattern() {
    let compiled = Regex::new(r"\d").unwrap();
    assert_eq!(
        strings(
            &handler("a1b2")
                .re_compiled(&compiled, ReOpts::default())
                .unwrap()
        ),
        ["1", "2"]
    );
}

#[test]
fn text_handler_re_rejects_python_only_patterns() {
    // The Rust regex crate has no look-around or backreferences; upstream's
    // re.error becomes a typed error instead of a silent mismatch.
    assert!(matches!(
        handler("ab").re(r"(?<=a)b", ReOpts::default()),
        Err(TextError::Pattern(_))
    ));
    assert!(matches!(
        handler("a").re("(", ReOpts::default()),
        Err(TextError::Pattern(_))
    ));
}

#[test]
fn text_handler_re_check_match() {
    assert!(handler("x y z")
        .re_check(r"(\w) (\w)", ReOpts::default())
        .unwrap());
    assert!(!handler("abc")
        .re_check(r"(\w) (\w)", ReOpts::default())
        .unwrap());
    assert!(!handler("abc").re_check(r"\d", ReOpts::default()).unwrap());
}

#[test]
fn text_handler_re_first() {
    let first = handler("a1b22")
        .re_first(r"\d+", ReOpts::default())
        .unwrap();
    assert_eq!(first, Some(handler("1")));
    assert_eq!(
        handler("abc").re_first(r"\d+", ReOpts::default()).unwrap(),
        None
    );
    // The first result is the first group when the pattern has groups.
    assert_eq!(
        handler("k=v")
            .re_first(r"(\w)=(\w)", ReOpts::default())
            .unwrap(),
        Some(handler("k"))
    );
    assert_eq!(
        handler(" a1  b2 ").re_first(r"\d", clean_opts()).unwrap(),
        Some(handler("1"))
    );
    let raw = handler("a&amp;b")
        .re_first(r"\w+", no_entity_opts())
        .unwrap();
    assert_eq!(raw, Some(handler("a")));
}

// ---- __getitem__ -------------------------------------------------------

#[test]
fn text_handler_getitem() {
    // Python indexes and slices by character, not by byte.
    assert_eq!(handler("abc").item(1), Some(handler("b")));
    assert_eq!(handler("abc").item(-1), Some(handler("c")));
    assert_eq!(handler("abc").item(5), None);
    assert_eq!(handler("日本語").item(0), Some(handler("日")));
    assert_eq!(
        handler("日本語").slice(Some(1), None, None).unwrap(),
        "本語"
    );

    let text = handler("abcdef");
    let slices = [
        (Some(1), Some(4), None, "bcd"),
        (Some(-3), None, None, "def"),
        (None, Some(-1), None, "abcde"),
        (None, None, Some(2), "ace"),
        (None, None, Some(-1), "fedcba"),
        (None, None, Some(-2), "fdb"),
        (Some(9), Some(1), Some(-1), "fedc"),
        (Some(5), Some(9), None, "f"),
        (Some(-100), Some(100), None, "abcdef"),
        (Some(3), Some(1), None, ""),
        (Some(2), None, Some(-1), "cba"),
        (None, Some(2), Some(-1), "fed"),
        (Some(0), Some(0), None, ""),
        (Some(1), None, Some(3), "be"),
        (Some(-1), Some(-5), Some(-1), "fedc"),
    ];
    for (start, stop, step, expected) in slices {
        assert_eq!(
            text.slice(start, stop, step).unwrap(),
            expected,
            "slice {start:?}:{stop:?}:{step:?}"
        );
    }
    assert!(matches!(
        text.slice(None, None, Some(0)),
        Err(TextError::Value(_))
    ));
}

// ---- TextHandlers ------------------------------------------------------

fn three_handlers() -> TextHandlers {
    TextHandlers::new(vec![handler("a"), handler("b"), handler("c")])
}

#[test]
fn text_handlers_getitem() {
    let handlers = three_handlers();
    assert_eq!(handlers.item(1), Some(&handler("b")));
    assert_eq!(handlers.item(-1), Some(&handler("c")));
    assert_eq!(handlers.item(5), None);
    // A slice returns TextHandlers upstream, not a plain list.
    assert_eq!(
        handlers.slice(1..),
        TextHandlers::new(vec![handler("b"), handler("c")])
    );
    assert_eq!(handlers.slice(..2).len(), 2);
    // Indexing through Deref reaches the same element without a copy.
    assert_eq!(handlers[0], "a");
}

#[test]
fn text_handlers_re() {
    let handlers = TextHandlers::new(vec![handler("a1"), handler("b2")]);
    assert_eq!(
        strings(&handlers.re(r"\d", ReOpts::default()).unwrap()),
        ["1", "2"]
    );
    // Results of every element are flattened into one list.
    let many = TextHandlers::new(vec![handler("a1b2"), handler("c3")]);
    assert_eq!(
        strings(&many.re(r"\d", ReOpts::default()).unwrap()),
        ["1", "2", "3"]
    );
    assert!(many.re(r"z", ReOpts::default()).unwrap().is_empty());
    assert_eq!(
        strings(
            &TextHandlers::new(vec![handler("a&amp;b")])
                .re(r"a.*b", no_entity_opts())
                .unwrap()
        ),
        ["a&amp;b"]
    );
}

#[test]
fn text_handlers_re_first() {
    let handlers = TextHandlers::new(vec![handler("ab"), handler("cd")]);
    assert_eq!(
        handlers.re_first(r"c", ReOpts::default()).unwrap(),
        Some(handler("c"))
    );
    // The first element with a match wins; no match anywhere is None,
    // where upstream would return its default argument.
    assert_eq!(handlers.re_first(r"z", ReOpts::default()).unwrap(), None);
    assert_eq!(
        TextHandlers::new(vec![handler("a1b22")])
            .re_first(r"\d+", ReOpts::default())
            .unwrap(),
        Some(handler("1"))
    );
}

#[test]
fn text_handlers_get() {
    let handlers = three_handlers();
    assert_eq!(handlers.get(), Some(&handler("a")));
    assert_eq!(
        TextHandlers::default().get_or(&handler("default")),
        &handler("default")
    );
    assert_eq!(handlers.get_or(&handler("default")), &handler("a"));
    assert_eq!(handlers.extract_first(), Some(&handler("a")));
}

#[test]
fn text_handlers_extract() {
    let handlers = three_handlers();
    // extract() and getall() are the list itself upstream.
    assert!(std::ptr::eq(handlers.extract(), &handlers));
    assert!(std::ptr::eq(handlers.getall(), &handlers));
    assert_eq!(handlers.len(), 3);
    assert_eq!(
        handlers.into_vec(),
        vec![handler("a"), handler("b"), handler("c")]
    );
}

// ---- AttributesHandler -------------------------------------------------

#[test]
fn attributes_handler_new() {
    let attributes = sample_attributes();
    assert_eq!(attributes.len(), 8);
    assert_eq!(attributes.get("id"), Some(&handler("main")));
    // Values are TextHandlers, so they carry the JSON helper.
    assert_eq!(type_name(attributes.get("id").unwrap()), "TextHandler");

    // A repeated key keeps its first position and the last value, as a
    // dict does.
    let repeated = AttributesHandler::new([("a", "1"), ("b", "2"), ("a", "3")]);
    assert_eq!(repeated.keys().collect::<Vec<_>>(), ["a", "b"]);
    assert_eq!(repeated.get("a"), Some(&handler("3")));

    // No mapping at all is the empty handler.
    let empty = AttributesHandler::default();
    assert_eq!(empty.len(), 0);
    assert!(empty.is_empty());
    assert_eq!(empty.get("any"), None);
}

fn type_name<T>(_value: &T) -> &'static str {
    std::any::type_name::<T>()
        .rsplit("::")
        .next()
        .unwrap_or("unknown")
}

#[test]
fn attributes_handler_get() {
    let attributes = sample_attributes();
    assert_eq!(attributes.get("id"), Some(&handler("main")));
    assert_eq!(attributes.get("class"), Some(&handler("container active")));
    assert_eq!(attributes.get("nonexistent"), None);
    // The default argument of dict.get() is get_or().
    assert_eq!(
        attributes.get_or("nonexistent", &handler("default")),
        &handler("default")
    );
    assert_eq!(attributes.item("id"), Some(&handler("main")));
    assert_eq!(attributes.item("nonexistent"), None);
}

#[test]
fn attributes_handler_getitem() {
    let attributes = sample_attributes();
    assert_eq!(&attributes["id"], "main");
    assert_eq!(&attributes["data-empty"], "");
    // Python raises KeyError; Rust's Index panics, so the non-panicking
    // item() is the documented way to ask.
    assert!(attributes.item("nope").is_none());
    let missing = std::panic::catch_unwind(|| attributes["nope"].to_string());
    assert!(missing.is_err());
}

#[test]
fn attributes_handler_iteration() {
    let attributes = sample_attributes();
    // __iter__ walks the keys in insertion order.
    assert_eq!(
        attributes.keys().collect::<Vec<_>>(),
        [
            "id",
            "class",
            "data-config",
            "data-number",
            "data-empty",
            "data-encoded",
            "onclick",
            "title",
        ]
    );
    let values: Vec<&str> = attributes.values().map(TextHandler::as_str).collect();
    assert_eq!(values[0], "main");
    assert_eq!(values[1], "container active");
    let items: Vec<(&str, &str)> = attributes
        .iter()
        .map(|(key, value)| (key, value.as_str()))
        .collect();
    assert_eq!(items[0], ("id", "main"));
    assert_eq!(items[1], ("class", "container active"));
    assert_eq!(attributes.to_pairs().len(), attributes.len());
}

#[test]
fn attributes_handler_len() {
    assert_eq!(sample_attributes().len(), 8);
    assert_eq!(AttributesHandler::default().len(), 0);
    // 101 attributes, as the upstream performance case builds them.
    let many: Vec<(String, String)> = (0..100)
        .map(|index| (format!("data-attr{index}"), format!("value{index}")))
        .collect();
    let mut entries = vec![("id".to_string(), "test".to_string())];
    entries.extend(many);
    let attributes = AttributesHandler::new(entries);
    assert_eq!(attributes.len(), 101);
}

#[test]
fn attributes_handler_contains() {
    let attributes = sample_attributes();
    assert!(attributes.contains_key("id"));
    assert!(attributes.contains_key("onclick"));
    assert!(!attributes.contains_key("nonexistent"));
    assert!(!attributes.contains_key("ID"));
}

#[test]
fn attributes_handler_search_values() {
    let attributes = sample_attributes();

    // Exact match, one result per matching attribute.
    let exact: Vec<Vec<String>> = attributes
        .search_values("main", false)
        .map(|found| key_list(&found))
        .collect();
    assert_eq!(exact, [vec!["id"]]);

    let partial: Vec<Vec<String>> = attributes
        .search_values("container", true)
        .map(|found| key_list(&found))
        .collect();
    assert_eq!(partial, [vec!["class"]]);

    // Matching is case-sensitive by default.
    assert!(attributes.search_values("MAIN", false).next().is_none());

    // "2" appears in two values, in insertion order.
    let multiple: Vec<Vec<String>> = attributes
        .search_values("2", true)
        .map(|found| key_list(&found))
        .collect();
    assert_eq!(multiple, [vec!["data-config"], vec!["data-number"]]);

    assert!(attributes
        .search_values("nonexistent", false)
        .next()
        .is_none());

    // Each result is a one-entry AttributesHandler whose value is a
    // TextHandler.
    let first = attributes.search_values("main", false).next().unwrap();
    assert_eq!(first.len(), 1);
    assert_eq!(first.get("id"), Some(&handler("main")));

    // Unicode values search by substring.
    let unicode = AttributesHandler::new([("e", "😀🎉"), ("c", "你好世界")]);
    let hits: Vec<Vec<String>> = unicode
        .search_values("你好", true)
        .map(|found| key_list(&found))
        .collect();
    assert_eq!(hits, [vec!["c"]]);
}

#[test]
fn attributes_handler_json_string() {
    let attributes = sample_attributes();
    let encoded = attributes.json_string();
    // Compact UTF-8 JSON bytes, insertion order preserved: the exact bytes
    // upstream's AttributesHandler.json_string returns.
    let expected = concat!(
        r#"{"id":"main","class":"container active","#,
        r#""data-config":"{\"theme\": \"dark\", \"version\": 2.5}","#,
        r#""data-number":"42","data-empty":"","#,
        r#""data-encoded":"&lt;div&gt;HTML&lt;/div&gt;","#,
        r#""onclick":"handleClick()","title":"Main Container"}"#,
    );
    assert_eq!(String::from_utf8(encoded).unwrap(), expected);
    assert_eq!(
        AttributesHandler::new([("k", "日本")]).json_string(),
        "{\"k\":\"日本\"}".as_bytes()
    );
    assert_eq!(
        AttributesHandler::new([("k", "a\"b\\c")]).json_string(),
        "{\"k\":\"a\\\"b\\\\c\"}".as_bytes()
    );
    assert_eq!(
        AttributesHandler::new([("k", "a\nb\tc")]).json_string(),
        "{\"k\":\"a\\nb\\tc\"}".as_bytes()
    );
    assert_eq!(AttributesHandler::default().json_string(), b"{}".to_vec());
}

#[test]
fn attributes_handler_value_json() {
    // The upstream test_attributes_handler.py JSON checks, over the ported
    // containers: an attribute value parses as JSON by itself.
    let attributes = sample_attributes();
    let config = attributes["data-config"].json().unwrap();
    assert_eq!(
        config.get("theme").and_then(JsonValue::as_str),
        Some("dark")
    );
    assert_eq!(config.get("version").and_then(JsonValue::as_f64), Some(2.5));
    assert_eq!(attributes["data-number"].json().unwrap().as_i64(), Some(42));
    // An entity-encoded value is not JSON.
    assert!(attributes["data-encoded"].json().is_err());
}

// ---- replacement of Python's entity decoding ---------------------------

#[test]
fn replace_entities_matches_w3lib() {
    assert_eq!(replace_entities("&lt;div&gt;"), "<div>");
    assert_eq!(replace_entities("&amp;"), "&");
    assert_eq!(replace_entities("&amp"), "&");
    assert_eq!(replace_entities("&AMP;"), "&");
    assert_eq!(replace_entities("&nbsp;"), "\u{a0}");
    assert_eq!(replace_entities("&pound;"), "£");
    assert_eq!(replace_entities("&fjlig;"), "fj");
    assert_eq!(replace_entities("&NotEqualTilde;"), "\u{2242}\u{338}");
    // Unknown names are dropped with a semicolon and kept without one.
    assert_eq!(replace_entities("&unknown;"), "");
    assert_eq!(replace_entities("&unknown"), "&unknown");
    assert_eq!(replace_entities("&ampx"), "&ampx");
    assert_eq!(replace_entities("&;"), "&;");
    assert_eq!(replace_entities("&#;"), "&#;");
    assert_eq!(replace_entities("a & b"), "a & b");
}

#[test]
fn replace_entities_number_references() {
    assert_eq!(replace_entities("&#65;"), "A");
    assert_eq!(replace_entities("&#x41;"), "A");
    assert_eq!(replace_entities("&#0;"), "\u{fffd}");
    assert_eq!(replace_entities("&#xD800;"), "\u{fffd}");
    assert_eq!(replace_entities("&#x10FFFF;"), "\u{10ffff}");
    // C1 references are read as Windows-1252; undefined bytes drop the
    // reference, and out-of-range code points drop it too.
    assert_eq!(replace_entities("&#x80;"), "€");
    assert_eq!(replace_entities("&#x81;"), "");
    assert_eq!(replace_entities("&#x9F;"), "Ÿ");
    assert_eq!(replace_entities("&#x110000;"), "");
}

// ---- Deref: the str surface Rust gets for free -------------------------

#[test]
fn text_handler_borrows_str_methods() {
    let text = handler("Hello World");
    // Methods upstream does not override come from str through Deref.
    assert!(text.starts_with("Hello"));
    assert!(text.contains("World"));
    assert_eq!(text.find("World"), Some(6));
    assert_eq!(text.chars().count(), 11);
    // Byte length, not the character length Python's len() reports.
    assert_eq!(text.len(), 11);
    assert_eq!(handler("日本語").len(), 9);
    assert_eq!(handler("日本語").char_len(), 3);
    assert_eq!(text.as_str(), "Hello World");
}
