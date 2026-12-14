//! Shared login-wall detection used by both content acceptance (#123) and
//! authenticated acquisition (#122 §3.5).
//!
//! A page is classified as a login wall when it has thin usable article prose
//! AND either:
//! - its final URL moved to a login/sign-in/SSO path or carries a login
//!   redirect query parameter (`redirect_to=`, `return_to=`, `next=`, etc.), OR
//! - its main content contains an `<input type="password">` (excluding
//!   sidebar/header/footer/nav chrome on normal articles).

use rustscrapling_dom::html5_backend::{parse_html, Html5Options};
use rustscrapling_dom::{Dom, NodeId, NodeKind};
use url::Url;

/// Maximum extracted visible characters for a page redirected to a login URL
/// to still be considered a login wall rather than a full content page.
pub const LOGIN_URL_MAX_EXTRACTED_CHARS: usize = 1_000;

/// Maximum extracted visible characters for a page with a main-body password
/// input to be considered a login wall rather than an article with an inline
/// form.
pub const PASSWORD_FORM_MAX_EXTRACTED_CHARS: usize = 400;

/// Why a page was classified as a login wall.
#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub enum LoginWallReason {
    /// Final URL is a login/sign-in/SSO endpoint with thin page content.
    LoginUrl,
    /// Page contains a non-chrome `input[type=password]` with thin page content.
    PasswordForm,
}

/// Detect whether `(final_url, html, extracted_chars)` represents a login wall.
///
/// Normal articles (including those with a login box in a sidebar, header,
/// footer, or nav) return `None`.
pub fn detect_login_wall(
    final_url: &str,
    html: &str,
    extracted_chars: usize,
) -> Option<LoginWallReason> {
    if extracted_chars < LOGIN_URL_MAX_EXTRACTED_CHARS && is_login_url(final_url) {
        return Some(LoginWallReason::LoginUrl);
    }
    if extracted_chars < PASSWORD_FORM_MAX_EXTRACTED_CHARS && has_main_password_input(html) {
        return Some(LoginWallReason::PasswordForm);
    }
    None
}

/// Whether `final_url` looks like a login, sign-in, or SSO gate.
pub fn is_login_url(final_url: &str) -> bool {
    let Ok(parsed) = Url::parse(final_url) else {
        return false;
    };
    let path_lower = parsed.path().to_ascii_lowercase();
    let has_login_segment = path_lower.split('/').any(|seg| {
        matches!(
            seg,
            "login" | "signin" | "sign-in" | "sign_in" | "sso" | "log-in" | "log_in"
        )
    });
    if has_login_segment {
        return true;
    }
    // Common redirect query parameters paired with auth/account/session paths
    // or standalone login redirects (`?redirect_to=`, `?return_to=`, `?next=`).
    let has_redirect_param = parsed.query_pairs().any(|(k, _)| {
        let key = k.to_ascii_lowercase();
        matches!(
            key.as_str(),
            "redirect_to" | "return_to" | "returnto" | "next" | "redirect_uri"
        )
    });
    if has_redirect_param {
        let has_auth_hint = path_lower.split('/').any(|seg| {
            matches!(
                seg,
                "auth" | "oauth" | "oauth2" | "session" | "sessions" | "account" | "accounts"
            )
        });
        // Explicit `redirect_to=` / `return_to=` are strong login redirect signals
        // on their own; generic `next=` requires an auth/session path or password form
        // so pagination URLs like `/posts?next=2` are not misclassified.
        let strong_param = parsed.query_pairs().any(|(k, _)| {
            let key = k.to_ascii_lowercase();
            matches!(
                key.as_str(),
                "redirect_to" | "return_to" | "returnto" | "redirect_uri"
            )
        });
        if strong_param || has_auth_hint {
            return true;
        }
    }
    false
}

/// Fast zero-allocation pre-check for whether `html` could possibly contain
/// an `<input type="password">` element.
#[inline]
pub(crate) fn has_password_input_fast(html: &str) -> bool {
    let bytes = html.as_bytes();
    crate::util::contains_ascii_ci(bytes, b"password")
        && crate::util::contains_ascii_ci(bytes, b"<input")
}

/// Whether `html` contains an `<input type="password">` outside chrome
/// containers (`<aside>`, `<nav>`, `<header>`, `<footer>`, or `.sidebar`).
pub fn has_main_password_input(html: &str) -> bool {
    // Fast zero-alloc pre-check before parsing HTML.
    if !has_password_input_fast(html) {
        return false;
    }
    let Ok(dom) = parse_html(html, &Html5Options::default()) else {
        return false;
    };
    for id in dom.descendants_or_self(dom.root) {
        let node = dom.node(id);
        if node.kind != NodeKind::Element || node.tag != "input" {
            continue;
        }
        let is_password = dom
            .attr(id, "type")
            .is_some_and(|t| t.trim().eq_ignore_ascii_case("password"));
        if !is_password {
            continue;
        }
        if !inside_chrome_container(&dom, id) {
            return true;
        }
    }
    false
}

fn inside_chrome_container(dom: &Dom, id: NodeId) -> bool {
    let mut cur = dom.parent(id);
    while let Some(ancestor) = cur {
        let node = dom.node(ancestor);
        if node.kind == NodeKind::Element {
            if matches!(node.tag.as_ref(), "aside" | "nav" | "header" | "footer") {
                return true;
            }
            if dom.attr(ancestor, "role").is_some_and(|r| {
                r.eq_ignore_ascii_case("complementary")
                    || r.eq_ignore_ascii_case("navigation")
                    || r.eq_ignore_ascii_case("banner")
                    || r.eq_ignore_ascii_case("contentinfo")
            }) {
                return true;
            }
            let is_sidebar_attr = |val: &str| {
                val.split(|c: char| !c.is_ascii_alphanumeric())
                    .any(|tok| tok.eq_ignore_ascii_case("sidebar"))
            };
            if dom.attr(ancestor, "class").is_some_and(is_sidebar_attr)
                || dom.attr(ancestor, "id").is_some_and(is_sidebar_attr)
            {
                return true;
            }
        }
        cur = dom.parent(ancestor);
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_login_url_patterns() {
        for url in [
            "https://qiita.com/login?redirect_to=%2Ftrend",
            "https://example.com/signin",
            "https://example.com/sso/start",
            "https://example.com/accounts/login/?next=/nasa/",
            "https://example.com/auth?next=/dashboard",
            "https://example.com/gate?return_to=/secret",
        ] {
            assert!(is_login_url(url), "expected login URL: {url}");
        }
        for url in [
            "https://example.com/articles/login-security-guide",
            "https://example.com/posts?next=2",
            "https://example.com/news/2026",
        ] {
            assert!(!is_login_url(url), "unexpected login URL: {url}");
        }
    }

    #[test]
    fn password_only_page_is_detected_but_sidebar_login_on_article_is_not() {
        let login_html = "<html><body><h1>Sign in</h1><form><input type='email'><input type='password'><button>Log in</button></form></body></html>";
        assert_eq!(
            detect_login_wall("https://example.com/account", login_html, 6),
            Some(LoginWallReason::PasswordForm)
        );

        let article_with_sidebar = "<html><body><article><h1>Rust Guide</h1><p>This article explains ownership and borrowing in detail.</p></article><aside class='sidebar'><form><input type='password'></form></aside></body></html>";
        assert_eq!(
            detect_login_wall(
                "https://example.com/articles/rust",
                article_with_sidebar,
                64
            ),
            None
        );
    }
}
