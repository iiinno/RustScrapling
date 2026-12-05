//! Realistic fixture tests for Issue #67:
//! - Structured data (`__NEXT_DATA__`, `__NUXT__`, JSON-LD) is strictly opt-in
//!   and returned in the separate `structured` field.
//! - Only JSON-LD `Article`-family `articleBody` may stand in for an empty/thin
//!   DOM body; `Organization` / `WebSite` descriptions and raw framework JSON
//!   never produce false-positive body content.

use rustscrapling_extract::{extract, extract_with_structured, ExtractOptions};

const NEXTJS_SPA_SHELL: &str = r#"<!doctype html>
<html lang="en">
<head>
  <meta charset="utf-8">
  <title>Next.js Product Listing</title>
  <script type="application/ld+json">
  {
    "@context": "https://schema.org",
    "@type": "WebSite",
    "name": "Example Shop",
    "description": "Shop millions of items online with fast shipping and great prices every single day across all categories."
  }
  </script>
</head>
<body>
  <div id="__next"></div>
  <script id="__NEXT_DATA__" type="application/json">
  {
    "props": {
      "pageProps": {
        "product": { "id": "sku-42", "title": "Mechanical Keyboard", "price": 12900 }
      }
    },
    "page": "/products/[id]"
  }
  </script>
</body>
</html>"#;

const NUXT3_SPA_SHELL: &str = r#"<!doctype html>
<html lang="ja">
<head>
  <title>Nuxt 3 App</title>
  <script type="application/ld+json">
  {
    "@context": "https://schema.org",
    "@type": "Organization",
    "name": "Example Corp",
    "description": "An organization description that also appears on empty SPA shells and must never be mistaken for article prose."
  }
  </script>
</head>
<body>
  <div id="__nuxt"></div>
  <script id="__NUXT_DATA__" type="application/json">
  [{"data": 1}, {"items": ["alpha", "beta"]}]
  </script>
</body>
</html>"#;

const NUXT2_WINDOW_SHELL: &str = r#"<!doctype html>
<html>
<body>
  <div id="__nuxt"></div>
  <script>window.__NUXT__={"layout":"default","data":[{"title":"Legacy Nuxt"}]};</script>
</body>
</html>"#;

const NEWS_ARTICLE_JSONLD_SHELL: &str = r#"<!doctype html>
<html lang="en">
<head>
  <title>Breaking Systems News</title>
  <script type="application/ld+json">
  {
    "@context": "https://schema.org",
    "@graph": [
      {
        "@type": "Organization",
        "name": "Systems Daily",
        "description": "Short org blurb."
      },
      {
        "@type": "NewsArticle",
        "headline": "Zero-Copy Parsers Cut Latency by Half",
        "articleBody": "Modern HTML5 and JSON-LD pipelines can avoid redundant allocations by operating directly on indexed arenas.\n\nBenchmarks across fifty production news templates show steady memory reductions while preserving deterministic output ordering."
      }
    ]
  }
  </script>
</head>
<body>
  <div id="root"><noscript>Enable JavaScript to view comments.</noscript></div>
</body>
</html>"#;

const RENDERED_ARTICLE_WITH_JSONLD: &str = r#"<!doctype html>
<html lang="en">
<head>
  <title>Rendered Article</title>
  <script type="application/ld+json">
  {
    "@context": "https://schema.org",
    "@type": "Article",
    "headline": "Rendered Article",
    "articleBody": "This is the JSON-LD copy of the article body, which is long enough to exceed the threshold on its own if the DOM were empty."
  }
  </script>
</head>
<body>
  <article>
    <h1>Rendered Article</h1>
    <p>This is the full server-rendered DOM body that must remain authoritative whenever the DOM already carries substantial visible prose for the reader.</p>
  </article>
</body>
</html>"#;

#[test]
fn default_extract_omits_structured_field_and_leaves_spa_shell_empty() {
    let page = extract(NEXTJS_SPA_SHELL, ExtractOptions::default()).unwrap();
    assert!(page.structured.is_none());
    let serialized = serde_json::to_string(&page).unwrap();
    assert!(!serialized.contains("\"structured\""));
    assert!(page.text.trim().is_empty());
}

#[test]
fn opt_in_extracts_next_data_without_faking_body_from_website_description() {
    let page = extract_with_structured(NEXTJS_SPA_SHELL, ExtractOptions::default()).unwrap();
    let structured = page
        .structured
        .as_ref()
        .expect("structured must be present");
    assert_eq!(
        structured
            .next_data
            .as_ref()
            .and_then(|v| v.pointer("/props/pageProps/product/id"))
            .and_then(|v| v.as_str()),
        Some("sku-42")
    );
    assert_eq!(structured.json_ld.len(), 1);
    assert!(structured.article_body.is_none());
    // WebSite description must NOT replace an empty DOM body (no false success).
    assert!(page.text.trim().is_empty());
    assert!(page.markdown.trim().is_empty());
}

