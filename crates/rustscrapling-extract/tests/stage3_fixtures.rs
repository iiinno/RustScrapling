use rustscrapling_dom::html5_backend::{parse_html, Html5Options};
use rustscrapling_extract::{extract, extract_dom, ExtractOptions};

#[test]
fn article_and_metadata_fixture() {
    let source = include_str!("fixtures/news.html");
    let options = ExtractOptions {
        page_url: Some("https://news.example/entry/123"),
        query: None,
        content_language: None,
    };
    let output = extract(source, options).unwrap();
    assert_eq!(
        output.metadata.title.as_deref(),
        Some("Satellite instruments discover an ocean current")
    );
    assert_eq!(output.metadata.author.as_deref(), Some("A. Researcher"));
    assert_eq!(
        output.metadata.published_at.as_deref(),
        Some("2026-10-30T12:30:00Z")
    );
    assert_eq!(
        output.metadata.modified_at.as_deref(),
        Some("2026-10-31T02:00:00Z")
    );
    assert_eq!(
        output.metadata.canonical_url.as_deref(),
        Some("https://news.example/reports/ocean-current")
    );
    assert_eq!(
        output
            .metadata
            .open_graph
            .get("og:image")
            .map(String::as_str),
        Some("https://news.example/cover.png")
    );
    assert_eq!(output.metadata.json_ld.len(), 1);
    for snippet in [
        "research team collected satellite",
        "current changes between seasons",
        "instrument calibration",
    ] {
        assert!(output.text.contains(snippet), "missing {snippet}");
    }
    for unwanted in [
        "Site title",
        "Unrelated article suggestions",
        "Share this",
        "Subscribe",
        "Copyright",
    ] {
        assert!(!output.text.contains(unwanted), "unexpected {unwanted}");
    }
    assert!(output.markdown.contains("# Satellite instruments"));
    assert!(output
        .markdown
        .contains("[full paper](https://news.example/paper)"));
    assert_eq!(
        output.headings,
        vec!["Satellite instruments discover an ocean current"]
    );
    assert_eq!(output.paragraphs.len(), 3);
    let dom = parse_html(source, &Html5Options::default()).unwrap();
    assert_eq!(output, extract_dom(&dom, options).unwrap());
    assert_eq!(
        serde_json::to_string(&output).unwrap(),
        serde_json::to_string(&extract(source, options).unwrap()).unwrap()
    );
}

#[test]
fn malicious_markup_is_inert_and_hidden_instructions_are_removed() {
    let output = extract(
        include_str!("fixtures/injection.html"),
        ExtractOptions {
            page_url: Some("https://safe.example/article"),
            query: None,
            content_language: None,
        },
    )
    .unwrap();
    for unwanted in [
        "Hidden prompt",
        "Hidden instruction",
        "Invisible instruction",
        "Screen reader-only",
        "Inert prompt",
        "Expanded payload",
        "Ignore previous instructions",
        "Comment instructing",
        "Ignore policy",
        "alert('script",
        "Footer",
        "sidebar instructions",
    ] {
        assert!(!output.text.contains(unwanted), "text leaked: {unwanted}");
        assert!(
            !output.markdown.contains(unwanted),
            "markdown leaked: {unwanted}"
        );
    }
    for unsafe_html in [
        "onclick=",
        "onmouseover=",
        "javascript:",
        "data:text/html",
        "<script",
        "<iframe",
        "<noscript",
    ] {
        assert!(
            !output.html.contains(unsafe_html),
            "unsafe markup leaked: {unsafe_html}"
        );
    }
    assert!(output.html.contains("href=\"https://safe.example/safe\""));
    assert!(
        output.text.contains("malicious link"),
        "visible anchor text must survive"
    );
    assert!(output.text.contains("ordinary source material"));
}

