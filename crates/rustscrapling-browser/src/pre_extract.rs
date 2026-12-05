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
/// Default maximum number of incremental lazy-load scroll steps.
pub const DEFAULT_MAX_SCROLL_STEPS: usize = 4;
/// Default settle delay (ms) after each scroll step for lazy prose to render.
pub const DEFAULT_SCROLL_SETTLE_MS: u64 = 250;
/// Default settle delay (ms) after a consent or expand click.
pub const DEFAULT_INTERACTION_SETTLE_MS: u64 = 150;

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
    pub max_expand_clicks: usize,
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
            max_expand_clicks: DEFAULT_MAX_EXPAND_CLICKS,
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
    pub onclick: String,
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub classes: String,
    #[serde(default)]
    pub from_playbook: bool,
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

const FORBIDDEN_EXPAND_TEXT_TOKENS: &[&str] = &[
    "login",
    "log in",
    "sign in",
    "signin",
    "sign up",
    "signup",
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
    "ログイン",
    "サインイン",
    "会員登録",
    "新規登録",
    "有料会員",
    "購入",
    "買う",
    "カート",
    "注文",
    "申し込む",
    "購読",
    "送信",
];

const FORBIDDEN_EXPAND_ATTR_TOKENS: &[&str] = &[
    "login",
    "signin",
    "sign-in",
    "signup",
    "sign-up",
    "register",
    "checkout",
    "purchase",
    "buy-now",
    "add-to-cart",
    "paywall",
    "subscribe",
];

