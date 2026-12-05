//! Deterministic unit tests for Issue #137:
//! - Direct OS derivation (`TZ`, `/etc/timezone`, `/etc/localtime`, `LC_ALL`/`LANG`)
//! - Offline GeoIP proxied derivation (built-in IPv4/IPv6 + custom CSV DB, zero network calls)
//! - User override precedence (`--timezone`, `--locale`, `--accept-language`, explicit header)
//! - HTTP `Accept-Language` propagation and `FetchResponse.fingerprint` JSON metadata.

use rustscrapling_fetch::fingerprint::{
    accept_language_for_locale, extract_proxy_host, navigator_languages_from_accept_language,
    normalize_locale,
};
use rustscrapling_fetch::{
    FetchOptions, FetchTier, Fetcher, FingerprintMetadata, FingerprintOverrides,
    FingerprintProfile, OfflineGeoIp, OsEnvironment,
};
use rustscrapling_http::{HttpClient, HttpOptions, HttpRequest};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

#[test]
fn direct_os_derivation_uses_tz_and_lang() {
    let env = OsEnvironment {
        tz: Some("Asia/Tokyo".into()),
        lang: Some("ja_JP.UTF-8".into()),
        ..Default::default()
    };
    let fp = FingerprintProfile::resolve_with_env(
        None,
        &FingerprintOverrides::default(),
        &env,
        &OfflineGeoIp::builtin(),
    );
    assert_eq!(fp.timezone, "Asia/Tokyo");
    assert_eq!(fp.locale, "ja-JP");
    assert_eq!(fp.accept_language, "ja-JP,ja;q=0.9,en-US;q=0.8,en;q=0.7");
    assert_eq!(fp.egress_country.as_deref(), Some("JP"));
}

#[test]
fn direct_os_derivation_handles_localtime_symlink_and_posix_c_fallback() {
    let env = OsEnvironment {
        localtime_target: Some("/usr/share/zoneinfo/Europe/Berlin".into()),
        lc_all: Some("C.UTF-8".into()),
        lang: Some("POSIX".into()),
        ..Default::default()
    };
    let fp = FingerprintProfile::resolve_with_env(
        None,
        &FingerprintOverrides::default(),
        &env,
        &OfflineGeoIp::builtin(),
    );
    assert_eq!(fp.timezone, "Europe/Berlin");
    assert_eq!(fp.locale, "de-DE");
    assert_eq!(fp.accept_language, "de-DE,de;q=0.9,en-US;q=0.8,en;q=0.7");
    assert_eq!(fp.egress_country.as_deref(), Some("DE"));
}

#[test]
fn direct_os_derivation_uses_etc_timezone_and_lc_messages() {
    let env = OsEnvironment {
        etc_timezone: Some("America/New_York\n".into()),
        lc_messages: Some("en_US.UTF-8".into()),
        ..Default::default()
    };
    let fp = FingerprintProfile::resolve_with_env(
        None,
        &FingerprintOverrides::default(),
        &env,
        &OfflineGeoIp::builtin(),
    );
    assert_eq!(fp.timezone, "America/New_York");
    assert_eq!(fp.locale, "en-US");
    assert_eq!(fp.accept_language, "en-US,en;q=0.9");
    assert_eq!(fp.egress_country.as_deref(), Some("US"));
}

#[test]
fn proxied_offline_geoip_resolves_builtin_ipv4_and_ipv6_without_network() {
    // Host is in JP, but proxy egress is in DE / US / GB / JP.
    let jp_host = OsEnvironment {
        tz: Some("Asia/Tokyo".into()),
        lang: Some("ja_JP.UTF-8".into()),
        ..Default::default()
    };
    let geo = OfflineGeoIp::builtin();

    let de = FingerprintProfile::resolve_with_env(
        Some("http://user:secret@78.46.0.1:8080"),
        &FingerprintOverrides::default(),
        &jp_host,
        &geo,
    );
    assert_eq!(de.egress_country.as_deref(), Some("DE"));
    assert_eq!(de.timezone, "Europe/Berlin");
    assert_eq!(de.locale, "de-DE");
    assert_eq!(de.accept_language, "de-DE,de;q=0.9,en-US;q=0.8,en;q=0.7");

    let us = FingerprintProfile::resolve_with_env(
        Some("socks5://8.8.8.8:1080"),
        &FingerprintOverrides::default(),
        &jp_host,
        &geo,
    );
    assert_eq!(us.egress_country.as_deref(), Some("US"));
    assert_eq!(us.timezone, "America/New_York");
    assert_eq!(us.locale, "en-US");
    assert_eq!(us.accept_language, "en-US,en;q=0.9");

    let jp_v6 = FingerprintProfile::resolve_with_env(
        Some("http://[2001:268::1]:3128"),
        &FingerprintOverrides::default(),
        &OsEnvironment::default(),
        &geo,
    );
    assert_eq!(jp_v6.egress_country.as_deref(), Some("JP"));
    assert_eq!(jp_v6.timezone, "Asia/Tokyo");
    assert_eq!(jp_v6.locale, "ja-JP");
}

