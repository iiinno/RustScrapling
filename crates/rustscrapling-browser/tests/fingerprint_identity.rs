//! The fixed browser identity table and its deterministic selection.
//!
//! Upstream `scrapling.engines.toolbelt.fingerprints` (pinned at
//! `D4Vinci/Scrapling` `95cf9019ab5a5d6f3e9654b7ef1c6a26e29dc5c0`) answers two
//! questions before it builds a browser-mode header set:
//!
//! * `get_os_name()` — which OS this host is, so the generated User-Agent
//!   describes that host (a desktop OS never gets `Android`/`Mobile`) and an
//!   unrecognised host falls back to every OS browserforge supports.
//! * `driven_browser_version()` — which Chromium major the installed
//!   automation package really drives (read from patchright's
//!   `driver/package/browsers.json`), so the browser-facing User-Agent is
//!   rewritten to `Chrome/{major}.0.0.0` instead of the version the
//!   fingerprints data ships.
//!
//! RustScrapling launches its own browser and has no patchright install, so
//! both answers come from the table below instead of from the host and from a
//! driver manifest: `fingerprint_for(seed)` picks one internally consistent
//! identity and keeps picking it for the same seed on every host. That is the
//! whole purpose of the two upstream functions — a User-Agent that agrees with
//! its Client Hints, locale, timezone and impersonation profile, and a Chrome
//! major that does not disagree with the version the tier advertises. These
//! tests pin that contract: determinism, internal consistency, and the version
//! numbers the pinned upstream fixes.

use std::collections::BTreeSet;

use rustscrapling_browser::{fingerprint_for, Fingerprint, FINGERPRINTS};

/// `scrapling/engines/toolbelt/fingerprints.py` at the pinned commit sets
/// `MINIMUM_VERSION = 149`, builds `Browser(name="chrome",
/// min_version=MINIMUM_VERSION)` and a Firefox floor of `147`, and rewrites
/// the browser-mode User-Agent with `re.sub(r"Chrome/[\d.]+",
/// f"Chrome/{driven}.0.0.0", user_agent)`. Its fallback path (no readable
/// driven version) guarantees a Chrome major `>= MINIMUM_VERSION`.
const PINNED_CHROME_MINIMUM: u32 = 149;
const PINNED_FIREFOX_MINIMUM: u32 = 147;

/// Upstream leaves the choice of browser family to the caller and only fixes
/// the minimum versions; the pinned table keeps those numbers here so a drift
/// in either direction is a test failure rather than a silent identity change.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Engine {
    Chromium,
    Firefox,
    Safari,
}

/// Derived from the User-Agent alone, so the profile name check below cannot
/// silently agree with a wrong engine.
fn engine(entry: &Fingerprint) -> Engine {
    let user_agent = entry.user_agent;
    if user_agent.contains("Chrome/") {
        Engine::Chromium
    } else if user_agent.contains("Firefox/") {
        Engine::Firefox
    } else {
        assert!(
            user_agent.contains("Safari/") && user_agent.contains("Version/"),
            "{} is not a browser identity the table knows",
            user_agent
        );
        Engine::Safari
    }
}

fn engine_word(engine: Engine) -> &'static str {
    match engine {
        Engine::Chromium => "chrome",
        Engine::Firefox => "firefox",
        Engine::Safari => "safari",
    }
}

/// The major version the User-Agent advertises, read from the token each
/// engine puts in front of it.
fn user_agent_major(entry: &Fingerprint) -> &'static str {
    let marker = match engine(entry) {
        Engine::Chromium => "Chrome/",
        Engine::Firefox => "Firefox/",
        Engine::Safari => "Version/",
    };
    let user_agent = entry.user_agent;
    user_agent
        .split(marker)
        .nth(1)
        .and_then(|rest| rest.split('.').next())
        .unwrap_or_else(|| panic!("{user_agent} has no {marker} version"))
}