fn normalize_text(raw: &str) -> String {
    raw.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

/// Returns true if a consent candidate appears to be an accept-all / agree button.
pub fn is_accept_all_candidate(c: &ConsentCandidate) -> bool {
    let text = normalize_text(&c.text);
    // Reject-prefixed phrases like "do not accept" or "同意しない" are NOT accept-all.
    if is_reject_or_essential_text(&text) {
        return false;
    }
    if ACCEPT_ALL_PHRASES.iter().any(|p| text.contains(p)) {
        return true;
    }
    let attrs = format!("{} {} {}", c.id, c.classes, c.selector).to_ascii_lowercase();
    if ACCEPT_ALL_ATTR_TOKENS.iter().any(|tok| attrs.contains(tok)) {
        return true;
    }
    // Quantcast primary mode button is Accept All.
    if c.cmp == "quantcast" && attrs.contains("mode=\"primary\"") {
        return true;
    }
    false
}

/// Returns true if text explicitly indicates rejecting or keeping essential-only cookies.
pub fn is_reject_or_essential_text(raw: &str) -> bool {
    let text = normalize_text(raw);
    if text.is_empty() || text.chars().count() > 80 {
        return false;
    }
    REJECT_PHRASES.iter().any(|p| text.contains(p))
}

/// Returns true if a candidate matches a known CMP reject-only selector/id/class.
pub fn is_known_cmp_reject_candidate(c: &ConsentCandidate) -> bool {
    let attrs = format!("{} {} {}", c.id, c.classes, c.selector).to_ascii_lowercase();
    KNOWN_CMP_REJECT_TOKENS
        .iter()
        .any(|tok| attrs.contains(tok))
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
    // 1. Custom playbook selector (reject-only safety invariant still enforced).
    for c in candidates {
        if c.cmp == "playbook" && c.is_clickable_control && !is_accept_all_candidate(c) {
            return Some(ConsentDecision::Click {
                index: c.index,
                target: format!("playbook:{}", display_target(&c.selector, &c.text)),
            });
        }
    }

    // 2. Known CMP reject / essential-only buttons.
    for c in candidates {
        if KNOWN_CMPS.contains(&c.cmp.as_str())
            && c.is_clickable_control
            && !is_accept_all_candidate(c)
            && (is_known_cmp_reject_candidate(c) || is_reject_or_essential_text(&c.text))
        {
            return Some(ConsentDecision::Click {
                index: c.index,
                target: format!("{}:{}", c.cmp, display_target(&c.selector, &c.text)),
            });
        }
    }

    // 3. Generic consent banner reject / essential-only buttons.
    for c in candidates {
        if c.cmp == "generic"
            && c.is_clickable_control
            && !is_accept_all_candidate(c)
            && is_reject_or_essential_text(&c.text)
        {
            return Some(ConsentDecision::Click {
                index: c.index,
                target: display_target(&c.selector, &c.text),
            });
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

/// Returns true if button text matches one of the safe prose expand labels.
pub fn is_expand_button_text(raw: &str) -> bool {
    let text = normalize_text(raw);
    if text.is_empty() || text.chars().count() > 40 {
        return false;
    }
    EXPAND_PHRASES.iter().any(|phrase| text.contains(phrase))
}

fn is_safe_in_page_href(raw_href: &str, resolved_href: Option<&str>, page_url: &str) -> bool {
    let trimmed = raw_href.trim();
    if trimmed.is_empty() || trimmed.starts_with('#') {
        return true;
    }
    let lower = trimmed.to_ascii_lowercase();
    if lower == "javascript:void(0)"
        || lower == "javascript:void(0);"
        || lower == "javascript:;"
        || lower == "javascript:"
    {
        return true;
    }
    // Check if resolved URL stays on the exact same page (ignoring fragment).
    if let (Ok(mut current), Some(resolved)) = (Url::parse(page_url), resolved_href) {
        if let Ok(mut target) = Url::parse(resolved) {
            current.set_fragment(None);
            target.set_fragment(None);
            if current == target && resolved.contains('#') {
                return true;
            }
        }
    }
    false
}

/// Returns true if an expand candidate is safe to click (in-page prose expansion only).
pub fn is_safe_expand_candidate(c: &ExpandCandidate, page_url: &str) -> bool {
    let tag = c.tag.to_ascii_lowercase();
    let button_type = c.button_type.to_ascii_lowercase();

    // Never click form submit buttons.
    if tag == "input" && button_type == "submit" {
        return false;
    }
    if tag == "button" {
        if button_type == "submit" {
            return false;
        }
        // HTML default <button> inside <form> without explicit type="button"/"reset" submits the form.
        if c.in_form && button_type != "button" && button_type != "reset" {
            return false;
        }
    }
    if c.has_form_action || c.onclick.to_ascii_lowercase().contains("submit(") {
        return false;
    }

    // Never follow links that open a new tab or navigate off-page.
    if c.target_attr.eq_ignore_ascii_case("_blank") {
        return false;
    }
    if tag == "a" {
        if let Some(raw_href) = c.href.as_deref() {
            if !is_safe_in_page_href(raw_href, c.resolved_href.as_deref(), page_url) {
                return false;
            }
        }
    }

    // Never click login, purchase, checkout, or submit controls.
    let text = normalize_text(&c.text);
    if FORBIDDEN_EXPAND_TEXT_TOKENS
        .iter()
        .any(|tok| text.contains(tok))
    {
        return false;
    }
    let attrs = format!(
        "{} {} {} {}",
        c.id,
        c.classes,
        c.selector,
        c.href.as_deref().unwrap_or("")
    )
    .to_ascii_lowercase();
    if FORBIDDEN_EXPAND_ATTR_TOKENS
        .iter()
        .any(|tok| attrs.contains(tok))
    {
        return false;
    }

    // Must match playbook selector or safe expand button text.
    c.from_playbook || is_expand_button_text(&c.text)
}

/// Choose the next safe in-page expand button to click.
pub fn select_expand_candidate(
    candidates: &[ExpandCandidate],
    page_url: &str,
) -> Option<ExpandDecision> {
    candidates
        .iter()
        .find(|c| is_safe_expand_candidate(c, page_url))
        .map(|c| ExpandDecision {
            index: c.index,
            target: display_target(&c.selector, &c.text),
        })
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
    let lbl = label.split_whitespace().collect::<Vec<_>>().join(" ");
    match (sel.is_empty(), lbl.is_empty()) {
        (false, false) => {
            let short_lbl: String = lbl.chars().take(32).collect();
            if sel.contains(&short_lbl) {
                sel.to_owned()
            } else {
                format!("{sel} ({short_lbl})")
            }
        }
        (false, true) => sel.to_owned(),
        (true, false) => lbl.chars().take(48).collect(),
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

    if options.expand_content && options.max_expand_clicks > 0 {
        let expand_actions = run_expand_pass(page, options).await;
        actions.extend(expand_actions);
    }

    if options.lazy_scroll && options.max_scroll_steps > 0 {
        let scroll_actions = run_scroll_pass(page, options).await;
        actions.extend(scroll_actions);
    }

    actions
}

async fn run_consent_pass(
    page: &BrowserPage,
    options: &PreExtractOptions,
) -> Option<PerformedAction> {
    let probe_js = build_consent_probe_js(&options.consent_selectors);
    let value = page.evaluate(&probe_js).await.ok()?;
    let candidates_val = value.get("candidates")?.clone();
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

async fn run_expand_pass(page: &BrowserPage, options: &PreExtractOptions) -> Vec<PerformedAction> {
    let mut performed = Vec::new();
    let probe_js = build_expand_probe_js(&options.expand_selectors);
    for _ in 0..options.max_expand_clicks {
        let Ok(value) = page.evaluate(&probe_js).await else {
            break;
        };
        let Some(candidates_val) = value.get("candidates").cloned() else {
            break;
        };
        let page_url = value
            .get("page_url")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let Ok(candidates) = serde_json::from_value::<Vec<ExpandCandidate>>(candidates_val) else {
            break;
        };
        let Some(decision) = select_expand_candidate(&candidates, page_url) else {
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
      onclick: el.getAttribute('onclick') || '',
      id: el.id || '',
      classes: typeof el.className === 'string' ? el.className : '',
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
            onclick: String::new(),
            id: String::new(),
            classes: String::new(),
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
}