#[test]
fn proxied_unmapped_or_loopback_proxy_does_not_leak_local_os_timezone() {
    let jp_host = OsEnvironment {
        tz: Some("Asia/Tokyo".into()),
        lang: Some("ja_JP.UTF-8".into()),
        ..Default::default()
    };
    let fp = FingerprintProfile::resolve_with_env(
        Some("http://127.0.0.1:8888"),
        &FingerprintOverrides::default(),
        &jp_host,
        &OfflineGeoIp::builtin(),
    );
    assert_eq!(fp.timezone, "UTC");
    assert_eq!(fp.locale, "en-US");
    assert_eq!(fp.accept_language, "en-US,en;q=0.9");
    assert_eq!(fp.egress_country, None);
}

#[test]
fn custom_offline_csv_geoip_db_uses_longest_prefix_match() {
    let csv = "\
# Custom offline GeoIP table
cidr,country_code,timezone,locale
203.0.113.0/24,FR
203.0.113.128/25,CA,America/Vancouver,fr-CA
2001:db8:cafe::/48,GB,Europe/London,en-GB
";
    let geo = OfflineGeoIp::from_csv_str(csv).expect("valid custom GeoIP CSV");
    let env = OsEnvironment::default();

    let broader = FingerprintProfile::resolve_with_env(
        Some("http://203.0.113.5:8080"),
        &FingerprintOverrides::default(),
        &env,
        &geo,
    );
    assert_eq!(broader.egress_country.as_deref(), Some("FR"));
    assert_eq!(broader.timezone, "Europe/Paris");
    assert_eq!(broader.locale, "fr-FR");

    let narrower = FingerprintProfile::resolve_with_env(
        Some("http://203.0.113.200:8080"),
        &FingerprintOverrides::default(),
        &env,
        &geo,
    );
    assert_eq!(narrower.egress_country.as_deref(), Some("CA"));
    assert_eq!(narrower.timezone, "America/Vancouver");
    assert_eq!(narrower.locale, "fr-CA");
    assert_eq!(
        narrower.accept_language,
        "fr-CA,fr;q=0.9,en-US;q=0.8,en;q=0.7"
    );

    let v6 = FingerprintProfile::resolve_with_env(
        Some("http://[2001:db8:cafe::42]:8080"),
        &FingerprintOverrides::default(),
        &env,
        &geo,
    );
    assert_eq!(v6.egress_country.as_deref(), Some("GB"));
    assert_eq!(v6.timezone, "Europe/London");
    assert_eq!(v6.locale, "en-GB");
}

#[test]
fn explicit_user_overrides_always_take_precedence() {
    let env = OsEnvironment {
        tz: Some("Asia/Tokyo".into()),
        lang: Some("ja_JP.UTF-8".into()),
        ..Default::default()
    };
    let geo = OfflineGeoIp::builtin();

    // Override locale only over a US proxy -> timezone stays US, locale + Accept-Language follow override.
    let overrides = FingerprintOverrides {
        locale: Some("fr_FR".into()),
        ..Default::default()
    };
    let fp =
        FingerprintProfile::resolve_with_env(Some("http://8.8.8.8:8080"), &overrides, &env, &geo);
    assert_eq!(fp.egress_country.as_deref(), Some("US"));
    assert_eq!(fp.timezone, "America/New_York");
    assert_eq!(fp.locale, "fr-FR");
    assert_eq!(fp.accept_language, "fr-FR,fr;q=0.9,en-US;q=0.8,en;q=0.7");

    // Override timezone + locale + explicit Accept-Language -> all three win.
    let all_overrides = FingerprintOverrides {
        timezone: Some("Pacific/Auckland".into()),
        locale: Some("en-NZ".into()),
        accept_language: Some("en-NZ,en;q=0.8,mi;q=0.5".into()),
        geoip_db_path: None,
    };
    let fp2 = FingerprintProfile::resolve_with_env(
        Some("http://78.46.0.1:8080"),
        &all_overrides,
        &env,
        &geo,
    );
    assert_eq!(fp2.timezone, "Pacific/Auckland");
    assert_eq!(fp2.locale, "en-NZ");
    assert_eq!(fp2.accept_language, "en-NZ,en;q=0.8,mi;q=0.5");
    assert_eq!(fp2.navigator_languages(), vec!["en-NZ", "en", "mi"]);

    // Explicit Accept-Language header on HttpRequest is never overwritten.
    let mut req = HttpRequest::get("http://example.com/");
    req.headers
        .insert("accept-language".into(), "ko-KR,ko;q=0.9".into());
    fp2.apply_to_http_request(&mut req);
    assert_eq!(
        req.headers.get("accept-language").unwrap(),
        "ko-KR,ko;q=0.9"
    );
    assert!(!req.headers.contains_key("Accept-Language"));
}

