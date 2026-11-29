//! Upstream `block_ads` parity with the pinned Scrapling v0.5 checkout.
//!
//! `fixtures/oracle/ad_domains_v05.txt` is the upstream
//! `engines/toolbelt/ad_domains.py` list, one domain per line, produced by
//! `oracle/ad_domains_oracle.py --write`. These tests need no browser.

use std::collections::BTreeSet;

use rustscrapling_browser::{ad_domains, resolve_blocked_domains, AD_DOMAINS};

fn fixture() -> Vec<String> {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../fixtures/oracle/ad_domains_v05.txt");
    std::fs::read_to_string(&path)
        .unwrap_or_else(|error| panic!("{}: {error}", path.display()))
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(str::to_owned)
        .collect()
}

#[test]
fn the_builtin_ad_list_matches_the_pinned_upstream_checkout() {
    let expected = fixture();
    assert!(
        expected.len() > 3000,
        "the pinned list is unexpectedly short: {}",
        expected.len()
    );
    assert_eq!(ad_domains().len(), expected.len());
    for (domain, want) in AD_DOMAINS.iter().zip(&expected) {
        assert_eq!(*domain, want.as_str());
    }
    let unique: BTreeSet<&str> = AD_DOMAINS.iter().copied().collect();
    assert_eq!(unique.len(), AD_DOMAINS.len(), "no duplicates");
    assert!(
        AD_DOMAINS.windows(2).all(|pair| pair[0] < pair[1]),
        "the table stays sorted like upstream's"
    );
}

#[test]
fn block_ads_unions_the_caller_list_with_the_builtin_domains() {
    // Upstream `PlaywrightConfig.__post_init__`: `blocked_domains | AD_DOMAINS`.
    let extra = vec![" Example.COM ".to_owned(), ".sub.example.test".to_owned()];
    let resolved = resolve_blocked_domains(Some(&extra), true);
    assert_eq!(resolved.len(), AD_DOMAINS.len() + 2);
    assert!(resolved.windows(2).all(|pair| pair[0] < pair[1]), "sorted");
    for domain in ["example.com", "sub.example.test", "doubleclick.net"] {
        assert!(
            resolved.iter().any(|candidate| candidate == domain),
            "{domain} missing"
        );
    }
    // Without `block_ads` only the caller's own list is blocked, as upstream.
    assert_eq!(
        resolve_blocked_domains(Some(&extra), false),
        vec!["example.com".to_owned(), "sub.example.test".to_owned()]
    );
    assert!(resolve_blocked_domains(None, false).is_empty());
    // A domain that is both user-blocked and on the built-in list appears once.
    let overlap = vec!["doubleclick.net".to_owned()];
    assert_eq!(
        resolve_blocked_domains(Some(&overlap), true).len(),
        AD_DOMAINS.len()
    );
}

/// The blocking payload really is built from the resolved list: one command per
/// navigation, four URL patterns per domain, no network needed.
#[tokio::test]
async fn the_builtin_list_becomes_the_blocked_url_patterns() {
    use futures_util::{SinkExt, StreamExt};
    use serde_json::{json, Value};
    use std::sync::Arc;
    use tokio::{net::TcpListener, sync::Mutex};
    use tokio_tungstenite::{accept_async, tungstenite::Message};

    use rustscrapling_browser::BrowserClient;

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("ws://{}", listener.local_addr().unwrap());
    let recorded = Arc::new(Mutex::new(Vec::<Value>::new()));
    let sent = recorded.clone();
    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let mut socket = accept_async(stream).await.unwrap();
        while let Some(Ok(Message::Text(raw))) = socket.next().await {
            let command: Value = serde_json::from_str(&raw).unwrap();
            let result = match command["method"].as_str().unwrap() {
                "Target.createTarget" => json!({"targetId": "ads-tab"}),
                "Target.attachToTarget" => json!({"sessionId": "ads-page"}),
                "Page.enable"
                | "Page.setLifecycleEventsEnabled"
                | "Emulation.setFocusEmulationEnabled"
                | "Network.enable"
                | "Network.setBlockedURLs"
                | "Target.closeTarget" => json!({}),
                other => panic!("unexpected CDP method: {other}"),
            };
            sent.lock().await.push(command.clone());
            socket
                .send(Message::Text(
                    json!({"id": command["id"], "result": result})
                        .to_string()
                        .into(),
                ))
                .await
                .unwrap();
        }
    });

    let client = BrowserClient::connect(&endpoint).await.unwrap();
    let page = client.open_page(false).await.unwrap();
    // No caller list: the fetch call sends the built-in list alone.
    let domains = resolve_blocked_domains(None, true);
    page.set_blocked_domains(&domains).await.unwrap();
    let commands = recorded.lock().await.clone();
    let blocked = commands
        .iter()
        .find(|command| command["method"] == "Network.setBlockedURLs")
        .expect("Network.setBlockedURLs was sent");
    let patterns = blocked["params"]["urls"].as_array().unwrap();
    assert_eq!(patterns.len(), domains.len() * 4);
    for domain in ["doubleclick.net", "google-analytics.com"] {
        for pattern in [format!("*://{domain}/*"), format!("*://*.{domain}/*")] {
            assert!(
                patterns.iter().any(|sent| sent == &json!(pattern)),
                "{pattern} missing"
            );
        }
    }
    // A domain that is not on the list stays out.
    assert!(!patterns.iter().any(|sent| sent
        .as_str()
        .is_some_and(|pattern| pattern.contains("example.test"))));
    server.abort();
}
