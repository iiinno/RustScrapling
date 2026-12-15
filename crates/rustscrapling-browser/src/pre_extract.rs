//! Bounded pre-extraction interaction pass for the browser tier (#133).
//!
//! Runs after page load / `wait_after_load` and before final DOM capture:
//! 1. **Consent banner dismissal**: detects known CMPs (OneTrust, Didomi,
//!    Quantcast, Sourcepoint, Usercentrics) and clicks ONLY reject /
//!    essential-only buttons (never accept-all), or hides unknown
//!    fixed-position consent overlays that block content.
//! 2. **In-page expand buttons**: clicks up to a strict bound (default 3) of
//!    safe in-page prose expand buttons (`続きを読む`, `もっと見る`,
//!    `Read more`, `Show more`), refusing login, purchase, external
//!    navigation (`a[href]` leaving the page), and form submit buttons.
//! 3. **Bounded lazy-load scroll**: incrementally scrolls while lazy-loaded
//!    prose increases document height or text length, stopping early once
//!    content stabilizes or the step cap is reached.
//!
//! All decision logic is pure Rust so unit tests can verify every safety
//! invariant deterministically without launching a browser.

use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::time::sleep;
use url::Url;

use crate::BrowserPage;

/// Strict default maximum number of in-page expand button clicks.
pub const DEFAULT_MAX_EXPAND_CLICKS: usize = 3;
/// Default maximum number of closed `<details>` elements opened when `unfold` is enabled.
pub const DEFAULT_MAX_UNFOLD_DETAILS: usize = 50;
/// Default maximum number of `aria-expanded="false"` accordions clicked when `unfold` is enabled.
pub const DEFAULT_MAX_UNFOLD_ACCORDIONS: usize = 20;
/// Default maximum number of `[role="tab"]` controls harvested when `unfold` is enabled.
pub const DEFAULT_MAX_UNFOLD_TABS: usize = 20;
/// Default maximum number of read-only expand clicks when `unfold` is enabled.
pub const DEFAULT_MAX_UNFOLD_EXPAND_CLICKS: usize = 6;
/// Default maximum number of incremental lazy-load scroll steps.
pub const DEFAULT_MAX_SCROLL_STEPS: usize = 4;
/// Default settle delay (ms) after each scroll step for lazy prose to render.
pub const DEFAULT_SCROLL_SETTLE_MS: u64 = 250;
/// Default settle delay (ms) after a consent or expand click.
pub const DEFAULT_INTERACTION_SETTLE_MS: u64 = 150;

fn default_max_unfold_details() -> usize {
    DEFAULT_MAX_UNFOLD_DETAILS
}

fn default_max_unfold_accordions() -> usize {
    DEFAULT_MAX_UNFOLD_ACCORDIONS
}

fn default_max_unfold_tabs() -> usize {
    DEFAULT_MAX_UNFOLD_TABS
}

fn default_max_unfold_expand_clicks() -> usize {
    DEFAULT_MAX_UNFOLD_EXPAND_CLICKS
}

/// Kind of pre-extraction interaction recorded in output metadata.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PerformedActionKind {
    Consent,
    Expand,
    Scroll,
}

/// One pre-extraction interaction performed on the page before DOM capture.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PerformedAction {
    pub kind: PerformedActionKind,
    pub target: String,
}

/// Configuration for the pre-extraction interaction pass.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PreExtractOptions {
    pub enabled: bool,
    pub dismiss_consent: bool,
    pub expand_content: bool,
    pub lazy_scroll: bool,
    /// Opt-in non-destructive UI auto-unfold & tab harvest (`--unfold`, #301).
    /// Disabled by default so D-018 hidden-element exclusion stays strict.
    #[serde(default)]
    pub unfold: bool,
    /// Opt-in CDP chart & canvas data probe (`--charts`, #290).
    /// Extracts Chart.js / ECharts / Highcharts / Plotly / ApexCharts / Vega
    /// data and raster chart fallback bounds into an embedded JSON script tag.
    #[serde(default)]
    pub extract_charts: bool,
    pub max_expand_clicks: usize,
    #[serde(default = "default_max_unfold_details")]
    pub max_unfold_details: usize,
    #[serde(default = "default_max_unfold_accordions")]
    pub max_unfold_accordions: usize,
    #[serde(default = "default_max_unfold_tabs")]
    pub max_unfold_tabs: usize,
    #[serde(default = "default_max_unfold_expand_clicks")]
    pub max_unfold_expand_clicks: usize,
    pub max_scroll_steps: usize,
    pub scroll_settle_ms: u64,
    pub interaction_settle_ms: u64,
    /// Optional playbook CSS selectors for reject/dismiss consent buttons.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub consent_selectors: Vec<String>,
    /// Optional playbook CSS selectors for safe in-page expand buttons.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub expand_selectors: Vec<String>,
    /// Optional playbook CSS selector for a scrollable container.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scroll_selector: Option<String>,
}

impl Default for PreExtractOptions {
    fn default() -> Self {
        Self {
            enabled: true,
            dismiss_consent: true,
            expand_content: true,
            lazy_scroll: true,
            unfold: false,
            extract_charts: false,
            max_expand_clicks: DEFAULT_MAX_EXPAND_CLICKS,
            max_unfold_details: DEFAULT_MAX_UNFOLD_DETAILS,
            max_unfold_accordions: DEFAULT_MAX_UNFOLD_ACCORDIONS,
            max_unfold_tabs: DEFAULT_MAX_UNFOLD_TABS,
            max_unfold_expand_clicks: DEFAULT_MAX_UNFOLD_EXPAND_CLICKS,
            max_scroll_steps: DEFAULT_MAX_SCROLL_STEPS,
            scroll_settle_ms: DEFAULT_SCROLL_SETTLE_MS,
            interaction_settle_ms: DEFAULT_INTERACTION_SETTLE_MS,
            consent_selectors: Vec::new(),
            expand_selectors: Vec::new(),
            scroll_selector: None,
        }
    }
}

impl PreExtractOptions {
    /// Disable the pre-extraction interaction pass completely.
    pub fn disabled() -> Self {
        Self {
            enabled: false,
            ..Self::default()
        }
    }
}

/// DOM descriptor for a potential consent button or fixed-position overlay.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConsentCandidate {
    pub index: usize,
    #[serde(default)]
    pub cmp: String,
    #[serde(default)]
    pub selector: String,
    #[serde(default)]
    pub tag: String,
    #[serde(default)]
    pub text: String,
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub classes: String,
    #[serde(default)]
    pub is_fixed_overlay: bool,
    #[serde(default)]
    pub is_clickable_control: bool,
}

/// Action selected by [`select_consent_action`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConsentDecision {
    Click { index: usize, target: String },
    HideOverlay { index: usize, target: String },
}

/// DOM descriptor for a potential in-page expand button.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExpandCandidate {
    pub index: usize,
    #[serde(default)]
    pub selector: String,
    #[serde(default)]
    pub tag: String,
    #[serde(default)]
    pub button_type: String,
    #[serde(default)]
    pub text: String,
    #[serde(default)]
    pub href: Option<String>,
    #[serde(default)]
    pub resolved_href: Option<String>,
    #[serde(default)]
    pub target_attr: String,
    #[serde(default)]
    pub in_form: bool,
    #[serde(default)]
    pub has_form_action: bool,
    #[serde(default)]
    pub mutating_method: String,
    #[serde(default)]
    pub onclick: String,
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub classes: String,
    #[serde(default)]
    pub disabled: bool,
    #[serde(default)]
    pub from_playbook: bool,
}

/// DOM descriptor for a closed `<details>` element considered by `--unfold`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DetailsCandidate {
    pub index: usize,
    #[serde(default)]
    pub selector: String,
    #[serde(default)]
    pub summary_text: String,
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub classes: String,
    #[serde(default)]
    pub hidden_ancestor: bool,
}

/// DOM descriptor for an `aria-expanded="false"` accordion/FAQ toggle considered by `--unfold`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccordionCandidate {
    pub index: usize,
    #[serde(default)]
    pub selector: String,
    #[serde(default)]
    pub tag: String,
    #[serde(default)]
    pub role: String,
    #[serde(default)]
    pub button_type: String,
    #[serde(default)]
    pub text: String,
    #[serde(default)]
    pub aria_expanded: String,
    #[serde(default)]
    pub aria_haspopup: String,
    #[serde(default)]
    pub href: Option<String>,
    #[serde(default)]
    pub resolved_href: Option<String>,
    #[serde(default)]
    pub target_attr: String,
    #[serde(default)]
    pub in_form: bool,
    #[serde(default)]
    pub has_form_action: bool,
    #[serde(default)]
    pub mutating_method: String,
    #[serde(default)]
    pub onclick: String,
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub classes: String,
    #[serde(default)]
    pub disabled: bool,
    #[serde(default)]
    pub in_chrome_landmark: bool,
}

/// DOM descriptor for a `[role="tab"]` control considered by `--unfold`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TabCandidate {
    pub index: usize,
    #[serde(default)]
    pub group_id: usize,
    #[serde(default)]
    pub selector: String,
    #[serde(default)]
    pub label: String,
    #[serde(default)]
    pub tag: String,
    #[serde(default)]
    pub button_type: String,
    #[serde(default)]
    pub aria_selected: String,
    #[serde(default)]
    pub aria_controls: String,
    #[serde(default)]
    pub href: Option<String>,
    #[serde(default)]
    pub resolved_href: Option<String>,
    #[serde(default)]
    pub target_attr: String,
    #[serde(default)]
    pub in_form: bool,
    #[serde(default)]
    pub has_form_action: bool,
    #[serde(default)]
    pub mutating_method: String,
    #[serde(default)]
    pub onclick: String,
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub classes: String,
    #[serde(default)]
    pub disabled: bool,
}

/// One harvested tab panel (tab name + captured inner HTML) ready for DOM injection.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HarvestedTab {
    pub label: String,
    pub html: String,
}

/// Action selected by [`select_expand_candidate`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExpandDecision {
    pub index: usize,
    pub target: String,
}

/// Document or container scroll geometry and rendered text length.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScrollMetrics {
    pub scroll_height: u64,
    pub client_height: u64,
    pub scroll_top: u64,
    pub text_len: u64,
}

/// Result of comparing scroll metrics before and after one scroll step.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScrollStepOutcome {
    Grew { height_delta: u64, text_delta: u64 },
    Stabilized,
}

const KNOWN_CMPS: &[&str] = &[
    "onetrust",
    "didomi",
    "quantcast",
    "sourcepoint",
    "usercentrics",
];

const ACCEPT_ALL_PHRASES: &[&str] = &[
    "accept all",
    "allow all",
    "agree all",
    "agree to all",
    "enable all",
    "accept & continue",
    "accept and continue",
    "agree & close",
    "agree and close",
    "accept cookies",
    "allow cookies",
    "i accept",
    "i agree",
    "yes, i agree",
    "ok, accept",
    "すべて同意",
    "全て同意",
    "すべて許可",
    "全て許可",
    "すべて承認",
    "全て承認",
    "同意して続行",
    "同意する",
    "承諾する",
    "許可する",
];

const ACCEPT_ALL_ATTR_TOKENS: &[&str] = &[
    "onetrust-accept-btn-handler",
    "accept-btn",
    "accept-all",
    "accept_all",
    "acceptall",
    "didomi-notice-agree-button",
    "agree-button",
    "agree-all",
    "allow-all",
    "uc-accept-all",
    "sp_choice_type_11",
];

const REJECT_PHRASES: &[&str] = &[
    "reject all",
    "reject non-essential",
    "reject optional",
    "reject",
    "decline all",
    "decline",
    "deny all",
    "deny",
    "refuse all",
    "refuse",
    "disagree",
    "do not consent",
    "do not accept",
    "essential only",
    "only essential",
    "necessary only",
    "only necessary",
    "strictly necessary",
    "use necessary cookies only",
    "continue without accepting",
    "continue without agreeing",
    "すべて拒否",
    "全て拒否",
    "拒否する",
    "拒否",
    "必須のみ",
    "必須クッキーのみ",
    "必要なクッキーのみ",
    "同意しない",
    "許可しない",
];

const KNOWN_CMP_REJECT_TOKENS: &[&str] = &[
    "onetrust-reject-all-handler",
    "ot-pc-refuse-all-handler",
    "didomi-notice-disagree-button",
    "didomi-continue-without-agreeing",
    "disagree-button",
    "qc-cmp2-disagree-btn",
    "sp_choice_type_13",
    "uc-deny-all-button",
    "uc-btn-deny-banner",
];

const EXPAND_PHRASES: &[&str] = &["続きを読む", "もっと見る", "read more", "show more"];

const UNFOLD_EXPAND_PHRASES: &[&str] = &[
    "すべて表示",
    "全て表示",
    "もっと表示",
    "すべて見る",
    "全て見る",
    "show all",
    "view all",
    "load more",
    "expand all",
    "see more",
    "see all",
];

const FORBIDDEN_EXPAND_TEXT_TOKENS: &[&str] = &[
    "login",
    "log in",
    "sign in",
    "signin",
    "sign up",
    "signup",
    "logout",
    "log out",
    "sign out",
    "signout",
    "register",
    "subscribe",
    "membership",
    "buy",
    "purchase",
    "checkout",
    "add to cart",
    "cart",
    "order",
    "pay",
    "payment",
    "pricing",
    "upgrade",
    "submit",
    "delete",
    "remove",
    "destroy",
    "unsubscribe",
    "revoke",
    "deactivate",
    "ログイン",
    "サインイン",
    "ログアウト",
    "サインアウト",
    "会員登録",
    "新規登録",
    "有料会員",
    "購入",
    "買う",
    "カート",
    "注文",
    "申し込む",
    "購読",
    "決済",
    "支払い",
    "送信",
    "削除",
    "消去",
    "退会",
    "解約",
];

const FORBIDDEN_EXPAND_ATTR_TOKENS: &[&str] = &[
    "login",
    "signin",
    "sign-in",
    "signup",
    "sign-up",
    "logout",
    "signout",
    "sign-out",
    "register",
    "checkout",
    "purchase",
    "buy-now",
    "add-to-cart",
    "paywall",
    "subscribe",
    "delete",
    "remove",
    "destroy",
    "submit",
    "form-submit",
    "post-action",
    "billing",
    "payment",
];

/// Unambiguous substring blocklist for `--unfold` interactive controls
/// (`aria-expanded="false"`, `[role="tab"]`, and unfold expand buttons).
const FORBIDDEN_UNFOLD_TEXT_SUBSTRINGS: &[&str] = &[
    "login",
    "log in",
    "sign in",
    "signin",
    "sign up",
    "signup",
    "logout",
    "log out",
    "sign out",
    "signout",
    "register",
    "subscribe",
    "unsubscribe",
    "membership",
    "purchase",
    "checkout",
    "add to cart",
    "payment",
    "upgrade",
    "submit",
    "delete",
    "remove",
    "destroy",
    "revoke",
    "deactivate",
    "ログイン",
    "サインイン",
    "ログアウト",
    "サインアウト",
    "会員登録",
    "新規登録",
    "有料会員",
    "購入",
    "買う",
    "カート",
    "注文",
    "申し込む",
    "購読",
    "決済",
    "支払い",
    "送信",
    "削除",
    "消去",
    "退会",
    "解約",
    "投稿",
];

/// Short ASCII tokens matched on word boundaries so words like "payload",
/// "border", or "postgresql" are never falsely rejected.
const FORBIDDEN_UNFOLD_TEXT_WORDS: &[&str] = &[
    "buy", "cart", "order", "pay", "post", "send", "drop", "erase", "auth",
];

const FORBIDDEN_ONCLICK_TOKENS: &[&str] = &[
    "submit(",
    "fetch(",
    "xmlhttprequest",
    ".post(",
    ".delete(",
    "delete",
    "remove",
    "logout",
    "signout",
    "checkout",
    "purchase",
    "confirm(",
];