/// The desktop platform a User-Agent token claims.
fn platform_of(user_agent: &str) -> &'static str {
    if user_agent.contains("Windows NT") {
        "Windows"
    } else if user_agent.contains("Macintosh") {
        "macOS"
    } else if user_agent.contains("X11; Linux") {
        "Linux"
    } else {
        panic!("{user_agent} names no desktop platform this table supports")
    }
}

/// Region a locale may legitimately resolve to, so an identity never claims a
/// language and a timezone that no real user pairs.
fn allowed_regions(locale: &str) -> &'static [&'static str] {
    match locale {
        "ja-JP" => &["Asia/"],
        "en-GB" => &["Europe/"],
        "en-US" => &["America/", "Etc/UTC"],
        other => panic!("no region rule for locale {other}"),
    }
}

/// The pin's browser-mode rewrite without a regex dependency: replace the
/// digits after the last `Chrome/` with `{driven}.0.0.0`.
fn rewrite_chrome_version(user_agent: &str, driven: u32) -> String {
    let Some(start) = user_agent.rfind("Chrome/") else {
        return user_agent.to_owned();
    };
    let digits_start = start + "Chrome/".len();
    let digits_end = user_agent[digits_start..]
        .find(|c: char| !(c.is_ascii_digit() || c == '.'))
        .map(|offset| digits_start + offset)
        .unwrap_or(user_agent.len());
    format!(
        "{}Chrome/{driven}.0.0.0{}",
        &user_agent[..start],
        &user_agent[digits_end..]
    )
}

/// `get_os_name` exists so that the same call twice on one host cannot produce
/// two different browsers; here the seed plays that role, and a retry of the
/// same session must not flip fingerprints mid-flight.
#[test]
fn the_same_seed_selects_the_same_identity() {
    assert!(!FINGERPRINTS.is_empty(), "the identity table is empty");
    let length = FINGERPRINTS.len() as u64;
    for seed in 0..(length * 3) {
        let first = fingerprint_for(seed);
        let again = fingerprint_for(seed);
        assert_eq!(first, again);
        assert_eq!(first.user_agent, again.user_agent);
        assert_eq!(first.sec_chua, again.sec_chua);
        assert_eq!(first.locale, again.locale);
        assert_eq!(first.timezone_id, again.timezone_id);
        assert_eq!(first.impersonate, again.impersonate);
        assert_eq!(
            fingerprint_for(seed + length),
            first,
            "seed {seed} and its successor disagree after one wrap"
        );
    }

    // The same seed read from several threads picks the same row, so selection
    // does not depend on any per-thread or per-call state.
    let expected = fingerprint_for(5);
    let shared = std::thread::scope(|scope| {
        let handles: Vec<_> = (0..4).map(|_| scope.spawn(|| fingerprint_for(5))).collect();
        handles
            .into_iter()
            .map(|handle| handle.join().expect("selection thread"))
            .collect::<Vec<_>>()
    });
    for entry in shared {
        assert_eq!(entry, expected);
    }
}

/// The pin asks the host which OS it is and generates headers for it. The Rust
/// table must not: the platform comes from the seed, so a Linux runner and a
/// Windows runner present the identity the seed names.
#[test]
fn selection_never_depends_on_the_host_os() {
    for seed in 0..FINGERPRINTS.len() as u64 {
        assert_eq!(Some(fingerprint_for(seed)), FINGERPRINTS.get(seed as usize));
    }

    // One host can only be one of these three platforms, so a table that holds
    // all of them cannot have read the platform from the running host.
    let platforms: BTreeSet<&str> = FINGERPRINTS
        .iter()
        .map(|entry| platform_of(entry.user_agent))
        .collect();
    assert_eq!(
        platforms,
        BTreeSet::from(["Linux", "Windows", "macOS"]),
        "the table stopped covering every desktop platform the pin can generate for"
    );

    // Every row is selectable, so no identity is dead weight in the table.
    // Rows differ by locale as well as by User-Agent, so the locale is part of
    // the key; each of these pairs names exactly one row.
    let selectable: BTreeSet<(&str, &str)> = (0..FINGERPRINTS.len() as u64)
        .map(|seed| {
            let entry = fingerprint_for(seed);
            (entry.user_agent, entry.locale)
        })
        .collect();
    assert_eq!(selectable.len(), FINGERPRINTS.len());
}