#[test]
fn helper_normalizers_and_extractors_are_consistent() {
    assert_eq!(normalize_locale("ja_jp.UTF-8@euro"), "ja-JP");
    assert_eq!(normalize_locale("de"), "de-DE");
    assert_eq!(
        accept_language_for_locale("ja-JP"),
        "ja-JP,ja;q=0.9,en-US;q=0.8,en;q=0.7"
    );
    assert_eq!(
        navigator_languages_from_accept_language("ja-JP,ja;q=0.9,en-US;q=0.8,en;q=0.7"),
        vec!["ja-JP", "ja", "en-US", "en"]
    );
    assert_eq!(
        extract_proxy_host("http://user:pass@133.1.2.3:8080/path").as_deref(),
        Some("133.1.2.3")
    );
    assert_eq!(
        extract_proxy_host("socks5://[2001:268::1]:1080").as_deref(),
        Some("2001:268::1")
    );
}

#[tokio::test]
async fn fetcher_propagates_accept_language_and_attaches_fingerprint_metadata() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    let server = tokio::spawn(async move {
        let mut received_headers = Vec::new();
        for _ in 0..2 {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut buf = vec![0u8; 4096];
            let n = stream.read(&mut buf).await.unwrap();
            let req_text = String::from_utf8_lossy(&buf[..n]).into_owned();
            received_headers.push(req_text);
            let body = "<html><body><article><p>Fingerprint alignment test content for localhost HTTP verification.</p></article></body></html>";
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            stream.write_all(resp.as_bytes()).await.unwrap();
        }
        received_headers
    });

    let profile = FingerprintProfile {
        timezone: "Europe/Berlin".into(),
        locale: "de-DE".into(),
        accept_language: "de-DE,de;q=0.9,en-US;q=0.8,en;q=0.7".into(),
        egress_country: Some("DE".into()),
    };

    let client = HttpClient::new(HttpOptions {
        direct: true,
        ..HttpOptions::default()
    })
    .unwrap();
    let fetcher = Fetcher::new(client, FetchOptions::default()).with_fingerprint(profile.clone());

    // 1. Default request gets the resolved Accept-Language and fingerprint metadata.
    let url = format!("http://{addr}/aligned");
    let resp1 = fetcher
        .fetch(HttpRequest::get(&url), FetchTier::Http)
        .await
        .unwrap();
    assert_eq!(
        resp1.fingerprint,
        Some(FingerprintMetadata {
            timezone: "Europe/Berlin".into(),
            locale: "de-DE".into(),
            egress_country: Some("DE".into()),
        })
    );
    let serialized = serde_json::to_value(&resp1).unwrap();
    assert_eq!(
        serialized["fingerprint"],
        serde_json::json!({
            "timezone": "Europe/Berlin",
            "locale": "de-DE",
            "egress_country": "DE"
        })
    );

    // 2. Request with explicit Accept-Language header keeps its own header.
    let mut explicit_req = HttpRequest::get(&url);
    explicit_req
        .headers
        .insert("Accept-Language".into(), "fr-FR,fr;q=0.9".into());
    let _resp2 = fetcher.fetch(explicit_req, FetchTier::Http).await.unwrap();

    let received = server.await.unwrap();
    assert!(
        received[0]
            .to_ascii_lowercase()
            .contains("accept-language: de-de,de;q=0.9,en-us;q=0.8,en;q=0.7"),
        "expected aligned Accept-Language header, got:\n{}",
        received[0]
    );
    assert!(
        received[1]
            .to_ascii_lowercase()
            .contains("accept-language: fr-fr,fr;q=0.9"),
        "expected explicit Accept-Language override to win, got:\n{}",
        received[1]
    );
}