fn normalize_text_into(raw: &str, out: &mut String) {
    out.clear();
    if raw.is_ascii() {
        let mut need_space = false;
        for &b in raw.as_bytes() {
            if b.is_ascii_whitespace() {
                if !out.is_empty() {
                    need_space = true;
                }
            } else {
                if need_space {
                    out.push(' ');
                    need_space = false;
                }
                out.push(b.to_ascii_lowercase() as char);
            }
        }
        return;
    }
    let mut first = true;
    for part in raw.split_whitespace() {
        if !first {
            out.push(' ');
        }
        first = false;
        for ch in part.chars() {
            for lower in ch.to_lowercase() {
                out.push(lower);
            }
        }
    }
}

fn normalize_text(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    normalize_text_into(raw, &mut out);
    out
}

#[inline]
fn fields_contain_any_ascii_token(fields: &[&str], tokens: &[&str]) -> bool {
    for &field in fields {
        if field.is_empty() {
            continue;
        }
        let bytes = field.as_bytes();
        for &tok in tokens {
            if crate::network::contains_ascii_ignore_case(bytes, tok.as_bytes()) {
                return true;
            }
        }
    }
    false
}

#[inline]
fn is_reject_or_essential_normalized(text: &str) -> bool {
    if text.is_empty() || text.chars().count() > 80 {
        return false;
    }
    REJECT_PHRASES.iter().any(|p| text.contains(p))
}

fn is_accept_all_candidate_with_normalized(c: &ConsentCandidate, normalized_text: &str) -> bool {
    // Reject-prefixed phrases like "do not accept" or "同意しない" are NOT accept-all.
    if is_reject_or_essential_normalized(normalized_text) {
        return false;
    }
    if ACCEPT_ALL_PHRASES
        .iter()
        .any(|p| normalized_text.contains(p))
    {
        return true;
    }
    let fields = [c.id.as_str(), c.classes.as_str(), c.selector.as_str()];
    if fields_contain_any_ascii_token(&fields, ACCEPT_ALL_ATTR_TOKENS) {
        return true;
    }
    // Quantcast primary mode button is Accept All.
    if c.cmp == "quantcast" && fields_contain_any_ascii_token(&fields, &["mode=\"primary\""]) {
        return true;
    }
    false
}

/// Returns true if a consent candidate appears to be an accept-all / agree button.
pub fn is_accept_all_candidate(c: &ConsentCandidate) -> bool {
    let text = normalize_text(&c.text);
    is_accept_all_candidate_with_normalized(c, &text)
}

/// Returns true if text explicitly indicates rejecting or keeping essential-only cookies.
pub fn is_reject_or_essential_text(raw: &str) -> bool {
    let text = normalize_text(raw);
    is_reject_or_essential_normalized(&text)
}

/// Returns true if a candidate matches a known CMP reject-only selector/id/class.
pub fn is_known_cmp_reject_candidate(c: &ConsentCandidate) -> bool {
    fields_contain_any_ascii_token(
        &[c.id.as_str(), c.classes.as_str(), c.selector.as_str()],
        KNOWN_CMP_REJECT_TOKENS,
    )
}

/// Select the safest consent dismissal action from DOM candidates.
///
/// Priority:
/// 1. Playbook-provided consent selector (still guarded against accept-all).
/// 2. Known CMP (OneTrust, Didomi, Quantcast, Sourcepoint, Usercentrics) reject/essential button.
/// 3. Generic consent banner reject/essential button.
/// 4. Unknown fixed-position consent overlay -> hide cleanly.
///
/// NEVER selects an accept-all button.
pub fn select_consent_action(candidates: &[ConsentCandidate]) -> Option<ConsentDecision> {
    let mut text_buf = String::new();

    // 1. Custom playbook selector (reject-only safety invariant still enforced).
    for c in candidates {
        if c.cmp == "playbook" && c.is_clickable_control {
            normalize_text_into(&c.text, &mut text_buf);
            if !is_accept_all_candidate_with_normalized(c, &text_buf) {
                return Some(ConsentDecision::Click {
                    index: c.index,
                    target: format!("playbook:{}", display_target(&c.selector, &c.text)),
                });
            }
        }
    }

    // 2. Known CMP reject / essential-only buttons.
    for c in candidates {
        if c.is_clickable_control && KNOWN_CMPS.contains(&c.cmp.as_str()) {
            normalize_text_into(&c.text, &mut text_buf);
            if !is_accept_all_candidate_with_normalized(c, &text_buf)
                && (is_known_cmp_reject_candidate(c)
                    || is_reject_or_essential_normalized(&text_buf))
            {
                return Some(ConsentDecision::Click {
                    index: c.index,
                    target: format!("{}:{}", c.cmp, display_target(&c.selector, &c.text)),
                });
            }
        }
    }

    // 3. Generic consent banner reject / essential-only buttons.
    for c in candidates {
        if c.is_clickable_control && c.cmp == "generic" {
            normalize_text_into(&c.text, &mut text_buf);
            if is_reject_or_essential_normalized(&text_buf)
                && !is_accept_all_candidate_with_normalized(c, &text_buf)
            {
                return Some(ConsentDecision::Click {
                    index: c.index,
                    target: display_target(&c.selector, &c.text),
                });
            }
        }
    }

    // 4. Unknown fixed-position consent overlay blocking content -> hide element.
    for c in candidates {
        if c.is_fixed_overlay {
            return Some(ConsentDecision::HideOverlay {
                index: c.index,
                target: format!("hide-overlay:{}", display_target(&c.selector, &c.id)),
            });
        }
    }

    None
}

#[inline]
fn is_expand_button_text_normalized(text: &str) -> bool {
    if text.is_empty() || text.chars().count() > 40 {
        return false;
    }
    EXPAND_PHRASES.iter().any(|phrase| text.contains(phrase))
}

#[inline]
fn is_unfold_expand_button_text_normalized(text: &str) -> bool {
    if text.is_empty() || text.chars().count() > 48 {
        return false;
    }
    UNFOLD_EXPAND_PHRASES
        .iter()
        .any(|phrase| text.contains(phrase))
}

/// Returns true if button text matches one of the safe prose expand labels.
pub fn is_expand_button_text(raw: &str) -> bool {
    let text = normalize_text(raw);
    is_expand_button_text_normalized(&text)
}

/// Returns true if button text matches one of the extended read-only unfold labels
/// enabled only when `--unfold` is explicitly requested.
pub fn is_unfold_expand_button_text(raw: &str) -> bool {
    let text = normalize_text(raw);
    is_unfold_expand_button_text_normalized(&text)
}

fn contains_ascii_word(haystack: &str, word: &str) -> bool {
    haystack
        .split(|ch: char| !ch.is_ascii_alphanumeric())
        .any(|part| part == word)
}

fn is_mutating_http_method(raw: &str) -> bool {
    let trimmed = raw.trim();
    !trimmed.is_empty() && !trimmed.eq_ignore_ascii_case("get")
}

struct ControlGuard<'a> {
    tag: &'a str,
    button_type: &'a str,
    text: &'a str,
    href: Option<&'a str>,
    resolved_href: Option<&'a str>,
    target_attr: &'a str,
    in_form: bool,
    has_form_action: bool,
    mutating_method: &'a str,
    onclick: &'a str,
    id: &'a str,
    classes: &'a str,
    selector: &'a str,
    disabled: bool,
}

fn is_non_destructive_control_with_buf(
    c: &ControlGuard<'_>,
    page_url: &str,
    parsed_page_url: &mut Option<Option<Url>>,
    strict_expand_words: bool,
    text_buf: &mut String,
) -> bool {
    if c.disabled {
        return false;
    }

    // Never click form submit/image/reset controls.
    if c.tag.eq_ignore_ascii_case("input")
        && (c.button_type.eq_ignore_ascii_case("submit")
            || c.button_type.eq_ignore_ascii_case("image")
            || c.button_type.eq_ignore_ascii_case("reset"))
    {
        return false;
    }
    if c.tag.eq_ignore_ascii_case("button") {
        if c.button_type.eq_ignore_ascii_case("submit")
            || c.button_type.eq_ignore_ascii_case("reset")
        {
            return false;
        }
        // HTML default <button> inside <form> without explicit type="button" submits the form.
        if c.in_form && !c.button_type.eq_ignore_ascii_case("button") {
            return false;
        }
    }
    if c.has_form_action || is_mutating_http_method(c.mutating_method) {
        return false;
    }

    if !c.onclick.is_empty()
        && fields_contain_any_ascii_token(&[c.onclick], FORBIDDEN_ONCLICK_TOKENS)
    {
        return false;
    }

    // Never follow links that open a new tab or navigate off-page.
    if c.target_attr.eq_ignore_ascii_case("_blank") {
        return false;
    }
    if c.tag.eq_ignore_ascii_case("a") {
        if let Some(raw_href) = c.href {
            if !is_safe_in_page_href_cached(raw_href, c.resolved_href, page_url, parsed_page_url) {
                return false;
            }
        }
    }

    // Never click login, purchase, checkout, delete, POST, or submit controls.
    normalize_text_into(c.text, text_buf);
    if strict_expand_words {
        if FORBIDDEN_EXPAND_TEXT_TOKENS
            .iter()
            .any(|tok| text_buf.contains(tok))
        {
            return false;
        }
    } else if FORBIDDEN_UNFOLD_TEXT_SUBSTRINGS
        .iter()
        .any(|tok| text_buf.contains(tok))
        || FORBIDDEN_UNFOLD_TEXT_WORDS
            .iter()
            .any(|word| contains_ascii_word(text_buf, word))
    {
        return false;
    }

    !fields_contain_any_ascii_token(
        &[c.id, c.classes, c.selector, c.href.unwrap_or("")],
        FORBIDDEN_EXPAND_ATTR_TOKENS,
    )
}

fn is_safe_in_page_href_cached(
    raw_href: &str,
    resolved_href: Option<&str>,
    page_url: &str,
    parsed_page_url: &mut Option<Option<Url>>,
) -> bool {
    let trimmed = raw_href.trim();
    if trimmed.is_empty() || trimmed.starts_with('#') {
        return true;
    }
    if trimmed.eq_ignore_ascii_case("javascript:void(0)")
        || trimmed.eq_ignore_ascii_case("javascript:void(0);")
        || trimmed.eq_ignore_ascii_case("javascript:;")
        || trimmed.eq_ignore_ascii_case("javascript:")
    {
        return true;
    }
    // Check if resolved URL stays on the exact same page (ignoring fragment).
    let Some(resolved) = resolved_href else {
        return false;
    };
    if !resolved.contains('#') {
        return false;
    }
    let current = parsed_page_url.get_or_insert_with(|| {
        Url::parse(page_url).ok().map(|mut u| {
            u.set_fragment(None);
            u
        })
    });
    if let Some(current) = current.as_ref() {
        if let Ok(mut target) = Url::parse(resolved) {
            target.set_fragment(None);
            if current == &target {
                return true;
            }
        }
    }
    false
}

/// Returns true if an expand candidate is safe to click (in-page prose expansion only).
pub fn is_safe_expand_candidate(c: &ExpandCandidate, page_url: &str) -> bool {
    is_safe_expand_candidate_for_mode(c, page_url, false)
}

fn is_safe_expand_candidate_cached(
    c: &ExpandCandidate,
    page_url: &str,
    parsed_page_url: &mut Option<Option<Url>>,
    unfold: bool,
    text_buf: &mut String,
) -> bool {
    let guard = ControlGuard {
        tag: &c.tag,
        button_type: &c.button_type,
        text: &c.text,
        href: c.href.as_deref(),
        resolved_href: c.resolved_href.as_deref(),
        target_attr: &c.target_attr,
        in_form: c.in_form,
        has_form_action: c.has_form_action,
        mutating_method: &c.mutating_method,
        onclick: &c.onclick,
        id: &c.id,
        classes: &c.classes,
        selector: &c.selector,
        disabled: c.disabled,
    };
    if !is_non_destructive_control_with_buf(&guard, page_url, parsed_page_url, true, text_buf) {
        return false;
    }

    // Must match playbook selector or safe expand button text.
    c.from_playbook
        || is_expand_button_text_normalized(text_buf)
        || (unfold && is_unfold_expand_button_text_normalized(text_buf))
}

/// Returns true if an expand candidate is safe to click under the given `unfold` mode.
pub fn is_safe_expand_candidate_for_mode(
    c: &ExpandCandidate,
    page_url: &str,
    unfold: bool,
) -> bool {
    let mut parsed_page_url = None;
    let mut text_buf = String::new();
    is_safe_expand_candidate_cached(c, page_url, &mut parsed_page_url, unfold, &mut text_buf)
}

/// Choose the next safe in-page expand button to click.
pub fn select_expand_candidate(
    candidates: &[ExpandCandidate],
    page_url: &str,
) -> Option<ExpandDecision> {
    select_expand_candidate_for_mode(candidates, page_url, false)
}

/// Choose the next safe in-page expand button to click under the given `unfold` mode.
pub fn select_expand_candidate_for_mode(
    candidates: &[ExpandCandidate],
    page_url: &str,
    unfold: bool,
) -> Option<ExpandDecision> {
    let mut parsed_page_url = None;
    let mut text_buf = String::new();
    candidates
        .iter()
        .find(|c| {
            is_safe_expand_candidate_cached(
                c,
                page_url,
                &mut parsed_page_url,
                unfold,
                &mut text_buf,
            )
        })
        .map(|c| ExpandDecision {
            index: c.index,
            target: display_target(&c.selector, &c.text),
        })
}

/// Returns true if a closed `<details>` candidate is safe to unfold.
///
/// Opening `<details>` only sets the DOM `open` attribute (never triggers form
/// submission or network mutations), so only hidden-ancestor traps are excluded.
pub fn is_safe_unfold_details_candidate(c: &DetailsCandidate) -> bool {
    !c.hidden_ancestor
}

/// Select up to `max_details` safe closed `<details>` elements to unfold.
pub fn select_unfold_details(
    candidates: &[DetailsCandidate],
    max_details: usize,
) -> Vec<DetailsCandidate> {
    candidates
        .iter()
        .filter(|c| is_safe_unfold_details_candidate(c))
        .take(max_details)
        .cloned()
        .collect()
}

fn is_safe_unfold_accordion_candidate_cached(
    c: &AccordionCandidate,
    page_url: &str,
    parsed_page_url: &mut Option<Option<Url>>,
    text_buf: &mut String,
) -> bool {
    if !c.aria_expanded.eq_ignore_ascii_case("false") {
        return false;
    }
    if c.role.eq_ignore_ascii_case("tab") {
        return false;
    }
    if c.in_chrome_landmark {
        return false;
    }
    let haspopup = c.aria_haspopup.trim();
    if !haspopup.is_empty() && !haspopup.eq_ignore_ascii_case("false") {
        return false;
    }
    let guard = ControlGuard {
        tag: &c.tag,
        button_type: &c.button_type,
        text: &c.text,
        href: c.href.as_deref(),
        resolved_href: c.resolved_href.as_deref(),
        target_attr: &c.target_attr,
        in_form: c.in_form,
        has_form_action: c.has_form_action,
        mutating_method: &c.mutating_method,
        onclick: &c.onclick,
        id: &c.id,
        classes: &c.classes,
        selector: &c.selector,
        disabled: c.disabled,
    };
    is_non_destructive_control_with_buf(&guard, page_url, parsed_page_url, false, text_buf)
}

/// Returns true if an `aria-expanded="false"` accordion/FAQ toggle is safe to click.
pub fn is_safe_unfold_accordion_candidate(c: &AccordionCandidate, page_url: &str) -> bool {
    let mut parsed_page_url = None;
    let mut text_buf = String::new();
    is_safe_unfold_accordion_candidate_cached(c, page_url, &mut parsed_page_url, &mut text_buf)
}