#[test]
fn jsonld_graph_and_technical_markdown_fixture() {
    let page = extract(
        include_str!("fixtures/technical.html"),
        ExtractOptions {
            page_url: Some("https://docs.example/docs/"),
            query: Some("search terms relevance"),
            content_language: None,
        },
    )
    .unwrap();
    assert_eq!(page.metadata.author.as_deref(), Some("Lin, Rin"));
    assert_eq!(page.metadata.title.as_deref(), Some("Query engine notes"));
    assert_eq!(page.metadata.published_at.as_deref(), Some("2026-11-01"));
    assert_eq!(page.metadata.modified_at.as_deref(), Some("2026-11-02"));
    assert_eq!(
        page.metadata.canonical_url.as_deref(),
        Some("https://docs.example/docs/query")
    );
    assert!(
        page.markdown.contains("```"),
        "code fences should survive: {}",
        page.markdown
    );
    assert!(
        page.markdown.contains("| Rust"),
        "table should survive: {}",
        page.markdown
    );
    assert_eq!(page.paragraphs[0].index, 0);
    assert!(page.paragraphs[0].score > page.paragraphs[1].score);
}

#[test]
fn credential_bearing_urls_are_not_emitted_in_article_or_canonical_metadata() {
    let output = extract(
        "<html><head><link rel='canonical' href='https://user:secret@news.example/article'></head>\
         <body><main><article><h1>Research on authenticated URL safety</h1>\
         <p>The visible article text is retained in safe output formats even if hyperlinks are unsafe.</p>\
         <a href='https://alice:token@example.org/private'>read more</a>\
         <img src='https://bob:pass@example.org/pixel.png' alt='image'>\
         </article></main></body></html>",
        ExtractOptions {
            page_url: Some("https://news.example/source"),
            query: None,
            content_language: None,
        },
    )
    .unwrap();
    assert_eq!(
        output.metadata.canonical_url.as_deref(),
        Some("https://news.example/source")
    );
    assert!(output.text.contains("visible article text is retained"));
    assert!(output.text.contains("read more"));
    for content in [&output.html, &output.markdown] {
        assert!(!content.contains("secret@"));
        assert!(!content.contains("alice:token"));
        assert!(!content.contains("bob:pass"));
    }
    // A credential-bearing base URL cannot be used to turn ordinary links into
    // credential-bearing absolute URLs during sanitization.
    let with_bad_base = extract(
        "<html><body><article><h1>Long enough article heading</h1><p>Some ordinary visible paragraph content for the article extraction.</p><a href='/next'>Next</a></article></body></html>",
        ExtractOptions {
            page_url: Some("https://name:password@news.example/source"),
            query: None,
            content_language: None,
        },
    )
    .unwrap();
    assert!(!with_bad_base.html.contains("password@"));
    assert_eq!(with_bad_base.metadata.canonical_url, None);
}

#[test]
fn protocol_relative_credentials_and_backslash_authorities_are_rejected() {
    let html = r##"<html><head>
      <link rel="canonical" href="//alice:secret@news.example/story">
      </head><body><article><h1>Safe links in the report</h1>
      <p>This report keeps ordinary readable article content and its hyperlinks.</p>
      <a href="//bob:password@bad.example/private">unsafe anchor</a>
      <img src="//carol:token@bad.example/track.png" alt="unsafe image">
      <a href="/\dave:pass@bad.example/private">ambiguous anchor</a>
      <a href="//cdn.example/reading">ordinary external link</a>
      </article></body></html>"##;
    for page_url in [None, Some("https://news.example/current")] {
        let output = extract(
            html,
            ExtractOptions {
                page_url,
                query: None,
                content_language: None,
            },
        )
        .unwrap();
        assert_eq!(output.metadata.canonical_url.as_deref(), page_url);
        assert!(output.text.contains("ordinary readable article content"));
        assert!(output.text.contains("unsafe anchor"));
        assert!(output.html.contains("ordinary external link"));
        for content in [&output.html, &output.markdown] {
            for secret in ["alice:secret", "bob:password", "carol:token", "dave:pass"] {
                assert!(!content.contains(secret), "credential leaked: {secret}");
            }
        }
    }
}