/// The reason `get_os_name` reads the OS at all: an Android/iOS host would get
/// a mobile User-Agent, and a desktop host must never get one. Rust picks from
/// this table only, so the desktop guarantee has to hold for every row.
#[test]
fn every_selectable_identity_is_a_desktop_identity() {
    for seed in 0..FINGERPRINTS.len() as u64 {
        let entry = fingerprint_for(seed);
        let user_agent = entry.user_agent;
        assert!(
            !user_agent.contains("Android") && !user_agent.contains("Mobile"),
            "a desktop identity claims a mobile platform: {user_agent}"
        );
        assert!(
            entry.sec_chua_mobile.is_empty() || entry.sec_chua_mobile == "?0",
            "{} claims a mobile Client Hint for a desktop identity",
            entry.sec_chua_mobile
        );
        assert!(
            ["Windows", "macOS", "Linux"].contains(&platform_of(user_agent)),
            "{user_agent} is not a desktop identity"
        );
    }
}

/// What upstream gets from browserforge: a User-Agent, its Client Hints, its
/// Accept-Language, its locale and its timezone that really co-occur. Here the
/// table is hand-written, so each row has to prove it.
#[test]
fn the_selected_identity_never_contradicts_itself() {
    for entry in FINGERPRINTS {
        let engine = engine(entry);
        let major = user_agent_major(entry);
        let platform = platform_of(entry.user_agent);
        let expected_profile = format!("{}{major}", engine_word(engine));
        assert_eq!(
            entry.impersonate, expected_profile,
            "the impersonation profile disagrees with the User-Agent version of {}",
            entry.user_agent
        );

        match engine {
            Engine::Chromium => {
                assert_eq!(
                    entry.sec_chua.matches(&format!("v=\"{major}\"")).count(),
                    2,
                    "Sec-CH-UA must name Google Chrome and Chromium on the UA major: {}",
                    entry.sec_chua
                );
                assert!(
                    entry.sec_chua.contains("Not_A Brand"),
                    "the GREASE brand is missing from {}",
                    entry.sec_chua
                );
                assert_eq!(entry.sec_chua_platform, format!("\"{platform}\""));
                assert_eq!(entry.sec_chua_mobile, "?0");
            }
            Engine::Firefox | Engine::Safari => {
                // Neither engine sends Client Hints; sending them would be the
                // contradiction upstream's browserforge data never produces.
                assert!(entry.sec_chua.is_empty(), "{}", entry.user_agent);
                assert!(entry.sec_chua_mobile.is_empty(), "{}", entry.user_agent);
                assert!(entry.sec_chua_platform.is_empty(), "{}", entry.user_agent);
            }
        }

        let primary_language = entry
            .accept_language
            .split(',')
            .next()
            .expect("an Accept-Language header has one entry");
        assert_eq!(primary_language, entry.locale);
        assert!(
            allowed_regions(entry.locale)
                .iter()
                .any(|prefix| entry.timezone_id.starts_with(prefix)),
            "{} is not a plausible timezone for {}",
            entry.timezone_id,
            entry.locale
        );

        // The HTTP tier and the browser tier are fed from this one row, so the
        // headers and the page settings must repeat it verbatim.
        let settings = entry.page_settings();
        assert_eq!(settings.user_agent.as_deref(), Some(entry.user_agent));
        assert_eq!(settings.locale.as_deref(), Some(entry.locale));
        assert_eq!(settings.timezone_id.as_deref(), Some(entry.timezone_id));
        let headers = entry.headers();
        assert!(headers.contains(&("user-agent".to_owned(), entry.user_agent.to_owned())));
        assert!(headers.contains(&(
            "accept-language".to_owned(),
            entry.accept_language.to_owned()
        )));
        assert_eq!(
            headers.iter().any(|(name, _)| name == "sec-ch-ua"),
            engine == Engine::Chromium,
            "{} carries the wrong Client Hints",
            entry.user_agent
        );
    }
}