/// Choose the next safe `aria-expanded="false"` accordion toggle to click.
pub fn select_unfold_accordion_candidate(
    candidates: &[AccordionCandidate],
    page_url: &str,
) -> Option<ExpandDecision> {
    let mut parsed_page_url = None;
    let mut text_buf = String::new();
    candidates
        .iter()
        .find(|c| {
            is_safe_unfold_accordion_candidate_cached(
                c,
                page_url,
                &mut parsed_page_url,
                &mut text_buf,
            )
        })
        .map(|c| ExpandDecision {
            index: c.index,
            target: format!("accordion:{}", display_target(&c.selector, &c.text)),
        })
}

fn is_safe_unfold_tab_candidate_cached(
    c: &TabCandidate,
    page_url: &str,
    parsed_page_url: &mut Option<Option<Url>>,
    text_buf: &mut String,
) -> bool {
    let guard = ControlGuard {
        tag: &c.tag,
        button_type: &c.button_type,
        text: &c.label,
        href: c.href.as_deref(),
        resolved_href: c.resolved_href.as_deref(),
        target_attr: &c.target_attr,
        in_form: c.in_form,
        has_form_action: c.has_form_action,
        mutating_method: &c.mutating_method,
        onclick: &c.onclick,
        id: &c.id,
        classes: &c.classes,
        selector: &c.selector,
        disabled: c.disabled,
    };
    is_non_destructive_control_with_buf(&guard, page_url, parsed_page_url, false, text_buf)
}

/// Returns true if a `[role="tab"]` control is safe to click for tab harvesting.
pub fn is_safe_unfold_tab_candidate(c: &TabCandidate, page_url: &str) -> bool {
    let mut parsed_page_url = None;
    let mut text_buf = String::new();
    is_safe_unfold_tab_candidate_cached(c, page_url, &mut parsed_page_url, &mut text_buf)
}

/// Select safe `[role="tab"]` controls in document order for tablists that have
/// at least 2 safe tabs, bounded by `max_tabs`.
pub fn select_unfold_tabs(
    candidates: &[TabCandidate],
    page_url: &str,
    max_tabs: usize,
) -> Vec<TabCandidate> {
    if max_tabs == 0 {
        return Vec::new();
    }
    let mut parsed_page_url = None;
    let mut text_buf = String::new();
    let mut safe: Vec<&TabCandidate> = Vec::with_capacity(candidates.len());
    let mut group_counts = std::collections::HashMap::<usize, usize>::new();
    for c in candidates {
        if is_safe_unfold_tab_candidate_cached(c, page_url, &mut parsed_page_url, &mut text_buf) {
            *group_counts.entry(c.group_id).or_insert(0) += 1;
            safe.push(c);
        }
    }
    safe.into_iter()
        .filter(|c| group_counts.get(&c.group_id).copied().unwrap_or(0) >= 2)
        .take(max_tabs)
        .cloned()
        .collect()
}

fn push_escaped_html(out: &mut String, raw: &str) {
    let bytes = raw.as_bytes();
    let mut last = 0;
    for (i, &b) in bytes.iter().enumerate() {
        let esc = match b {
            b'&' => "&amp;",
            b'<' => "&lt;",
            b'>' => "&gt;",
            b'"' => "&quot;",
            _ => continue,
        };
        if last < i {
            out.push_str(&raw[last..i]);
        }
        out.push_str(esc);
        last = i + 1;
    }
    if last < bytes.len() {
        out.push_str(&raw[last..]);
    }
}

/// Render harvested tab panels as a visible semantic `<section>` with `<h3>`
/// headings so `rustscrapling-extract` captures every tab in document order.
pub fn build_tab_harvest_html(tabs: &[HarvestedTab]) -> String {
    let mut total_bytes = 0usize;
    let mut non_empty_count = 0usize;
    for t in tabs {
        let html = t.html.trim();
        if !html.is_empty() {
            non_empty_count += 1;
            total_bytes += html.len() + t.label.len() + 48;
        }
    }
    if non_empty_count == 0 {
        return String::new();
    }
    let mut out = String::with_capacity(total_bytes + 56);
    out.push_str("<section data-rs-unfolded-tabs=\"1\">");
    let mut idx = 0usize;
    for tab in tabs {
        let html = tab.html.trim();
        if html.is_empty() {
            continue;
        }
        idx += 1;
        out.push_str("<div data-rs-unfolded-tab=\"1\"><h3>");
        let label = tab.label.trim();
        if label.is_empty() {
            use std::fmt::Write as _;
            let _ = write!(out, "Tab {idx}");
        } else {
            push_escaped_html(&mut out, label);
        }
        out.push_str("</h3>");
        out.push_str(html);
        out.push_str("</div>");
    }
    out.push_str("</section>");
    out
}

/// Whether the document/container has scrollable overflow worth probing.
pub fn should_scroll_initial(metrics: ScrollMetrics) -> bool {
    metrics.scroll_height > metrics.client_height && metrics.client_height > 0
}

/// Next incremental scroll position, bounded by `scroll_height`.
pub fn next_scroll_position(metrics: ScrollMetrics) -> u64 {
    let step = metrics.client_height.max(800);
    metrics
        .scroll_top
        .saturating_add(step)
        .min(metrics.scroll_height)
}

/// Evaluate whether a scroll step loaded additional prose or stabilized.
pub fn evaluate_scroll_step(before: ScrollMetrics, after: ScrollMetrics) -> ScrollStepOutcome {
    let height_delta = after.scroll_height.saturating_sub(before.scroll_height);
    let text_delta = after.text_len.saturating_sub(before.text_len);
    if height_delta > 0 || text_delta > 0 {
        ScrollStepOutcome::Grew {
            height_delta,
            text_delta,
        }
    } else {
        ScrollStepOutcome::Stabilized
    }
}

fn display_target(selector: &str, label: &str) -> String {
    let sel = selector.trim();
    let max_chars = if sel.is_empty() { 48 } else { 32 };
    let mut lbl = String::with_capacity(label.len().min(max_chars * 4));
    let mut count = 0usize;
    let mut need_space = false;
    for ch in label.chars() {
        if ch.is_whitespace() {
            if !lbl.is_empty() {
                need_space = true;
            }
        } else {
            if need_space {
                if count >= max_chars {
                    break;
                }
                lbl.push(' ');
                count += 1;
                need_space = false;
            }
            if count >= max_chars {
                break;
            }
            lbl.push(ch);
            count += 1;
        }
    }
    match (sel.is_empty(), lbl.is_empty()) {
        (false, false) => {
            if sel.contains(&lbl) {
                sel.to_owned()
            } else {
                format!("{sel} ({lbl})")
            }
        }
        (false, true) => sel.to_owned(),
        (true, false) => lbl,
        (true, true) => "element".to_owned(),
    }
}

/// Run the full bounded pre-extraction pass on `page`.
///
/// Best-effort: JS evaluation failures or non-object mock responses never fail
/// the navigation; performed actions are returned in execution order.
pub async fn run_pre_extract(
    page: &BrowserPage,
    options: &PreExtractOptions,
) -> Vec<PerformedAction> {
    if !options.enabled {
        return Vec::new();
    }
    let mut actions = Vec::new();

    if options.dismiss_consent {
        if let Some(action) = run_consent_pass(page, options).await {
            actions.push(action);
            if options.interaction_settle_ms > 0 {
                sleep(Duration::from_millis(options.interaction_settle_ms)).await;
            }
        }
    }

    if options.unfold {
        if options.max_unfold_details > 0 {
            let details_actions = run_unfold_details_pass(page, options).await;
            actions.extend(details_actions);
        }
        if options.max_unfold_accordions > 0 {
            let accordion_actions = run_unfold_accordion_pass(page, options).await;
            actions.extend(accordion_actions);
        }
        if options.max_unfold_tabs > 0 {
            let tab_actions = run_unfold_tabs_pass(page, options).await;
            actions.extend(tab_actions);
        }
    }

    let effective_expand_cap = if options.unfold {
        options
            .max_expand_clicks
            .max(options.max_unfold_expand_clicks)
    } else {
        options.max_expand_clicks
    };
    if options.expand_content && effective_expand_cap > 0 {
        let expand_actions = run_expand_pass(page, options, effective_expand_cap).await;
        actions.extend(expand_actions);
    }

    if options.lazy_scroll && options.max_scroll_steps > 0 {
        let scroll_actions = run_scroll_pass(page, options).await;
        actions.extend(scroll_actions);
    }

    if options.extract_charts {
        if let Some(action) = run_chart_probe_pass(page).await {
            actions.push(action);
        }
    }

    actions
}

async fn run_consent_pass(
    page: &BrowserPage,
    options: &PreExtractOptions,
) -> Option<PerformedAction> {
    let probe_js = build_consent_probe_js(&options.consent_selectors);
    let mut value = page.evaluate(&probe_js).await.ok()?;
    let candidates_val = value.get_mut("candidates")?.take();
    let candidates: Vec<ConsentCandidate> = serde_json::from_value(candidates_val).ok()?;
    let decision = select_consent_action(&candidates)?;
    let (action_js, target) = match decision {
        ConsentDecision::Click { index, target } => (build_consent_click_js(index), target),
        ConsentDecision::HideOverlay { index, target } => (build_consent_hide_js(index), target),
    };
    let applied = page
        .evaluate(&action_js)
        .await
        .ok()
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    if applied {
        Some(PerformedAction {
            kind: PerformedActionKind::Consent,
            target,
        })
    } else {
        None
    }
}

async fn run_unfold_details_pass(
    page: &BrowserPage,
    options: &PreExtractOptions,
) -> Vec<PerformedAction> {
    let probe_js = build_unfold_details_probe_js();
    let Ok(mut value) = page.evaluate(&probe_js).await else {
        return Vec::new();
    };
    let Some(candidates_val) = value.get_mut("candidates").map(Value::take) else {
        return Vec::new();
    };
    let Ok(candidates) = serde_json::from_value::<Vec<DetailsCandidate>>(candidates_val) else {
        return Vec::new();
    };
    let selected = select_unfold_details(&candidates, options.max_unfold_details);
    if selected.is_empty() {
        return Vec::new();
    }
    let indices: Vec<usize> = selected.iter().map(|c| c.index).collect();
    let open_js = build_unfold_details_open_js(&indices);
    let opened = page
        .evaluate(&open_js)
        .await
        .ok()
        .and_then(|v| v.as_u64())
        .unwrap_or(0) as usize;
    if opened == 0 {
        return Vec::new();
    }
    selected
        .into_iter()
        .take(opened)
        .map(|c| PerformedAction {
            kind: PerformedActionKind::Expand,
            target: format!("details:{}", display_target(&c.selector, &c.summary_text)),
        })
        .collect()
}

async fn run_unfold_accordion_pass(
    page: &BrowserPage,
    options: &PreExtractOptions,
) -> Vec<PerformedAction> {
    let mut performed = Vec::new();
    let probe_js = build_unfold_accordion_probe_js();
    for _ in 0..options.max_unfold_accordions {
        let Ok(mut value) = page.evaluate(&probe_js).await else {
            break;
        };
        let Some(candidates_val) = value.get_mut("candidates").map(Value::take) else {
            break;
        };
        let page_url = value
            .get("page_url")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let Ok(candidates) = serde_json::from_value::<Vec<AccordionCandidate>>(candidates_val)
        else {
            break;
        };
        let Some(decision) = select_unfold_accordion_candidate(&candidates, page_url) else {
            break;
        };
        let click_js = build_unfold_accordion_click_js(decision.index);
        let clicked = page
            .evaluate(&click_js)
            .await
            .ok()
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        if !clicked {
            break;
        }
        performed.push(PerformedAction {
            kind: PerformedActionKind::Expand,
            target: decision.target,
        });
        if options.interaction_settle_ms > 0 {
            sleep(Duration::from_millis(options.interaction_settle_ms)).await;
        }
    }
    performed
}

async fn run_unfold_tabs_pass(
    page: &BrowserPage,
    options: &PreExtractOptions,
) -> Vec<PerformedAction> {
    let mut performed = Vec::new();
    let probe_js = build_unfold_tabs_probe_js();
    let Ok(mut value) = page.evaluate(&probe_js).await else {
        return performed;
    };
    let Some(candidates_val) = value.get_mut("candidates").map(Value::take) else {
        return performed;
    };
    let page_url = value
        .get("page_url")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let Ok(candidates) = serde_json::from_value::<Vec<TabCandidate>>(candidates_val) else {
        return performed;
    };
    let selected = select_unfold_tabs(&candidates, page_url, options.max_unfold_tabs);
    if selected.is_empty() {
        let _ = page.evaluate(&build_unfold_tabs_cleanup_js()).await;
        return performed;
    }

    let mut group_order = Vec::<usize>::new();
    let mut harvested_by_group = std::collections::HashMap::<usize, Vec<HarvestedTab>>::new();

    for tab in &selected {
        if !group_order.contains(&tab.group_id) {
            group_order.push(tab.group_id);
        }
        let activate_js = build_unfold_tab_activate_js(tab.index);
        let activated = page
            .evaluate(&activate_js)
            .await
            .ok()
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        if !activated {
            continue;
        }
        if !tab.aria_selected.eq_ignore_ascii_case("true") && options.interaction_settle_ms > 0 {
            sleep(Duration::from_millis(options.interaction_settle_ms)).await;
        }
        let capture_js = build_unfold_tab_capture_js(tab.index, tab.group_id);
        if let Ok(captured) = page.evaluate(&capture_js).await {
            let html = captured
                .get("html")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            let label = captured
                .get("label")
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
                .unwrap_or(&tab.label)
                .to_owned();
            if !html.trim().is_empty() {
                harvested_by_group
                    .entry(tab.group_id)
                    .or_default()
                    .push(HarvestedTab { label, html });
                performed.push(PerformedAction {
                    kind: PerformedActionKind::Expand,
                    target: format!("tab:{}", display_target(&tab.selector, &tab.label)),
                });
            }
        }
    }

    for group_id in group_order {
        if let Some(tabs) = harvested_by_group.get(&group_id) {
            let combined_html = build_tab_harvest_html(tabs);
            if !combined_html.is_empty() {
                let inject_js = build_unfold_tab_inject_js(group_id, &combined_html);
                let _ = page.evaluate(&inject_js).await;
            }
        }
    }

    let _ = page.evaluate(&build_unfold_tabs_cleanup_js()).await;
    performed
}

async fn run_expand_pass(
    page: &BrowserPage,
    options: &PreExtractOptions,
    max_clicks: usize,
) -> Vec<PerformedAction> {
    let mut performed = Vec::new();
    let probe_js = build_expand_probe_js(&options.expand_selectors);
    for _ in 0..max_clicks {
        let Ok(mut value) = page.evaluate(&probe_js).await else {
            break;
        };
        let Some(candidates_val) = value.get_mut("candidates").map(Value::take) else {
            break;
        };
        let page_url = value
            .get("page_url")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let Ok(candidates) = serde_json::from_value::<Vec<ExpandCandidate>>(candidates_val) else {
            break;
        };
        let Some(decision) =
            select_expand_candidate_for_mode(&candidates, page_url, options.unfold)
        else {
            break;
        };
        let click_js = build_expand_click_js(decision.index);
        let clicked = page
            .evaluate(&click_js)
            .await
            .ok()
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        if !clicked {
            break;
        }
        performed.push(PerformedAction {
            kind: PerformedActionKind::Expand,
            target: decision.target,
        });
        if options.interaction_settle_ms > 0 {
            sleep(Duration::from_millis(options.interaction_settle_ms)).await;
        }
    }
    performed
}