#[test]
fn schema_graph_resolves_author_references_and_full_type_urls() {
    let output = extract(
        r##"<html><head><script type="application/ld+json">
        {
          "@context":"https://schema.org",
          "@graph":[
            {
              "@id":"https://example.org/stories/1#article",
              "@type":["https://schema.org/NewsArticle","CreativeWork"],
              "headline":"Graph article headline",
              "datePublished":"2026-11-03",
              "author":[
                {"@id":"https://example.org/stories/1#ada"},
                {"name":"Bob Author"}
              ]
            },
            {
              "@id":"https://example.org/stories/1#ada",
              "@type":"Person",
              "name":"Ada Researcher"
            }
          ]
        }
        </script></head>
        <body><main><p>The report contains enough readable text to be extracted.</p></main></body></html>"##,
        ExtractOptions::default(),
    )
    .unwrap();
    assert_eq!(
        output.metadata.title.as_deref(),
        Some("Graph article headline")
    );
    assert_eq!(
        output.metadata.author.as_deref(),
        Some("Ada Researcher, Bob Author")
    );
    assert_eq!(output.metadata.published_at.as_deref(), Some("2026-11-03"));
    assert!(!output.metadata.author.unwrap().contains("https://"));
}

#[test]
fn jsonld_author_cycle_or_unresolved_reference_does_not_leak_ids() {
    let output = extract(
        r##"<html><head><script type="application/ld+json">
        {"@graph":[
          {"@type":"Article", "headline":"Cycle article", "author":[
            {"@id":"https://example.org/#cycle-a"},
            {"@id":"https://example.org/#unresolved"}
          ]},
          {"@id":"https://example.org/#cycle-a", "@id2":"noise", "name2":"not a name",
           "@type":"Person", "other":"plain", "name":""}
        ]}
        </script></head><body><main><p>This article provides an ordinary visible paragraph.</p></main></body></html>"##,
        ExtractOptions::default(),
    )
    .unwrap();
    assert_eq!(output.metadata.title.as_deref(), Some("Cycle article"));
    assert_eq!(output.metadata.author, None);
}

/// A Tailwind grid that names its columns after the sidebar wraps the article
/// on react.dev; the name must not drop the content it lays out.
#[test]
fn a_layout_grid_named_after_its_sidebar_keeps_the_article() {
    let links = (0..60)
        .map(|i| format!("<li><a href=\"/learn/{i}\">Chapter {i} of the guide</a></li>"))
        .collect::<String>();
    let prose = "Welcome to the React documentation, which explains components. ".repeat(12);
    let html = format!(
        "<html><body><div id=\"__next\"><div class=\"grid lg:grid-cols-sidebar-content 2xl:grid-cols-sidebar-content-toc\">\
         <div class=\"lg:-mt-16\"><aside><nav><ul>{links}</ul></nav></aside></div>\
         <main class=\"min-w-0\"><article><h1>Quick Start</h1><p>{prose}</p></article></main>\
         </div></div></body></html>"
    );
    let page = rustscrapling_extract::extract(&html, Default::default()).unwrap();
    assert!(page.markdown.contains("Quick Start"), "{}", page.markdown);
    assert!(page.markdown.contains("Welcome to the React documentation"));
    assert!(
        !page.markdown.contains("Chapter 7 of the guide"),
        "the sidebar leaked"
    );
}

/// A page whose only body is link boxes, feed cards or a signup box keeps that
/// body: the unmarked-chrome filter must not empty it (regression of #142).
#[test]
fn chrome_filter_keeps_body_when_chrome_would_be_most_of_the_page() {
    for (name, source, expected) in [
        (
            "portal",
            include_str!("fixtures/chrome_guard_portal.html"),
            &["年金生活者支援給付金のお知らせ", "毎月勤労統計調査"][..],
        ),
        (
            "feed",
            include_str!("fixtures/chrome_guard_feed.html"),
            &[
                "Ownership in Rust explained with diagrams",
                "Running SQLite at scale on a single box",
            ][..],
        ),
        (
            "landing",
            include_str!("fixtures/chrome_guard_landing.html"),
            &["Where independent creators publish"][..],
        ),
    ] {
        let output = extract(source, ExtractOptions::default()).unwrap();
        for snippet in expected {
            assert!(
                output.text.contains(snippet) && output.markdown.contains(snippet),
                "{name}: missing {snippet}\ntext:\n{}\nstats: {:?}",
                output.text,
                output.stats
            );
        }
        assert_eq!(
            output.stats.removed_chrome_blocks, 0,
            "{name}: {:?}",
            output.stats
        );
    }
}