#[test]
fn opt_in_extracts_nuxt3_and_nuxt2_without_faking_body_from_organization() {
    let nuxt3 = extract_with_structured(NUXT3_SPA_SHELL, ExtractOptions::default()).unwrap();
    let s3 = nuxt3.structured.as_ref().expect("nuxt3 structured");
    assert!(s3.nuxt_data.is_some());
    assert!(s3.article_body.is_none());
    assert!(nuxt3.text.trim().is_empty());

    let nuxt2 = extract_with_structured(NUXT2_WINDOW_SHELL, ExtractOptions::default()).unwrap();
    let s2 = nuxt2.structured.as_ref().expect("nuxt2 structured");
    assert_eq!(
        s2.nuxt_data
            .as_ref()
            .and_then(|v| v.get("layout"))
            .and_then(|v| v.as_str()),
        Some("default")
    );
    assert!(nuxt2.text.trim().is_empty());
}

#[test]
fn opt_in_uses_json_ld_article_body_fallback_only_for_article_types() {
    // Default extract does not alter body.
    let default_page = extract(NEWS_ARTICLE_JSONLD_SHELL, ExtractOptions::default()).unwrap();
    assert!(default_page.structured.is_none());
    assert!(
        !default_page.text.contains("Zero-Copy") && !default_page.text.contains("indexed arenas")
    );

    // Opt-in extract populates `structured.article_body` and fills thin DOM body.
    let page = extract_with_structured(
        NEWS_ARTICLE_JSONLD_SHELL,
        ExtractOptions {
            page_url: Some("https://systems.example/post"),
            query: Some("benchmarks memory"),
            content_language: None,
        },
    )
    .unwrap();
    let structured = page.structured.as_ref().expect("structured present");
    assert!(structured.article_body.is_some());
    assert!(page.text.contains("indexed arenas"));
    assert!(page.markdown.contains("fifty production news templates"));
    assert_eq!(page.paragraphs.len(), 2);
}

#[test]
fn opt_in_preserves_rendered_dom_body_when_dom_already_has_content() {
    let page =
        extract_with_structured(RENDERED_ARTICLE_WITH_JSONLD, ExtractOptions::default()).unwrap();
    assert!(page
        .structured
        .as_ref()
        .and_then(|s| s.article_body.as_ref())
        .is_some());
    assert!(page.text.contains("full server-rendered DOM body"));
    assert!(!page.text.contains("JSON-LD copy of the article body"));
}

#[test]
fn github_blob_embedded_raw_lines_extracted_with_safe_fence() {
    let html = r#"<!doctype html><html><head><title>main.rs</title></head><body>
    <main><h1>axum/examples/graceful-shutdown/src/main.rs</h1><span>76 lines</span></main>
    <script type="application/json" data-target="react-app.embeddedData">{"payload":{"other":true}}</script>
    <script type="application/json" data-target="react-app.embeddedData">
    {"payload":{"codeViewBlobLayoutRoute.StyledBlob":{"language":"Rust","rawLines":[
      "//! ```not_rust",
      "//! cargo run",
      "//! ```",
      "async fn main() {",
      "    axum::serve(listener, app).with_graceful_shutdown(shutdown_signal()).await.unwrap();",
      "}"
    ]}}}
    </script></body></html>"#;
    let page = rustscrapling_extract::extract(
        html,
        ExtractOptions {
            page_url: Some(
                "https://github.com/tokio-rs/axum/blob/main/examples/graceful-shutdown/src/main.rs",
            ),
            query: None,
            content_language: None,
        },
    )
    .unwrap();
    assert!(
        page.text.contains("with_graceful_shutdown"),
        "{}",
        page.text
    );
    assert!(page.markdown.starts_with("````rust\n"), "{}", page.markdown);
    assert!(page.markdown.ends_with("\n````"), "{}", page.markdown);
    assert!(page.stats.extracted_chars >= 100);
}

#[test]
fn github_blob_preserves_dom_when_code_already_rendered() {
    let html = r#"<!doctype html><html><body>
    <main><pre>fn already_rendered_in_dom() { println!("hello world from dom"); }</pre></main>
    <script type="application/json" data-target="react-app.embeddedData">
    {"payload":{"blob":{"rawLines":["fn already_rendered_in_dom() { println!(\"hello world from dom\"); }"]}}}
    </script></body></html>"#;
    let page = rustscrapling_extract::extract(html, ExtractOptions::default()).unwrap();
    assert!(page.text.contains("already_rendered_in_dom"));
}