async fn run_scroll_pass(page: &BrowserPage, options: &PreExtractOptions) -> Vec<PerformedAction> {
    let mut performed = Vec::new();
    let measure_js = build_scroll_measure_js(options.scroll_selector.as_deref());
    let Some(mut current) = measure_scroll(page, &measure_js).await else {
        return performed;
    };
    if !should_scroll_initial(current) {
        return performed;
    }

    for step in 1..=options.max_scroll_steps {
        let next_y = next_scroll_position(current);
        let scroll_js = build_scroll_to_js(options.scroll_selector.as_deref(), next_y);
        if page.evaluate(&scroll_js).await.is_err() {
            break;
        }
        if options.scroll_settle_ms > 0 {
            sleep(Duration::from_millis(options.scroll_settle_ms)).await;
        }
        let Some(after) = measure_scroll(page, &measure_js).await else {
            break;
        };
        match evaluate_scroll_step(current, after) {
            ScrollStepOutcome::Grew {
                height_delta,
                text_delta,
            } => {
                let target = match options.scroll_selector.as_deref() {
                    Some(sel) => format!(
                        "{sel} step={step} y={next_y} (+{height_delta}h/+{text_delta}chars)"
                    ),
                    None => format!(
                        "window step={step} y={next_y} (+{height_delta}h/+{text_delta}chars)"
                    ),
                };
                performed.push(PerformedAction {
                    kind: PerformedActionKind::Scroll,
                    target,
                });
                current = after;
            }
            ScrollStepOutcome::Stabilized => {
                break;
            }
        }
    }
    performed
}

async fn measure_scroll(page: &BrowserPage, measure_js: &str) -> Option<ScrollMetrics> {
    let value = page.evaluate(measure_js).await.ok()?;
    let obj = value.as_object()?;
    Some(ScrollMetrics {
        scroll_height: obj.get("scroll_height")?.as_f64()? as u64,
        client_height: obj.get("client_height")?.as_f64()? as u64,
        scroll_top: obj.get("scroll_top")?.as_f64()? as u64,
        text_len: obj.get("text_len")?.as_f64()? as u64,
    })
}

/// Validate a raw JSON payload returned by [`build_chart_probe_js`].
/// Returns `Some((chart_count, raster_fallback_count))` when at least one chart
/// or raster fallback was extracted.
pub fn validate_chart_probe_payload(raw: &Value) -> Option<(usize, usize)> {
    let obj = raw.as_object()?;
    let chart_count = obj
        .get("charts")
        .and_then(Value::as_array)
        .map_or(0, Vec::len);
    let fallback_count = obj
        .get("raster_fallbacks")
        .and_then(Value::as_array)
        .map_or(0, Vec::len);
    if chart_count == 0 && fallback_count == 0 {
        None
    } else {
        Some((chart_count, fallback_count))
    }
}

/// Build the CDP JavaScript probe that extracts raw data directly from
/// Chart.js, ECharts, Highcharts, Plotly, ApexCharts, and Vega-Lite instances
/// plus bounding-box fallback metadata for unextractable `<canvas>` / `<img>` charts (#290).
pub fn build_chart_probe_js() -> String {
    r#"(() => {
  const charts = [];
  const rasterFallbacks = [];
  const capturedElements = new Set();

  function safeText(v) {
    if (v === null || v === undefined) return null;
    if (typeof v === 'string') {
      const t = v.replace(/\s+/g, ' ').trim();
      return t || null;
    }
    if (typeof v === 'number' || typeof v === 'boolean') return String(v);
    if (Array.isArray(v)) {
      const joined = v.map(safeText).filter(Boolean).join(' ');
      return joined || null;
    }
    if (typeof v === 'object' && typeof v.text === 'string') return safeText(v.text);
    return null;
  }

  function selectorFor(el) {
    if (!el || el.nodeType !== 1) return null;
    if (el.id) return '#' + el.id;
    const tag = (el.tagName || '').toLowerCase();
    const cls = typeof el.className === 'string'
      ? el.className.trim().split(/\s+/).filter(Boolean).slice(0, 2).join('.')
      : '';
    return cls ? tag + '.' + cls : tag;
  }

  function boundsFor(el) {
    if (!el || typeof el.getBoundingClientRect !== 'function') return null;
    const r = el.getBoundingClientRect();
    if (!r || r.width <= 0 || r.height <= 0) return null;
    return { x: Math.round(r.x * 100) / 100, y: Math.round(r.y * 100) / 100, width: Math.round(r.width * 100) / 100, height: Math.round(r.height * 100) / 100 };
  }

  function nearbyContext(el) {
    let caption = null;
    let heading = null;
    try {
      const fig = el && el.closest ? el.closest('figure') : null;
      if (fig) {
        const fc = fig.querySelector('figcaption');
        if (fc) caption = safeText(fc.textContent);
      }
      let cur = el;
      for (let depth = 0; cur && depth < 6 && !heading; depth++) {
        let prev = cur.previousElementSibling;
        while (prev && !heading) {
          if (/^H[1-6]$/.test(prev.tagName)) heading = safeText(prev.textContent);
          prev = prev.previousElementSibling;
        }
        cur = cur.parentElement;
      }
    } catch (_) {}
    return { caption, heading };
  }

  // 1. Chart.js (v2 / v3 / v4)
  try {
    const ChartCtor = window.Chart;
    if (ChartCtor) {
      const seenInst = new Set();
      const candidates = [];
      if (ChartCtor.instances) {
        const list = Array.isArray(ChartCtor.instances)
          ? ChartCtor.instances
          : Object.values(ChartCtor.instances);
        for (const inst of list) if (inst) candidates.push(inst);
      }
      if (typeof ChartCtor.getChart === 'function') {
        for (const c of document.querySelectorAll('canvas')) {
          const inst = ChartCtor.getChart(c);
          if (inst) candidates.push(inst);
        }
      }
      for (const inst of candidates) {
        if (!inst || seenInst.has(inst)) continue;
        seenInst.add(inst);
        const cfg = inst.config || {};
        const data = inst.data || cfg.data || {};
        const opts = inst.options || cfg.options || {};
        const el = inst.canvas || null;
        if (el) capturedElements.add(el);
        const ctx = nearbyContext(el);
        const labels = Array.isArray(data.labels) ? data.labels.map(safeText).filter((v) => v !== null) : [];
        const datasets = Array.isArray(data.datasets) ? data.datasets : [];
        const series = datasets.map((ds, idx) => ({
          name: safeText(ds && ds.label) || ('Series ' + (idx + 1)),
          values: Array.isArray(ds && ds.data) ? ds.data : [],
        }));
        const title = safeText(opts && opts.plugins && opts.plugins.title && opts.plugins.title.text)
          || safeText(opts && opts.title && opts.title.text);
        const xTitle = safeText(opts && opts.scales && opts.scales.x && opts.scales.x.title && opts.scales.x.title.text);
        const yTitle = safeText(opts && opts.scales && opts.scales.y && opts.scales.y.title && opts.scales.y.title.text);
        charts.push({
          source: 'chart_js',
          chart_type: safeText(cfg.type || (opts && opts.type)) || 'unknown',
          title,
          heading: ctx.heading,
          caption: ctx.caption,
          labels,
          x_axis: { title: xTitle, labels },
          y_axis: { title: yTitle },
          series,
          selector: selectorFor(el),
          bounds: boundsFor(el),
        });
      }
    }
  } catch (_) {}

  // 2. ECharts
  try {
    if (window.echarts && typeof window.echarts.getInstanceByDom === 'function') {
      const seenInst = new Set();
      const nodes = new Set([
        ...document.querySelectorAll('[_echarts_instance_]'),
        ...Array.from(document.querySelectorAll('canvas')).map((c) => c.parentElement && c.parentElement.parentElement).filter(Boolean),
      ]);
      for (const el of nodes) {
        const inst = window.echarts.getInstanceByDom(el);
        if (!inst || seenInst.has(inst)) continue;
        seenInst.add(inst);
        capturedElements.add(el);
        for (const c of el.querySelectorAll('canvas')) capturedElements.add(c);
        const opt = typeof inst.getOption === 'function' ? inst.getOption() : null;
        if (!opt) continue;
        const ctx = nearbyContext(el);
        const titleObj = Array.isArray(opt.title) ? opt.title[0] : opt.title;
        const xAxisObj = Array.isArray(opt.xAxis) ? opt.xAxis[0] : opt.xAxis;
        const yAxisObj = Array.isArray(opt.yAxis) ? opt.yAxis[0] : opt.yAxis;
        const labels = Array.isArray(xAxisObj && xAxisObj.data) ? xAxisObj.data.map(safeText).filter((v) => v !== null) : [];
        const rawSeries = Array.isArray(opt.series) ? opt.series : [];
        const chartType = rawSeries.length > 0 && rawSeries[0].type ? String(rawSeries[0].type) : 'unknown';
        const series = rawSeries.map((s, idx) => ({
          name: safeText(s && s.name) || ('Series ' + (idx + 1)),
          values: Array.isArray(s && s.data) ? s.data : [],
        }));
        charts.push({
          source: 'echarts',
          chart_type: chartType,
          title: safeText(titleObj && titleObj.text),
          subtitle: safeText(titleObj && titleObj.subtext),
          heading: ctx.heading,
          caption: ctx.caption,
          labels,
          x_axis: { title: safeText(xAxisObj && xAxisObj.name), labels },
          y_axis: { title: safeText(yAxisObj && yAxisObj.name) },
          series,
          selector: selectorFor(el),
          bounds: boundsFor(el),
        });
      }
    }
  } catch (_) {}

  // 3. Highcharts
  try {
    if (window.Highcharts && Array.isArray(window.Highcharts.charts)) {
      for (const ch of window.Highcharts.charts) {
        if (!ch || !ch.series) continue;
        const el = ch.renderTo || ch.container || null;
        if (el) capturedElements.add(el);
        const ctx = nearbyContext(el);
        const xAxis = Array.isArray(ch.xAxis) ? ch.xAxis[0] : ch.xAxis;
        const yAxis = Array.isArray(ch.yAxis) ? ch.yAxis[0] : ch.yAxis;
        const labels = Array.isArray(xAxis && xAxis.categories) ? xAxis.categories.map(safeText).filter((v) => v !== null) : [];
        const series = ch.series.map((s, idx) => ({
          name: safeText(s && s.name) || ('Series ' + (idx + 1)),
          values: Array.isArray(s && s.data)
            ? s.data.map((pt) => (pt && typeof pt === 'object' ? { label: safeText(pt.name || pt.category), value: pt.y } : pt))
            : (Array.isArray(s && s.yData) ? s.yData : []),
        }));
        const chartType = safeText((ch.options && ch.options.chart && ch.options.chart.type) || (ch.series[0] && ch.series[0].type)) || 'unknown';
        charts.push({
          source: 'highcharts',
          chart_type: chartType,
          title: safeText(ch.title && ch.title.textStr) || safeText(ch.options && ch.options.title && ch.options.title.text),
          subtitle: safeText(ch.subtitle && ch.subtitle.textStr),
          heading: ctx.heading,
          caption: ctx.caption,
          labels,
          x_axis: { title: safeText(xAxis && xAxis.options && xAxis.options.title && xAxis.options.title.text), labels },
          y_axis: { title: safeText(yAxis && yAxis.options && yAxis.options.title && yAxis.options.title.text) },
          series,
          selector: selectorFor(el),
          bounds: boundsFor(el),
        });
      }
    }
  } catch (_) {}

  // 4. Plotly
  try {
    for (const el of document.querySelectorAll('.js-plotly-plot')) {
      const traces = Array.isArray(el.data) ? el.data : (Array.isArray(el._fullData) ? el._fullData : null);
      if (!traces || traces.length === 0) continue;
      capturedElements.add(el);
      const layout = el.layout || el._fullLayout || {};
      const ctx = nearbyContext(el);
      const firstTrace = traces[0] || {};
      const labels = Array.isArray(firstTrace.x) ? firstTrace.x.map(safeText).filter((v) => v !== null)
        : (Array.isArray(firstTrace.labels) ? firstTrace.labels.map(safeText).filter((v) => v !== null) : []);
      const series = traces.map((tr, idx) => ({
        name: safeText(tr && tr.name) || ('Series ' + (idx + 1)),
        values: Array.isArray(tr && tr.y) ? tr.y : (Array.isArray(tr && tr.values) ? tr.values : []),
      }));
      charts.push({
        source: 'plotly',
        chart_type: safeText(firstTrace.type) || 'unknown',
        title: safeText(layout.title && (layout.title.text || layout.title)),
        heading: ctx.heading,
        caption: ctx.caption,
        labels,
        x_axis: { title: safeText(layout.xaxis && layout.xaxis.title && (layout.xaxis.title.text || layout.xaxis.title)), labels },
        y_axis: { title: safeText(layout.yaxis && layout.yaxis.title && (layout.yaxis.title.text || layout.yaxis.title)) },
        series,
        selector: selectorFor(el),
        bounds: boundsFor(el),
      });
    }
  } catch (_) {}

  // 5. ApexCharts
  try {
    const apexList = window.Apex && Array.isArray(window.Apex._chartInstances) ? window.Apex._chartInstances : [];
    for (const entry of apexList) {
      const inst = entry && entry.chart ? entry.chart : entry;
      const cfg = inst && inst.w && inst.w.config ? inst.w.config : null;
      if (!cfg) continue;
      const el = inst.el || null;
      if (el) capturedElements.add(el);
      const ctx = nearbyContext(el);
      const labels = Array.isArray(cfg.labels) && cfg.labels.length > 0
        ? cfg.labels.map(safeText).filter((v) => v !== null)
        : (Array.isArray(cfg.xaxis && cfg.xaxis.categories) ? cfg.xaxis.categories.map(safeText).filter((v) => v !== null) : []);
      const rawSeries = Array.isArray(cfg.series) ? cfg.series : [];
      const series = rawSeries.map((s, idx) => (
        typeof s === 'object' && s !== null && Array.isArray(s.data)
          ? { name: safeText(s.name) || ('Series ' + (idx + 1)), values: s.data }
          : { name: labels[idx] || ('Series ' + (idx + 1)), values: [s] }
      ));
      charts.push({
        source: 'apex_charts',
        chart_type: safeText(cfg.chart && cfg.chart.type) || 'unknown',
        title: safeText(cfg.title && cfg.title.text),
        heading: ctx.heading,
        caption: ctx.caption,
        labels,
        series,
        selector: selectorFor(el),
        bounds: boundsFor(el),
      });
    }
  } catch (_) {}

  // 6. Raster fallback for uncaptured `<canvas>` elements
  try {
    for (const canvas of document.querySelectorAll('canvas')) {
      if (capturedElements.has(canvas)) continue;
      const b = boundsFor(canvas);
      if (!b || b.width < 32 || b.height < 32) continue;
      const ctx = nearbyContext(canvas);
      rasterFallbacks.push({
        element: 'canvas',
        title: safeText(canvas.getAttribute('title') || canvas.getAttribute('aria-label')),
        caption: ctx.caption,
        heading: ctx.heading,
        selector: selectorFor(canvas),
        bounds: b,
      });
    }
  } catch (_) {}

  return { charts, raster_fallbacks: rasterFallbacks };
})()"#
        .to_owned()
}

/// Build the DOM injection script that embeds a validated CDP chart payload into
/// `<script type="application/json" data-rustscrapling-charts="1">` before `DOM.getOuterHTML`.
pub fn build_chart_inject_js(payload: &Value) -> String {
    let serialized = payload.to_string().replace("</", "<\\/");
    let js_string = serde_json::to_string(&serialized).unwrap_or_else(|_| "\"{}\"".to_owned());
    format!(
        r#"(() => {{
  const root = document.body || document.documentElement;
  if (!root) return false;
  const existing = document.querySelector('script[data-rustscrapling-charts="1"]');
  if (existing) existing.remove();
  const s = document.createElement('script');
  s.type = 'application/json';
  s.setAttribute('data-rustscrapling-charts', '1');
  s.textContent = {js_string};
  root.appendChild(s);
  return true;
}})()"#
    )
}

async fn run_chart_probe_pass(page: &BrowserPage) -> Option<PerformedAction> {
    let probe_js = build_chart_probe_js();
    let payload = page.evaluate(&probe_js).await.ok()?;
    let (chart_count, fallback_count) = validate_chart_probe_payload(&payload)?;
    let inject_js = build_chart_inject_js(&payload);
    let injected = page
        .evaluate(&inject_js)
        .await
        .ok()
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    if injected {
        Some(PerformedAction {
            kind: PerformedActionKind::Expand,
            target: format!("charts:{chart_count}:fallbacks:{fallback_count}"),
        })
    } else {
        None
    }
}