/// `driven_browser_version` exists so the browser-facing User-Agent matches
/// the Chromium the automation package drives, in the exact
/// `Chrome/{major}.0.0.0` form, and so a missing driver still yields a major
/// at or above `MINIMUM_VERSION`. The Rust table replaces that read with a
/// fixed major, so the fixed major has to be the pinned one and the UA has to
/// already be in the rewritten form.
#[test]
fn table_versions_match_the_pinned_upstream() {
    let chromium: Vec<&Fingerprint> = FINGERPRINTS
        .iter()
        .filter(|entry| engine(entry) == Engine::Chromium)
        .collect();
    assert!(!chromium.is_empty(), "the table has no Chrome identity");
    for entry in chromium {
        let major: u32 = user_agent_major(entry)
            .parse()
            .unwrap_or_else(|_| panic!("{} has no numeric Chrome version", entry.user_agent));
        assert_eq!(
            major, PINNED_CHROME_MINIMUM,
            "the fixed Chrome major drifted from the pinned MINIMUM_VERSION"
        );
        assert!(
            entry.user_agent.contains(&format!("Chrome/{major}.0.0.0 ")),
            "{} is not in the Chrome/{{major}}.0.0.0 form the pin writes",
            entry.user_agent
        );
        assert_eq!(
            rewrite_chrome_version(entry.user_agent, major),
            entry.user_agent,
            "the pin's browser-mode rewrite would still change {}",
            entry.user_agent
        );
        assert_eq!(
            rewrite_chrome_version(entry.user_agent, 999),
            entry
                .user_agent
                .replace(&format!("Chrome/{major}.0.0.0"), "Chrome/999.0.0.0"),
            "the rewrite must replace exactly the version token"
        );
    }

    let firefox: Vec<&Fingerprint> = FINGERPRINTS
        .iter()
        .filter(|entry| engine(entry) == Engine::Firefox)
        .collect();
    assert!(!firefox.is_empty(), "the table has no Firefox identity");
    for entry in firefox {
        let major: u32 = user_agent_major(entry)
            .parse()
            .unwrap_or_else(|_| panic!("{} has no numeric Firefox version", entry.user_agent));
        assert!(
            major >= PINNED_FIREFOX_MINIMUM,
            "Firefox {major} is below the pin's floor of {PINNED_FIREFOX_MINIMUM}"
        );
        assert!(
            entry
                .user_agent
                .contains(&format!("rv:{major}.0) Gecko/20100101 Firefox/{major}.0")),
            "{} does not carry Firefox's Gecko pair",
            entry.user_agent
        );
    }

    // The pin names no Safari floor; the version only has to agree with the
    // profile the HTTP tier impersonates.
    for entry in FINGERPRINTS
        .iter()
        .filter(|entry| engine(entry) == Engine::Safari)
    {
        let major = user_agent_major(entry);
        assert!(
            entry
                .user_agent
                .contains(&format!("Version/{major}.0 Safari/605.1.15")),
            "{} does not carry Safari's Version/Safari pair",
            entry.user_agent
        );
    }

    // Fixed values, so a table edit has to be a deliberate change with a new
    // pinned upstream rather than an accidental drift.
    let chrome = FINGERPRINTS
        .iter()
        .find(|entry| engine(entry) == Engine::Chromium)
        .expect("a Chrome identity");
    assert_eq!(
        chrome.user_agent,
        "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/149.0.0.0 Safari/537.36"
    );
    assert_eq!(
        chrome.sec_chua,
        "\"Google Chrome\";v=\"149\", \"Chromium\";v=\"149\", \"Not_A Brand\";v=\"24\""
    );
    assert_eq!(chrome.impersonate, "chrome149");
}