fn build_consent_probe_js(custom_selectors: &[String]) -> String {
    let custom_json = json!(custom_selectors).to_string();
    format!(
        r#"(() => {{
  const customSelectors = {custom_json};
  const list = [];
  const refs = [];
  const seen = new Set();

  function isVisible(el) {{
    if (!el || el.nodeType !== 1) return false;
    const style = window.getComputedStyle(el);
    if (!style || style.display === 'none' || style.visibility === 'hidden' || parseFloat(style.opacity || '1') === 0) return false;
    const r = el.getBoundingClientRect();
    return r.width > 0 && r.height > 0;
  }}

  function descSelector(el) {{
    if (el.id) return '#' + el.id;
    const tag = (el.tagName || '').toLowerCase();
    const cls = typeof el.className === 'string'
      ? el.className.trim().split(/\s+/).filter(Boolean).slice(0, 2).join('.')
      : '';
    return cls ? tag + '.' + cls : tag;
  }}

  function pushCandidate(el, cmp, selector, isFixedOverlay, isClickable) {{
    if (!el || seen.has(el) || !isVisible(el)) return;
    seen.add(el);
    const idx = refs.length;
    refs.push(el);
    const text = (el.innerText || el.value || el.getAttribute('aria-label') || el.getAttribute('title') || '').trim().slice(0, 120);
    const mode = el.getAttribute('mode');
    const sel = selector || descSelector(el) + (mode ? '[mode="' + mode + '"]' : '');
    list.push({{
      index: idx,
      cmp: cmp,
      selector: sel,
      tag: (el.tagName || '').toLowerCase(),
      text: text,
      id: el.id || '',
      classes: typeof el.className === 'string' ? el.className : '',
      is_fixed_overlay: !!isFixedOverlay,
      is_clickable_control: !!isClickable
    }});
  }}

  function collectButtons(root, cmp) {{
    if (!root) return;
    const nodes = root.querySelectorAll('button, [role="button"], input[type="button"], a');
    for (const btn of nodes) {{
      pushCandidate(btn, cmp, '', false, true);
    }}
  }}

  for (const sel of customSelectors) {{
    try {{
      for (const el of document.querySelectorAll(sel)) {{
        pushCandidate(el, 'playbook', sel, false, true);
      }}
    }} catch (_) {{}}
  }}

  const cmpContainers = [
    ['onetrust', '#onetrust-banner-sdk, #onetrust-consent-sdk, #onetrust-pc-sdk'],
    ['didomi', '#didomi-host, #didomi-notice, .didomi-popup-container'],
    ['quantcast', '.qc-cmp2-container, #qc-cmp2-main, #qc-cmp2-ui'],
    ['sourcepoint', '[id^="sp_message_container_"], .sp_message_container'],
    ['usercentrics', '#usercentrics-root, #uc-center-container, [data-testid="uc-container"]']
  ];
  for (const [cmp, sel] of cmpContainers) {{
    for (const container of document.querySelectorAll(sel)) {{
      if (!isVisible(container) && cmp !== 'usercentrics') continue;
      collectButtons(container, cmp);
      if (container.shadowRoot) {{
        collectButtons(container.shadowRoot, cmp);
      }}
    }}
  }}

  const consentRe = /(cookie|consent|gdpr|privacy|cmp|クッキー|プライバシー|同意)/i;
  const all = document.querySelectorAll('div, section, aside, dialog, [role="dialog"], [aria-modal="true"]');
  for (const el of all) {{
    if (!isVisible(el)) continue;
    if (el.querySelector('main, article')) continue;
    const style = window.getComputedStyle(el);
    if (style.position !== 'fixed' && style.position !== 'sticky') continue;
    const sig = (el.id || '') + ' ' + (typeof el.className === 'string' ? el.className : '') + ' ' + (el.getAttribute('aria-label') || '');
    const snippet = (el.innerText || '').slice(0, 300);
    if (!consentRe.test(sig) && !consentRe.test(snippet)) continue;
    collectButtons(el, 'generic');
    pushCandidate(el, 'generic', descSelector(el), true, false);
  }}

  window.__rsPreExtractConsent = refs;
  return {{ candidates: list }};
}})()"#
    )
}

fn build_consent_click_js(index: usize) -> String {
    format!(
        r#"(() => {{
  const refs = window.__rsPreExtractConsent || [];
  const el = refs[{index}];
  delete window.__rsPreExtractConsent;
  if (!el) return false;
  try {{ el.click(); return true; }} catch (_) {{ return false; }}
}})()"#
    )
}

fn build_consent_hide_js(index: usize) -> String {
    format!(
        r#"(() => {{
  const refs = window.__rsPreExtractConsent || [];
  const el = refs[{index}];
  delete window.__rsPreExtractConsent;
  if (!el) return false;
  try {{
    el.style.setProperty('display', 'none', 'important');
    el.style.setProperty('visibility', 'hidden', 'important');
    el.style.setProperty('pointer-events', 'none', 'important');
    if (document.documentElement && window.getComputedStyle(document.documentElement).overflow === 'hidden') {{
      document.documentElement.style.overflow = '';
    }}
    if (document.body && window.getComputedStyle(document.body).overflow === 'hidden') {{
      document.body.style.overflow = '';
    }}
    return true;
  }} catch (_) {{ return false; }}
}})()"#
    )
}

fn build_expand_probe_js(custom_selectors: &[String]) -> String {
    let custom_json = json!(custom_selectors).to_string();
    format!(
        r#"(() => {{
  const customSelectors = {custom_json};
  const list = [];
  const refs = [];
  const seen = new Set();

  function isVisible(el) {{
    if (!el || el.nodeType !== 1) return false;
    if (el.dataset && el.dataset.rsExpanded === '1') return false;
    const style = window.getComputedStyle(el);
    if (!style || style.display === 'none' || style.visibility === 'hidden' || parseFloat(style.opacity || '1') === 0) return false;
    const r = el.getBoundingClientRect();
    return r.width > 0 && r.height > 0;
  }}

  function descSelector(el) {{
    if (el.id) return '#' + el.id;
    const tag = (el.tagName || '').toLowerCase();
    const cls = typeof el.className === 'string'
      ? el.className.trim().split(/\s+/).filter(Boolean).slice(0, 2).join('.')
      : '';
    return cls ? tag + '.' + cls : tag;
  }}

  function pushCandidate(el, fromPlaybook, selector) {{
    if (!el || seen.has(el) || !isVisible(el)) return;
    seen.add(el);
    const idx = refs.length;
    refs.push(el);
    const text = (el.innerText || el.value || el.getAttribute('aria-label') || el.getAttribute('title') || '').trim().slice(0, 120);
    const rawHref = el.getAttribute('href');
    const mutMethod = (
      el.getAttribute('formmethod') ||
      el.getAttribute('data-method') ||
      el.getAttribute('data-turbo-method') ||
      (el.hasAttribute('hx-post') ? 'post' : '') ||
      (el.hasAttribute('hx-put') ? 'put' : '') ||
      (el.hasAttribute('hx-delete') ? 'delete' : '') ||
      (el.hasAttribute('hx-patch') ? 'patch' : '')
    ).toLowerCase();
    list.push({{
      index: idx,
      selector: selector || descSelector(el),
      tag: (el.tagName || '').toLowerCase(),
      button_type: (el.getAttribute('type') || '').toLowerCase(),
      text: text,
      href: rawHref !== null ? rawHref : null,
      resolved_href: typeof el.href === 'string' && el.href ? el.href : null,
      target_attr: el.getAttribute('target') || '',
      in_form: Boolean(el.closest && el.closest('form')),
      has_form_action: Boolean(el.getAttribute('formaction')),
      mutating_method: mutMethod,
      onclick: el.getAttribute('onclick') || '',
      id: el.id || '',
      classes: typeof el.className === 'string' ? el.className : '',
      disabled: Boolean(el.disabled) || (el.getAttribute('aria-disabled') || '').toLowerCase() === 'true',
      from_playbook: !!fromPlaybook
    }});
  }}

  for (const sel of customSelectors) {{
    try {{
      for (const el of document.querySelectorAll(sel)) {{
        pushCandidate(el, true, sel);
      }}
    }} catch (_) {{}}
  }}

  const controls = document.querySelectorAll('button, [role="button"], a, summary, input[type="button"], input[type="submit"], span[onclick], div[onclick]');
  for (const el of controls) {{
    pushCandidate(el, false, '');
  }}

  window.__rsPreExtractExpand = refs;
  return {{ page_url: window.location.href || '', candidates: list }};
}})()"#
    )
}

fn build_expand_click_js(index: usize) -> String {
    format!(
        r#"(() => {{
  const refs = window.__rsPreExtractExpand || [];
  const el = refs[{index}];
  delete window.__rsPreExtractExpand;
  if (!el) return false;
  try {{
    if (el.dataset) el.dataset.rsExpanded = '1';
    el.click();
    return true;
  }} catch (_) {{ return false; }}
}})()"#
    )
}

fn build_unfold_details_probe_js() -> String {
    r#"(() => {
  const list = [];
  const refs = [];

  function hasHiddenAncestor(el) {
    let cur = el.parentElement;
    while (cur && cur !== document.documentElement) {
      if (cur.hasAttribute('hidden') || cur.hasAttribute('inert')) return true;
      if ((cur.getAttribute('aria-hidden') || '').toLowerCase() === 'true') return true;
      const st = window.getComputedStyle(cur);
      if (st && (st.display === 'none' || st.visibility === 'hidden')) return true;
      cur = cur.parentElement;
    }
    return false;
  }

  function descSelector(el) {
    if (el.id) return '#' + el.id;
    const cls = typeof el.className === 'string'
      ? el.className.trim().split(/\s+/).filter(Boolean).slice(0, 2).join('.')
      : '';
    return cls ? 'details.' + cls : 'details';
  }

  for (const el of document.querySelectorAll('details:not([open])')) {
    const idx = refs.length;
    refs.push(el);
    const summary = el.querySelector(':scope > summary') || el.querySelector('summary');
    const summaryText = summary ? (summary.innerText || summary.textContent || '').trim().slice(0, 120) : '';
    list.push({
      index: idx,
      selector: descSelector(el),
      summary_text: summaryText,
      id: el.id || '',
      classes: typeof el.className === 'string' ? el.className : '',
      hidden_ancestor: hasHiddenAncestor(el)
    });
  }

  window.__rsPreExtractDetails = refs;
  return { candidates: list };
})()"#
        .to_owned()
}

fn build_unfold_details_open_js(indices: &[usize]) -> String {
    let idx_json = json!(indices).to_string();
    format!(
        r#"(() => {{
  const refs = window.__rsPreExtractDetails || [];
  delete window.__rsPreExtractDetails;
  const indices = {idx_json};
  let opened = 0;
  for (const i of indices) {{
    const el = refs[i];
    if (!el) continue;
    try {{
      el.open = true;
      el.setAttribute('open', '');
      opened++;
    }} catch (_) {{}}
  }}
  return opened;
}})()"#
    )
}

fn build_unfold_accordion_probe_js() -> String {
    r#"(() => {
  const list = [];
  const refs = [];

  function isVisible(el) {
    if (!el || el.nodeType !== 1) return false;
    if (el.dataset && el.dataset.rsUnfolded === '1') return false;
    const style = window.getComputedStyle(el);
    if (!style || style.display === 'none' || style.visibility === 'hidden' || parseFloat(style.opacity || '1') === 0) return false;
    const r = el.getBoundingClientRect();
    return r.width > 0 && r.height > 0;
  }

  function descSelector(el) {
    if (el.id) return '#' + el.id;
    const tag = (el.tagName || '').toLowerCase();
    const cls = typeof el.className === 'string'
      ? el.className.trim().split(/\s+/).filter(Boolean).slice(0, 2).join('.')
      : '';
    return cls ? tag + '.' + cls : tag;
  }

  for (const el of document.querySelectorAll('[aria-expanded="false"]')) {
    if (!isVisible(el)) continue;
    const idx = refs.length;
    refs.push(el);
    const text = (el.innerText || el.value || el.getAttribute('aria-label') || el.getAttribute('title') || '').trim().slice(0, 120);
    const rawHref = el.getAttribute('href');
    const mutMethod = (
      el.getAttribute('formmethod') ||
      el.getAttribute('data-method') ||
      el.getAttribute('data-turbo-method') ||
      (el.hasAttribute('hx-post') ? 'post' : '') ||
      (el.hasAttribute('hx-put') ? 'put' : '') ||
      (el.hasAttribute('hx-delete') ? 'delete' : '') ||
      (el.hasAttribute('hx-patch') ? 'patch' : '')
    ).toLowerCase();
    list.push({
      index: idx,
      selector: descSelector(el),
      tag: (el.tagName || '').toLowerCase(),
      role: (el.getAttribute('role') || '').toLowerCase(),
      button_type: (el.getAttribute('type') || '').toLowerCase(),
      text: text,
      aria_expanded: (el.getAttribute('aria-expanded') || '').toLowerCase(),
      aria_haspopup: (el.getAttribute('aria-haspopup') || '').toLowerCase(),
      href: rawHref !== null ? rawHref : null,
      resolved_href: typeof el.href === 'string' && el.href ? el.href : null,
      target_attr: el.getAttribute('target') || '',
      in_form: Boolean(el.closest && el.closest('form')),
      has_form_action: Boolean(el.getAttribute('formaction')),
      mutating_method: mutMethod,
      onclick: el.getAttribute('onclick') || '',
      id: el.id || '',
      classes: typeof el.className === 'string' ? el.className : '',
      disabled: Boolean(el.disabled) || (el.getAttribute('aria-disabled') || '').toLowerCase() === 'true',
      in_chrome_landmark: Boolean(el.closest && el.closest('nav, footer, [role="navigation"], [role="banner"], [role="contentinfo"]'))
    });
  }

  window.__rsPreExtractAccordion = refs;
  return { page_url: window.location.href || '', candidates: list };
})()"#
        .to_owned()
}

fn build_unfold_accordion_click_js(index: usize) -> String {
    format!(
        r#"(() => {{
  const refs = window.__rsPreExtractAccordion || [];
  const el = refs[{index}];
  delete window.__rsPreExtractAccordion;
  if (!el) return false;
  try {{
    if (el.dataset) el.dataset.rsUnfolded = '1';
    el.click();
    return true;
  }} catch (_) {{ return false; }}
}})()"#
    )
}

fn build_unfold_tabs_probe_js() -> String {
    r#"(() => {
  const list = [];
  const refs = [];
  const groupEls = [];

  function isVisible(el) {
    if (!el || el.nodeType !== 1) return false;
    const style = window.getComputedStyle(el);
    if (!style || style.display === 'none' || style.visibility === 'hidden' || parseFloat(style.opacity || '1') === 0) return false;
    const r = el.getBoundingClientRect();
    return r.width > 0 && r.height > 0;
  }

  function descSelector(el) {
    if (el.id) return '#' + el.id;
    const tag = (el.tagName || '').toLowerCase();
    const cls = typeof el.className === 'string'
      ? el.className.trim().split(/\s+/).filter(Boolean).slice(0, 2).join('.')
      : '';
    return cls ? tag + '.' + cls : tag;
  }

  function getGroupId(el) {
    const groupEl = (el.closest && el.closest('[role="tablist"]')) || el.parentElement || document.body;
    let gid = groupEls.indexOf(groupEl);
    if (gid === -1) {
      gid = groupEls.length;
      groupEls.push(groupEl);
    }
    return gid;
  }

  for (const el of document.querySelectorAll('[role="tab"]')) {
    if (!isVisible(el)) continue;
    const idx = refs.length;
    refs.push(el);
    const gid = getGroupId(el);
    const label = (el.innerText || el.getAttribute('aria-label') || el.getAttribute('title') || '').trim().slice(0, 120);
    const rawHref = el.getAttribute('href');
    const mutMethod = (
      el.getAttribute('formmethod') ||
      el.getAttribute('data-method') ||
      el.getAttribute('data-turbo-method') ||
      (el.hasAttribute('hx-post') ? 'post' : '') ||
      (el.hasAttribute('hx-put') ? 'put' : '') ||
      (el.hasAttribute('hx-delete') ? 'delete' : '') ||
      (el.hasAttribute('hx-patch') ? 'patch' : '')
    ).toLowerCase();
    list.push({
      index: idx,
      group_id: gid,
      selector: descSelector(el),
      label: label,
      tag: (el.tagName || '').toLowerCase(),
      button_type: (el.getAttribute('type') || '').toLowerCase(),
      aria_selected: (el.getAttribute('aria-selected') || '').toLowerCase(),
      aria_controls: el.getAttribute('aria-controls') || '',
      href: rawHref !== null ? rawHref : null,
      resolved_href: typeof el.href === 'string' && el.href ? el.href : null,
      target_attr: el.getAttribute('target') || '',
      in_form: Boolean(el.closest && el.closest('form')),
      has_form_action: Boolean(el.getAttribute('formaction')),
      mutating_method: mutMethod,
      onclick: el.getAttribute('onclick') || '',
      id: el.id || '',
      classes: typeof el.className === 'string' ? el.className : '',
      disabled: Boolean(el.disabled) || (el.getAttribute('aria-disabled') || '').toLowerCase() === 'true'
    });
  }

  window.__rsPreExtractTabs = refs;
  window.__rsPreExtractTabGroups = groupEls;
  window.__rsPreExtractTabPanels = {};
  return { page_url: window.location.href || '', candidates: list };
})()"#
        .to_owned()
}

fn build_unfold_tab_activate_js(index: usize) -> String {
    format!(
        r#"(() => {{
  const refs = window.__rsPreExtractTabs || [];
  const el = refs[{index}];
  if (!el) return false;
  try {{
    if ((el.getAttribute('aria-selected') || '').toLowerCase() !== 'true') {{
      el.click();
    }}
    return true;
  }} catch (_) {{ return false; }}
}})()"#
    )
}

fn build_unfold_tab_capture_js(index: usize, group_id: usize) -> String {
    format!(
        r#"(() => {{
  const refs = window.__rsPreExtractTabs || [];
  const groups = window.__rsPreExtractTabGroups || [];
  const panelsByGroup = window.__rsPreExtractTabPanels || (window.__rsPreExtractTabPanels = {{}});
  const el = refs[{index}];
  if (!el) return {{ label: '', html: '' }};
  const label = (el.innerText || el.getAttribute('aria-label') || el.getAttribute('title') || '').trim().slice(0, 120);

  function isVisible(node) {{
    if (!node || node.nodeType !== 1) return false;
    if (node.hasAttribute('hidden')) return false;
    const st = window.getComputedStyle(node);
    return !!st && st.display !== 'none' && st.visibility !== 'hidden';
  }}

  let panel = null;
  const controls = el.getAttribute('aria-controls');
  if (controls) {{
    panel = document.getElementById(controls);
  }}
  if (!panel && el.id) {{
    for (const cand of document.querySelectorAll('[role="tabpanel"][aria-labelledby]')) {{
      const ids = (cand.getAttribute('aria-labelledby') || '').trim().split(/\s+/);
      if (ids.includes(el.id)) {{
        panel = cand;
        break;
      }}
    }}
  }}
  if (!panel) {{
    const groupEl = groups[{group_id}];
    const scope = (groupEl && groupEl.parentElement) || document.body;
    for (const cand of scope.querySelectorAll('[role="tabpanel"]')) {{
      if (isVisible(cand)) {{
        panel = cand;
        break;
      }}
    }}
  }}
  if (!panel) return {{ label: label, html: '' }};

  const tracked = panelsByGroup[{group_id}] || (panelsByGroup[{group_id}] = []);
  if (!tracked.includes(panel)) tracked.push(panel);
  const html = (panel.innerHTML || '').trim();
  return {{ label: label, html: html }};
}})()"#
    )
}

fn build_unfold_tab_inject_js(group_id: usize, combined_html: &str) -> String {
    let html_json = json!(combined_html).to_string();
    format!(
        r#"(() => {{
  const groups = window.__rsPreExtractTabGroups || [];
  const panelsByGroup = window.__rsPreExtractTabPanels || {{}};
  const groupEl = groups[{group_id}];
  const panels = panelsByGroup[{group_id}] || [];
  for (const p of panels) {{
    try {{ p.setAttribute('hidden', ''); }} catch (_) {{}}
  }}
  if (!groupEl) return false;
  try {{
    groupEl.insertAdjacentHTML('afterend', {html_json});
    return true;
  }} catch (_) {{ return false; }}
}})()"#
    )
}

fn build_unfold_tabs_cleanup_js() -> String {
    r#"(() => {
  delete window.__rsPreExtractTabs;
  delete window.__rsPreExtractTabGroups;
  delete window.__rsPreExtractTabPanels;
  return true;
})()"#
        .to_owned()
}

fn build_scroll_measure_js(selector: Option<&str>) -> String {
    let sel_json = json!(selector).to_string();
    format!(
        r#"(() => {{
  const sel = {sel_json};
  const root = sel ? document.querySelector(sel) : (document.scrollingElement || document.documentElement || document.body);
  if (!root) return null;
  const main = document.querySelector('main, [role="main"]') || document.body;
  const textLen = ((main && main.innerText) || '').replace(/\s+/g, '').length;
  return {{
    scroll_height: root.scrollHeight || 0,
    client_height: sel ? (root.clientHeight || 0) : (window.innerHeight || root.clientHeight || 0),
    scroll_top: sel ? (root.scrollTop || 0) : (window.scrollY || root.scrollTop || 0),
    text_len: textLen
  }};
}})()"#
    )
}

fn build_scroll_to_js(selector: Option<&str>, y: u64) -> String {
    let sel_json = json!(selector).to_string();
    format!(
        r#"(() => {{
  const sel = {sel_json};
  if (sel) {{
    const el = document.querySelector(sel);
    if (!el) return false;
    el.scrollTop = {y};
    return true;
  }}
  window.scrollTo(0, {y});
  return true;
}})()"#
    )
}

/// One parameter schema extracted from a declarative WebMCP `<form>` control
/// (`<input>`, `<select>`, or `<textarea>`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WebMcpParam {
    pub name: String,
    /// JSON-Schema-aligned primitive type (`"string"`, `"number"`, `"boolean"`, `"array"`).
    pub schema_type: String,
    /// Underlying HTML control/input type (e.g. `"text"`, `"email"`, `"number"`, `"select"`, `"textarea"`).
    pub input_type: String,
    #[serde(default)]
    pub required: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_value: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub enum_values: Vec<String>,
}

/// A W3C/Chrome WebMCP declarative tool discovered from an HTML
/// `<form toolname="..." tooldescription="..." toolautosubmit>` element.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WebMcpFormTool {
    pub name: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub description: String,
    #[serde(default)]
    pub auto_submit: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub action: Option<String>,
    pub method: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub params: Vec<WebMcpParam>,
}

/// Zero-roundtrip HTML scanner detecting W3C/Chrome WebMCP declarative forms
/// (`<form toolname="..." tooldescription="..." toolautosubmit>`) and their
/// `<input>` / `<select>` / `<textarea>` parameter schemas.
pub fn extract_webmcp_forms(html: &str) -> Vec<WebMcpFormTool> {
    if !crate::network::contains_ascii_ignore_case(html.as_bytes(), b"toolname") {
        return Vec::new();
    }

    let bytes = html.as_bytes();
    let len = bytes.len();
    let mut pos = 0usize;
    let mut tools = Vec::new();

    while pos < len {
        let Some(rel_lt) = bytes[pos..].iter().position(|&b| b == b'<') else {
            break;
        };
        let lt = pos + rel_lt;
        if let Some(after_skip) = skip_comment_or_raw_block(bytes, lt) {
            pos = after_skip;
            continue;
        }
        let Some((tag_name, is_closing, attrs_slice, after_gt)) = parse_html_tag(html, lt) else {
            pos = lt + 1;
            continue;
        };
        pos = after_gt;

        if is_closing || !tag_name.eq_ignore_ascii_case("form") {
            continue;
        }

        let form_attrs = parse_html_attrs(attrs_slice);
        let Some(tool_name) = get_attr(&form_attrs, "toolname")
            .map(decode_html_entities)
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
        else {
            continue;
        };

        let description = get_attr(&form_attrs, "tooldescription")
            .map(decode_html_entities)
            .map(|s| s.trim().to_owned())
            .unwrap_or_default();
        let auto_submit = has_truthy_bool_attr(&form_attrs, "toolautosubmit");
        let action = get_attr(&form_attrs, "action")
            .map(decode_html_entities)
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty());
        let method = get_attr(&form_attrs, "method")
            .map(|m| m.trim().to_ascii_uppercase())
            .filter(|m| !m.is_empty())
            .unwrap_or_else(|| "GET".to_owned());

        let (params, form_end) = scan_webmcp_form_body(html, pos);
        pos = form_end;

        tools.push(WebMcpFormTool {
            name: tool_name,
            description,
            auto_submit,
            action,
            method,
            params,
        });
    }

    tools
}

fn scan_webmcp_form_body(html: &str, start: usize) -> (Vec<WebMcpParam>, usize) {
    let bytes = html.as_bytes();
    let len = bytes.len();
    let mut pos = start;
    let mut params: Vec<WebMcpParam> = Vec::new();
    let mut param_ids: Vec<Option<String>> = Vec::new();
    let mut labels_by_for: std::collections::HashMap<String, String> =
        std::collections::HashMap::new();

    while pos < len {
        let Some(rel_lt) = bytes[pos..].iter().position(|&b| b == b'<') else {
            pos = len;
            break;
        };
        let lt = pos + rel_lt;
        if let Some(after_skip) = skip_comment_or_raw_block(bytes, lt) {
            pos = after_skip;
            continue;
        }
        let Some((tag_name, is_closing, attrs_slice, after_gt)) = parse_html_tag(html, lt) else {
            pos = lt + 1;
            continue;
        };
        pos = after_gt;

        if is_closing && tag_name.eq_ignore_ascii_case("form") {
            break;
        }
        if is_closing {
            continue;
        }

        if tag_name.eq_ignore_ascii_case("label") {
            let attrs = parse_html_attrs(attrs_slice);
            if let Some((inner, end_pos)) = read_until_closing_tag(html, pos, "label") {
                pos = end_pos;
                if let Some(for_id) = get_attr(&attrs, "for")
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    let label_text = collapse_whitespace(&decode_html_entities(&strip_tags(inner)));
                    if !label_text.is_empty() {
                        labels_by_for.insert(for_id.to_owned(), label_text);
                    }
                }
            }
            continue;
        }

        if tag_name.eq_ignore_ascii_case("input") {
            let attrs = parse_html_attrs(attrs_slice);
            let input_type = get_attr(&attrs, "type")
                .map(|t| t.trim().to_ascii_lowercase())
                .filter(|t| !t.is_empty())
                .unwrap_or_else(|| "text".to_owned());
            if matches!(input_type.as_str(), "submit" | "button" | "reset" | "image") {
                continue;
            }
            let Some(name) = get_attr(&attrs, "name")
                .map(decode_html_entities)
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty())
            else {
                continue;
            };

            let required = has_truthy_bool_attr(&attrs, "required");
            let title = get_attr(&attrs, "toolparamtitle")
                .map(decode_html_entities)
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty());
            let description = get_attr(&attrs, "toolparamdescription")
                .or_else(|| get_attr(&attrs, "placeholder"))
                .or_else(|| get_attr(&attrs, "aria-label"))
                .map(decode_html_entities)
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty());
            let raw_value = get_attr(&attrs, "value")
                .map(decode_html_entities)
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty());
            let id_attr = get_attr(&attrs, "id")
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned);

            if input_type == "radio" {
                let checked = has_truthy_bool_attr(&attrs, "checked");
                if let Some(existing) = params
                    .iter_mut()
                    .find(|p| p.name == name && p.input_type == "radio")
                {
                    existing.required |= required;
                    if let Some(val) = raw_value {
                        if !existing.enum_values.contains(&val) {
                            existing.enum_values.push(val.clone());
                        }
                        if checked {
                            existing.default_value = Some(val);
                        }
                    }
                    if existing.title.is_none() {
                        existing.title = title;
                    }
                    if existing.description.is_none() {
                        existing.description = description;
                    }
                } else {
                    let default_value = if checked { raw_value.clone() } else { None };
                    let enum_values = raw_value.into_iter().collect();
                    params.push(WebMcpParam {
                        name,
                        schema_type: "string".to_owned(),
                        input_type,
                        required,
                        title,
                        description,
                        default_value,
                        enum_values,
                    });
                    param_ids.push(id_attr);
                }
                continue;
            }

            let schema_type = match input_type.as_str() {
                "number" | "range" => "number",
                "checkbox" => "boolean",
                _ => "string",
            }
            .to_owned();
            let default_value = if input_type == "checkbox" {
                if has_truthy_bool_attr(&attrs, "checked") {
                    Some("true".to_owned())
                } else {
                    None
                }
            } else {
                raw_value
            };

            params.push(WebMcpParam {
                name,
                schema_type,
                input_type,
                required,
                title,
                description,
                default_value,
                enum_values: Vec::new(),
            });
            param_ids.push(id_attr);
            continue;
        }

        if tag_name.eq_ignore_ascii_case("select") {
            let attrs = parse_html_attrs(attrs_slice);
            let (inner, end_pos) =
                read_until_closing_tag(html, pos, "select").unwrap_or((&html[pos..], len));
            pos = end_pos;

            let Some(name) = get_attr(&attrs, "name")
                .map(decode_html_entities)
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty())
            else {
                continue;
            };
            let required = has_truthy_bool_attr(&attrs, "required");
            let multiple = has_truthy_bool_attr(&attrs, "multiple");
            let title = get_attr(&attrs, "toolparamtitle")
                .map(decode_html_entities)
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty());
            let description = get_attr(&attrs, "toolparamdescription")
                .or_else(|| get_attr(&attrs, "aria-label"))
                .map(decode_html_entities)
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty());
            let id_attr = get_attr(&attrs, "id")
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
            let (enum_values, default_value) = extract_select_options(inner);

            params.push(WebMcpParam {
                name,
                schema_type: if multiple { "array" } else { "string" }.to_owned(),
                input_type: "select".to_owned(),
                required,
                title,
                description,
                default_value,
                enum_values,
            });
            param_ids.push(id_attr);
            continue;
        }

        if tag_name.eq_ignore_ascii_case("textarea") {
            let attrs = parse_html_attrs(attrs_slice);
            let (inner, end_pos) =
                read_until_closing_tag(html, pos, "textarea").unwrap_or((&html[pos..], len));
            pos = end_pos;

            let Some(name) = get_attr(&attrs, "name")
                .map(decode_html_entities)
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty())
            else {
                continue;
            };
            let required = has_truthy_bool_attr(&attrs, "required");
            let title = get_attr(&attrs, "toolparamtitle")
                .map(decode_html_entities)
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty());
            let description = get_attr(&attrs, "toolparamdescription")
                .or_else(|| get_attr(&attrs, "placeholder"))
                .or_else(|| get_attr(&attrs, "aria-label"))
                .map(decode_html_entities)
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty());
            let default_value = Some(decode_html_entities(inner.trim())).filter(|s| !s.is_empty());
            let id_attr = get_attr(&attrs, "id")
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned);

            params.push(WebMcpParam {
                name,
                schema_type: "string".to_owned(),
                input_type: "textarea".to_owned(),
                required,
                title,
                description,
                default_value,
                enum_values: Vec::new(),
            });
            param_ids.push(id_attr);
        }
    }

    for (param, id_opt) in params.iter_mut().zip(param_ids.iter()) {
        if param.title.is_none() {
            if let Some(id) = id_opt {
                if let Some(label) = labels_by_for.get(id) {
                    param.title = Some(label.clone());
                }
            }
        }
    }

    (params, pos)
}

fn extract_select_options(inner: &str) -> (Vec<String>, Option<String>) {
    let bytes = inner.as_bytes();
    let len = bytes.len();
    let mut pos = 0usize;
    let mut values = Vec::new();
    let mut selected_default = None;

    while pos < len {
        let Some(rel_lt) = bytes[pos..].iter().position(|&b| b == b'<') else {
            break;
        };
        let lt = pos + rel_lt;
        if let Some(after_skip) = skip_comment_or_raw_block(bytes, lt) {
            pos = after_skip;
            continue;
        }
        let Some((tag_name, is_closing, attrs_slice, after_gt)) = parse_html_tag(inner, lt) else {
            pos = lt + 1;
            continue;
        };
        pos = after_gt;
        if is_closing || !tag_name.eq_ignore_ascii_case("option") {
            continue;
        }
        let attrs = parse_html_attrs(attrs_slice);
        let (opt_inner, next_pos) =
            read_until_closing_tag(inner, pos, "option").unwrap_or((&inner[pos..], len));
        pos = next_pos;

        let val = get_attr(&attrs, "value")
            .map(decode_html_entities)
            .map(|s| s.trim().to_owned())
            .unwrap_or_else(|| collapse_whitespace(&decode_html_entities(&strip_tags(opt_inner))));
        if has_truthy_bool_attr(&attrs, "selected") && selected_default.is_none() {
            selected_default = Some(val.clone());
        }
        if !val.is_empty() && !values.contains(&val) {
            values.push(val);
        }
    }

    (values, selected_default)
}

fn skip_comment_or_raw_block(bytes: &[u8], lt: usize) -> Option<usize> {
    let rest = &bytes[lt..];
    if rest.starts_with(b"<!--") {
        let end = rest[4..]
            .windows(3)
            .position(|w| w == b"-->")
            .map(|i| lt + 4 + i + 3)
            .unwrap_or(bytes.len());
        return Some(end);
    }
    for raw_tag in [b"script".as_slice(), b"style".as_slice()] {
        if rest.len() > 1 + raw_tag.len()
            && rest[1..1 + raw_tag.len()].eq_ignore_ascii_case(raw_tag)
            && matches!(
                rest[1 + raw_tag.len()],
                b' ' | b'\t' | b'\n' | b'\r' | b'>' | b'/'
            )
        {
            if let Some(gt) = find_tag_end(bytes, lt + 1) {
                let close_start = gt + 1;
                let mut i = close_start;
                while i + 2 + raw_tag.len() < bytes.len() {
                    if bytes[i] == b'<'
                        && bytes[i + 1] == b'/'
                        && bytes[i + 2..i + 2 + raw_tag.len()].eq_ignore_ascii_case(raw_tag)
                    {
                        if let Some(close_gt) = find_tag_end(bytes, i + 2 + raw_tag.len()) {
                            return Some(close_gt + 1);
                        }
                    }
                    i += 1;
                }
                return Some(bytes.len());
            }
        }
    }
    None
}

fn find_tag_end(bytes: &[u8], start: usize) -> Option<usize> {
    let mut i = start;
    let mut quote: Option<u8> = None;
    while i < bytes.len() {
        let b = bytes[i];
        match quote {
            Some(q) => {
                if b == q {
                    quote = None;
                }
            }
            None => match b {
                b'"' | b'\'' => quote = Some(b),
                b'>' => return Some(i),
                _ => {}
            },
        }
        i += 1;
    }
    None
}

fn parse_html_tag(html: &str, lt: usize) -> Option<(&str, bool, &str, usize)> {
    let bytes = html.as_bytes();
    let gt = find_tag_end(bytes, lt + 1)?;
    let mut i = lt + 1;
    if i >= gt {
        return None;
    }
    if bytes[i] == b'!' || bytes[i] == b'?' {
        return None;
    }
    let is_closing = bytes[i] == b'/';
    if is_closing {
        i += 1;
    }
    while i < gt && bytes[i].is_ascii_whitespace() {
        i += 1;
    }
    let name_start = i;
    while i < gt && !bytes[i].is_ascii_whitespace() && bytes[i] != b'/' {
        i += 1;
    }
    if name_start == i {
        return None;
    }
    let tag_name = &html[name_start..i];
    let mut attrs_end = gt;
    while attrs_end > i
        && (bytes[attrs_end - 1].is_ascii_whitespace() || bytes[attrs_end - 1] == b'/')
    {
        attrs_end -= 1;
    }
    let attrs_slice = &html[i..attrs_end];
    Some((tag_name, is_closing, attrs_slice, gt + 1))
}

fn read_until_closing_tag<'a>(
    html: &'a str,
    start: usize,
    tag_name: &str,
) -> Option<(&'a str, usize)> {
    let bytes = html.as_bytes();
    let mut pos = start;
    while pos < bytes.len() {
        let rel_lt = bytes[pos..].iter().position(|&b| b == b'<')?;
        let lt = pos + rel_lt;
        if let Some((name, is_closing, _, after_gt)) = parse_html_tag(html, lt) {
            if is_closing && name.eq_ignore_ascii_case(tag_name) {
                return Some((&html[start..lt], after_gt));
            }
            pos = after_gt;
        } else {
            pos = lt + 1;
        }
    }
    None
}

fn parse_html_attrs(input: &str) -> Vec<(&str, Option<&str>)> {
    let bytes = input.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;
    let mut attrs = Vec::new();

    while i < len {
        while i < len && (bytes[i].is_ascii_whitespace() || bytes[i] == b'/') {
            i += 1;
        }
        if i >= len {
            break;
        }
        let name_start = i;
        while i < len && !bytes[i].is_ascii_whitespace() && bytes[i] != b'=' && bytes[i] != b'/' {
            i += 1;
        }
        let name = &input[name_start..i];
        if name.is_empty() {
            i += 1;
            continue;
        }
        while i < len && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i < len && bytes[i] == b'=' {
            i += 1;
            while i < len && bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            if i >= len {
                attrs.push((name, Some("")));
                break;
            }
            let val = if bytes[i] == b'"' || bytes[i] == b'\'' {
                let q = bytes[i];
                i += 1;
                let val_start = i;
                while i < len && bytes[i] != q {
                    i += 1;
                }
                let slice = &input[val_start..i];
                if i < len {
                    i += 1;
                }
                slice
            } else {
                let val_start = i;
                while i < len && !bytes[i].is_ascii_whitespace() {
                    i += 1;
                }
                &input[val_start..i]
            };
            attrs.push((name, Some(val)));
        } else {
            attrs.push((name, None));
        }
    }

    attrs
}

fn get_attr<'a>(attrs: &[(&'a str, Option<&'a str>)], target: &str) -> Option<&'a str> {
    attrs
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(target))
        .and_then(|(_, v)| *v)
}

fn has_truthy_bool_attr(attrs: &[(&str, Option<&str>)], target: &str) -> bool {
    attrs
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(target))
        .is_some_and(|(_, v)| match v {
            None => true,
            Some(s) => {
                let trimmed = s.trim();
                !trimmed.eq_ignore_ascii_case("false") && trimmed != "0"
            }
        })
}

fn strip_tags(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut in_tag = false;
    for ch in s.chars() {
        match ch {
            '<' => in_tag = true,
            '>' => in_tag = false,
            c if !in_tag => out.push(c),
            _ => {}
        }
    }
    out
}

fn collapse_whitespace(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut pending_space = false;
    for ch in s.chars() {
        if ch.is_whitespace() {
            if !out.is_empty() {
                pending_space = true;
            }
        } else {
            if pending_space {
                out.push(' ');
                pending_space = false;
            }
            out.push(ch);
        }
    }
    out
}

fn decode_html_entities(s: &str) -> String {
    if !s.contains('&') {
        return s.to_owned();
    }
    s.replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&apos;", "'")
        .replace("&nbsp;", " ")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn consent_btn(cmp: &str, id: &str, text: &str, index: usize) -> ConsentCandidate {
        ConsentCandidate {
            index,
            cmp: cmp.to_owned(),
            selector: format!("#{id}"),
            tag: "button".to_owned(),
            text: text.to_owned(),
            id: id.to_owned(),
            classes: String::new(),
            is_fixed_overlay: false,
            is_clickable_control: true,
        }
    }

    fn expand_btn(tag: &str, text: &str, index: usize) -> ExpandCandidate {
        ExpandCandidate {
            index,
            selector: format!("{tag}.btn-{index}"),
            tag: tag.to_owned(),
            button_type: "button".to_owned(),
            text: text.to_owned(),
            href: None,
            resolved_href: None,
            target_attr: String::new(),
            in_form: false,
            has_form_action: false,
            mutating_method: String::new(),
            onclick: String::new(),
            id: String::new(),
            classes: String::new(),
            disabled: false,
            from_playbook: false,
        }
    }

    #[test]
    fn cmp_selects_reject_only_and_never_accept_all() {
        // OneTrust: Accept All first, Reject All second -> must pick Reject All.
        let onetrust = vec![
            consent_btn("onetrust", "onetrust-accept-btn-handler", "Accept All", 0),
            consent_btn("onetrust", "onetrust-reject-all-handler", "Reject All", 1),
        ];
        assert_eq!(
            select_consent_action(&onetrust),
            Some(ConsentDecision::Click {
                index: 1,
                target: "onetrust:#onetrust-reject-all-handler (Reject All)".into(),
            })
        );

        // Didomi: Agree first, Disagree second -> must pick Disagree.
        let didomi = vec![
            consent_btn("didomi", "didomi-notice-agree-button", "Agree & Close", 0),
            consent_btn(
                "didomi",
                "didomi-notice-disagree-button",
                "Continue without agreeing",
                1,
            ),
        ];
        assert!(matches!(
            select_consent_action(&didomi),
            Some(ConsentDecision::Click { index: 1, .. })
        ));

        // Quantcast: primary (Accept) vs secondary (Reject).
        let quantcast = vec![
            ConsentCandidate {
                index: 0,
                cmp: "quantcast".into(),
                selector: r#"button[mode="primary"]"#.into(),
                tag: "button".into(),
                text: "AGREE".into(),
                id: String::new(),
                classes: "qc-cmp2-summary-buttons".into(),
                is_fixed_overlay: false,
                is_clickable_control: true,
            },
            ConsentCandidate {
                index: 1,
                cmp: "quantcast".into(),
                selector: r#"button[mode="secondary"]"#.into(),
                tag: "button".into(),
                text: "DISAGREE".into(),
                id: String::new(),
                classes: "qc-cmp2-disagree-btn".into(),
                is_fixed_overlay: false,
                is_clickable_control: true,
            },
        ];
        assert!(matches!(
            select_consent_action(&quantcast),
            Some(ConsentDecision::Click { index: 1, .. })
        ));

        // Sourcepoint & Usercentrics reject-only selection.
        let sourcepoint = vec![
            consent_btn("sourcepoint", "sp-accept", "Accept All", 0),
            ConsentCandidate {
                index: 1,
                cmp: "sourcepoint".into(),
                selector: "button.sp_choice_type_13".into(),
                tag: "button".into(),
                text: "Reject All".into(),
                id: String::new(),
                classes: "sp_choice_type_13".into(),
                is_fixed_overlay: false,
                is_clickable_control: true,
            },
        ];
        assert!(matches!(
            select_consent_action(&sourcepoint),
            Some(ConsentDecision::Click { index: 1, .. })
        ));

        let usercentrics = vec![
            consent_btn("usercentrics", "uc-accept-all-button", "Accept All", 0),
            consent_btn("usercentrics", "uc-deny-all-button", "Deny All", 1),
        ];
        assert!(matches!(
            select_consent_action(&usercentrics),
            Some(ConsentDecision::Click { index: 1, .. })
        ));

        // If ONLY Accept All exists, NEVER click it!
        let accept_only = vec![
            consent_btn("onetrust", "onetrust-accept-btn-handler", "Accept All", 0),
            consent_btn("generic", "ja-agree", "すべて同意", 1),
        ];
        assert_eq!(select_consent_action(&accept_only), None);
    }

    #[test]
    fn unknown_fixed_consent_overlay_is_hidden_when_no_reject_button_exists() {
        let candidates = vec![
            consent_btn("generic", "accept-btn", "Accept Cookies", 0),
            ConsentCandidate {
                index: 1,
                cmp: "generic".into(),
                selector: "div.cookie-modal".into(),
                tag: "div".into(),
                text: "We use cookies".into(),
                id: String::new(),
                classes: "cookie-modal".into(),
                is_fixed_overlay: true,
                is_clickable_control: false,
            },
        ];
        assert_eq!(
            select_consent_action(&candidates),
            Some(ConsentDecision::HideOverlay {
                index: 1,
                target: "hide-overlay:div.cookie-modal".into(),
            })
        );
    }

    #[test]
    fn expand_filter_allows_safe_prose_buttons_and_rejects_dangerous_controls() {
        let page_url = "https://example.com/articles/123";

        let read_more = expand_btn("button", "Read more", 0);
        let ja_more = expand_btn("button", "続きを読む", 1);
        let ja_show = expand_btn("button", "もっと見る", 2);
        let in_page_anchor = ExpandCandidate {
            href: Some("#more".into()),
            resolved_href: Some("https://example.com/articles/123#more".into()),
            ..expand_btn("a", "Show more", 3)
        };
        assert!(is_safe_expand_candidate(&read_more, page_url));
        assert!(is_safe_expand_candidate(&ja_more, page_url));
        assert!(is_safe_expand_candidate(&ja_show, page_url));
        assert!(is_safe_expand_candidate(&in_page_anchor, page_url));

        // Login, purchase, external link, and form submit must ALL be rejected.
        let login = expand_btn("button", "ログインして続きを読む", 4);
        let buy = expand_btn("button", "Buy now to Read more", 5);
        let external_link = ExpandCandidate {
            href: Some("/other-page".into()),
            resolved_href: Some("https://example.com/other-page".into()),
            ..expand_btn("a", "Read more", 6)
        };
        let submit_input = ExpandCandidate {
            tag: "input".into(),
            button_type: "submit".into(),
            ..expand_btn("input", "Read more", 7)
        };
        let form_default_button = ExpandCandidate {
            tag: "button".into(),
            button_type: String::new(),
            in_form: true,
            ..expand_btn("button", "Read more", 8)
        };
        assert!(!is_safe_expand_candidate(&login, page_url));
        assert!(!is_safe_expand_candidate(&buy, page_url));
        assert!(!is_safe_expand_candidate(&external_link, page_url));
        assert!(!is_safe_expand_candidate(&submit_input, page_url));
        assert!(!is_safe_expand_candidate(&form_default_button, page_url));
    }

    #[test]
    fn scroll_step_evaluation_detects_growth_and_stabilization() {
        let initial = ScrollMetrics {
            scroll_height: 2000,
            client_height: 800,
            scroll_top: 0,
            text_len: 500,
        };
        assert!(should_scroll_initial(initial));
        assert_eq!(next_scroll_position(initial), 800);

        let grew = ScrollMetrics {
            scroll_height: 2800,
            client_height: 800,
            scroll_top: 800,
            text_len: 950,
        };
        assert_eq!(
            evaluate_scroll_step(initial, grew),
            ScrollStepOutcome::Grew {
                height_delta: 800,
                text_delta: 450,
            }
        );

        let stabilized = ScrollMetrics {
            scroll_height: 2800,
            client_height: 800,
            scroll_top: 1600,
            text_len: 950,
        };
        assert_eq!(
            evaluate_scroll_step(grew, stabilized),
            ScrollStepOutcome::Stabilized
        );
    }

    #[test]
    fn performed_actions_serialize_with_expected_schema() {
        let actions = vec![
            PerformedAction {
                kind: PerformedActionKind::Consent,
                target: "onetrust:#onetrust-reject-all-handler".into(),
            },
            PerformedAction {
                kind: PerformedActionKind::Expand,
                target: "button.more (続きを読む)".into(),
            },
            PerformedAction {
                kind: PerformedActionKind::Scroll,
                target: "window step=1 y=800 (+600h/+400chars)".into(),
            },
        ];
        let val = serde_json::to_value(&actions).unwrap();
        assert_eq!(val[0]["kind"], "consent");
        assert_eq!(val[0]["target"], "onetrust:#onetrust-reject-all-handler");
        assert_eq!(val[1]["kind"], "expand");
        assert_eq!(val[2]["kind"], "scroll");
    }

    fn accordion_btn(text: &str, index: usize) -> AccordionCandidate {
        AccordionCandidate {
            index,
            selector: format!("button.faq-{index}"),
            tag: "button".to_owned(),
            role: String::new(),
            button_type: "button".to_owned(),
            text: text.to_owned(),
            aria_expanded: "false".to_owned(),
            aria_haspopup: String::new(),
            href: None,
            resolved_href: None,
            target_attr: String::new(),
            in_form: false,
            has_form_action: false,
            mutating_method: String::new(),
            onclick: String::new(),
            id: String::new(),
            classes: format!("faq-{index}"),
            disabled: false,
            in_chrome_landmark: false,
        }
    }

    fn tab_btn(group_id: usize, label: &str, index: usize) -> TabCandidate {
        TabCandidate {
            index,
            group_id,
            selector: format!("#tab-{index}"),
            label: label.to_owned(),
            tag: "button".to_owned(),
            button_type: "button".to_owned(),
            aria_selected: "false".to_owned(),
            aria_controls: format!("panel-{index}"),
            href: None,
            resolved_href: None,
            target_attr: String::new(),
            in_form: false,
            has_form_action: false,
            mutating_method: String::new(),
            onclick: String::new(),
            id: format!("tab-{index}"),
            classes: "tab".to_owned(),
            disabled: false,
        }
    }

    #[test]
    fn unfold_is_opt_in_by_default() {
        let opts = PreExtractOptions::default();
        assert!(!opts.unfold);
        assert_eq!(opts.max_unfold_details, DEFAULT_MAX_UNFOLD_DETAILS);
        assert_eq!(opts.max_unfold_accordions, DEFAULT_MAX_UNFOLD_ACCORDIONS);
        assert_eq!(opts.max_unfold_tabs, DEFAULT_MAX_UNFOLD_TABS);
        assert_eq!(
            opts.max_unfold_expand_clicks,
            DEFAULT_MAX_UNFOLD_EXPAND_CLICKS
        );
    }

    #[test]
    fn unfold_details_skips_hidden_ancestors_and_respects_cap() {
        let candidates = vec![
            DetailsCandidate {
                index: 0,
                selector: "#faq-1".into(),
                summary_text: "Question 1".into(),
                id: "faq-1".into(),
                classes: String::new(),
                hidden_ancestor: false,
            },
            DetailsCandidate {
                index: 1,
                selector: "#trap".into(),
                summary_text: "Hidden trap".into(),
                id: "trap".into(),
                classes: String::new(),
                hidden_ancestor: true,
            },
            DetailsCandidate {
                index: 2,
                selector: "#faq-2".into(),
                summary_text: "Question 2".into(),
                id: "faq-2".into(),
                classes: String::new(),
                hidden_ancestor: false,
            },
            DetailsCandidate {
                index: 3,
                selector: "#faq-3".into(),
                summary_text: "Question 3".into(),
                id: "faq-3".into(),
                classes: String::new(),
                hidden_ancestor: false,
            },
        ];
        let picked = select_unfold_details(&candidates, 2);
        let indices: Vec<usize> = picked.iter().map(|c| c.index).collect();
        assert_eq!(indices, vec![0, 2]);
    }

    #[test]
    fn unfold_accordion_guard_allows_safe_faq_and_blocks_destructive_controls() {
        let page_url = "https://docs.example.test/api";

        // Safe FAQ accordions including benign words containing short substrings
        // ("PostgreSQL", "payload", "border").
        assert!(is_safe_unfold_accordion_candidate(
            &accordion_btn("How do I configure PostgreSQL payload borders?", 0),
            page_url
        ));
        assert!(is_safe_unfold_accordion_candidate(
            &accordion_btn("よくある質問：料金プランの違い", 1),
            page_url
        ));

        // Already expanded, role="tab", chrome landmark, or popup menu -> rejected.
        assert!(!is_safe_unfold_accordion_candidate(
            &AccordionCandidate {
                aria_expanded: "true".into(),
                ..accordion_btn("Already open", 2)
            },
            page_url
        ));
        assert!(!is_safe_unfold_accordion_candidate(
            &AccordionCandidate {
                role: "tab".into(),
                ..accordion_btn("Python", 3)
            },
            page_url
        ));
        assert!(!is_safe_unfold_accordion_candidate(
            &AccordionCandidate {
                in_chrome_landmark: true,
                ..accordion_btn("Navigation Menu", 4)
            },
            page_url
        ));
        assert!(!is_safe_unfold_accordion_candidate(
            &AccordionCandidate {
                aria_haspopup: "menu".into(),
                ..accordion_btn("More options", 5)
            },
            page_url
        ));

        // Form submit, mutating HTTP method, delete/auth/purchase/POST, external link, disabled -> rejected.
        let dangerous = [
            AccordionCandidate {
                in_form: true,
                button_type: String::new(),
                ..accordion_btn("FAQ Question", 10)
            },
            AccordionCandidate {
                button_type: "submit".into(),
                ..accordion_btn("FAQ Question", 11)
            },
            AccordionCandidate {
                mutating_method: "post".into(),
                ..accordion_btn("FAQ Question", 12)
            },
            AccordionCandidate {
                mutating_method: "delete".into(),
                ..accordion_btn("FAQ Question", 13)
            },
            AccordionCandidate {
                onclick: "fetch('/api/delete')".into(),
                ..accordion_btn("FAQ Question", 14)
            },
            accordion_btn("Delete account", 15),
            accordion_btn("アカウントを削除する", 16),
            accordion_btn("Sign in to view", 17),
            accordion_btn("Buy pro plan", 18),
            accordion_btn("Post comment", 19),
            AccordionCandidate {
                tag: "a".into(),
                href: Some("https://other.example/login".into()),
                resolved_href: Some("https://other.example/login".into()),
                ..accordion_btn("FAQ Question", 20)
            },
            AccordionCandidate {
                disabled: true,
                ..accordion_btn("FAQ Question", 21)
            },
        ];
        for cand in &dangerous {
            assert!(
                !is_safe_unfold_accordion_candidate(cand, page_url),
                "should block dangerous accordion: {cand:?}"
            );
        }
    }

    #[test]
    fn unfold_tabs_selects_safe_groups_filters_unsafe_and_builds_headed_html() {
        let page_url = "https://docs.example.test/sdk";
        let candidates = vec![
            TabCandidate {
                aria_selected: "true".into(),
                ..tab_btn(0, "Python", 0)
            },
            tab_btn(0, "Rust", 1),
            tab_btn(0, "curl", 2),
            // Unsafe tab in same group (form submit / delete) -> filtered out.
            TabCandidate {
                in_form: true,
                button_type: "submit".into(),
                ..tab_btn(0, "Submit", 3)
            },
            // Single-tab group -> ignored.
            tab_btn(1, "Solo Tab", 4),
        ];

        let selected = select_unfold_tabs(&candidates, page_url, 10);
        let labels: Vec<&str> = selected.iter().map(|t| t.label.as_str()).collect();
        assert_eq!(labels, vec!["Python", "Rust", "curl"]);

        // Cap is strictly enforced.
        let capped = select_unfold_tabs(&candidates, page_url, 2);
        assert_eq!(capped.len(), 2);

        // Harvest HTML includes escaped <h3> headings and skips empty panels.
        let html = build_tab_harvest_html(&[
            HarvestedTab {
                label: "Python <3.12>".into(),
                html: "<pre><code>print('hi')</code></pre>".into(),
            },
            HarvestedTab {
                label: "Empty".into(),
                html: "   ".into(),
            },
            HarvestedTab {
                label: "Rust".into(),
                html: "<pre><code>println!(\"hi\");</code></pre>".into(),
            },
        ]);
        assert!(html.starts_with("<section data-rs-unfolded-tabs=\"1\">"));
        assert!(html.contains("<h3>Python &lt;3.12&gt;</h3>"));
        assert!(html.contains("<h3>Rust</h3>"));
        assert!(!html.contains("<h3>Empty</h3>"));
    }

    #[test]
    fn unfold_mode_extends_safe_expand_phrases_without_weakening_safety_guard() {
        let page_url = "https://example.test/compare";
        let show_all_ja = expand_btn("button", "すべて表示", 0);
        let show_all_en = expand_btn("button", "Show all", 1);
        let dangerous_delete = expand_btn("button", "削除してすべて表示", 2);
        let dangerous_post = ExpandCandidate {
            mutating_method: "post".into(),
            ..expand_btn("button", "Show all", 3)
        };

        // Without --unfold: extended phrases are NOT clicked.
        assert!(!is_safe_expand_candidate_for_mode(
            &show_all_ja,
            page_url,
            false
        ));
        assert!(!is_safe_expand_candidate_for_mode(
            &show_all_en,
            page_url,
            false
        ));

        // With --unfold: safe read-only phrases ARE clicked, dangerous controls remain blocked.
        assert!(is_safe_expand_candidate_for_mode(
            &show_all_ja,
            page_url,
            true
        ));
        assert!(is_safe_expand_candidate_for_mode(
            &show_all_en,
            page_url,
            true
        ));
        assert!(!is_safe_expand_candidate_for_mode(
            &dangerous_delete,
            page_url,
            true
        ));
        assert!(!is_safe_expand_candidate_for_mode(
            &dangerous_post,
            page_url,
            true
        ));
    }

    #[test]
    fn chart_probe_js_and_validation_cover_major_libraries_and_escape_script_tags() {
        let probe = build_chart_probe_js();
        for needle in [
            "window.Chart",
            "window.echarts",
            "window.Highcharts",
            ".js-plotly-plot",
            "window.Apex",
            "rasterFallbacks",
        ] {
            assert!(probe.contains(needle), "probe JS missing {needle}");
        }

        assert_eq!(validate_chart_probe_payload(&json!({})), None);
        assert_eq!(
            validate_chart_probe_payload(&json!({"charts": [], "raster_fallbacks": []})),
            None
        );

        let payload = json!({
            "charts": [
                {
                    "source": "chart_js",
                    "chart_type": "bar",
                    "title": "Sales </script> Q1",
                    "labels": ["Jan", "Feb"],
                    "series": [{ "name": "Rev", "values": [10, 20] }]
                },
                {
                    "source": "echarts",
                    "chart_type": "line",
                    "title": "Latency",
                    "labels": ["T1"],
                    "series": [{ "name": "P99", "values": [42] }]
                }
            ],
            "raster_fallbacks": [
                { "element": "canvas", "selector": "#raw", "bounds": { "x": 0, "y": 0, "width": 200, "height": 100 } }
            ]
        });
        assert_eq!(validate_chart_probe_payload(&payload), Some((2, 1)));

        let inject = build_chart_inject_js(&payload);
        assert!(inject.contains("data-rustscrapling-charts"));
        assert!(!inject.contains("</script>"));
    }

    #[tokio::test]
    async fn mock_cdp_chart_probe_extracts_and_injects_chart_payload() {
        use futures_util::{SinkExt, StreamExt};
        use std::sync::{
            atomic::{AtomicBool, Ordering},
            Arc,
        };
        use tokio::net::TcpListener;
        use tokio_tungstenite::{accept_async, tungstenite::Message};

        let probed = Arc::new(AtomicBool::new(false));
        let injected = Arc::new(AtomicBool::new(false));
        let probed_srv = Arc::clone(&probed);
        let injected_srv = Arc::clone(&injected);

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("ws://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let mut ws = accept_async(socket).await.unwrap();
            while let Some(Ok(Message::Text(text))) = ws.next().await {
                let request: Value = serde_json::from_str(&text).unwrap();
                let method = request["method"].as_str().unwrap_or_default();
                let result = match method {
                    "Target.createTarget" => json!({"targetId": "chart-tab"}),
                    "Target.attachToTarget" => json!({"sessionId": "chart-session"}),
                    "Page.enable"
                    | "Page.setLifecycleEventsEnabled"
                    | "Emulation.setFocusEmulationEnabled"
                    | "Network.enable" => json!({}),
                    "Page.navigate" => json!({"frameId": "chart-tab", "loaderId": "nav"}),
                    "Page.getFrameTree" => {
                        json!({"frameTree":{"frame":{"id": "chart-tab", "url": "https://example.test/charts"}}})
                    }
                    "DOM.getDocument" => json!({"root":{
                        "nodeId": 1, "backendNodeId": 1, "nodeType": 9, "nodeName": "#document",
                        "localName": "", "nodeValue": ""
                    }}),
                    "DOM.getOuterHTML" => {
                        json!({"outerHTML": "<html><body><canvas id=\"c1\"></canvas></body></html>"})
                    }
                    "Runtime.evaluate" => {
                        let expr = request["params"]["expression"].as_str().unwrap_or_default();
                        let val =
                            if expr.contains("window.Chart") && expr.contains(".js-plotly-plot") {
                                probed_srv.store(true, Ordering::SeqCst);
                                json!({
                                    "charts": [
                                        {
                                            "source": "chart_js",
                                            "chart_type": "bar",
                                            "title": "Revenue",
                                            "labels": ["Q1", "Q2"],
                                            "series": [{"name": "2026", "values": [100, 140]}]
                                        }
                                    ],
                                    "raster_fallbacks": []
                                })
                            } else if expr.contains("data-rustscrapling-charts") {
                                injected_srv.store(true, Ordering::SeqCst);
                                json!(true)
                            } else {
                                json!({"candidates": [], "page_url": "https://example.test/charts"})
                            };
                        json!({"result": {"value": val}})
                    }
                    _ => json!({}),
                };
                ws.send(Message::Text(
                    json!({"id": request["id"], "result": result})
                        .to_string()
                        .into(),
                ))
                .await
                .unwrap();
                if method == "Page.navigate" {
                    for ev in [
                        json!({"method":"Network.responseReceived","sessionId":"chart-session","params":{"requestId":"doc","type":"Document","response":{"url":"https://example.test/charts","status":200,"mimeType":"text/html","headers":{"Content-Type":"text/html"}}}}),
                        json!({"method":"Page.frameNavigated","sessionId":"chart-session","params":{"frame":{"id":"chart-tab","loaderId":"nav","url":"https://example.test/charts"}}}),
                        json!({"method":"Page.loadEventFired","sessionId":"chart-session","params":{"timestamp":1.0}}),
                    ] {
                        ws.send(Message::Text(ev.to_string().into())).await.unwrap();
                    }
                }
            }
        });

        let client = crate::BrowserClient::connect(&endpoint).await.unwrap();
        let resp = client
            .get(
                "https://example.test/charts",
                crate::BrowserGetOptions {
                    navigation_timeout: Duration::from_secs(5),
                    pre_extract: PreExtractOptions {
                        enabled: true,
                        dismiss_consent: false,
                        expand_content: false,
                        lazy_scroll: false,
                        extract_charts: true,
                        ..PreExtractOptions::default()
                    },
                    ..crate::BrowserGetOptions::default()
                },
            )
            .await
            .unwrap();

        assert!(probed.load(Ordering::SeqCst), "chart probe should have run");
        assert!(
            injected.load(Ordering::SeqCst),
            "chart payload should have been injected"
        );
        assert_eq!(resp.actions.len(), 1);
        assert_eq!(resp.actions[0].target, "charts:1:fallbacks:0");
    }
}
