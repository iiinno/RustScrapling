//! On-demand two-class proxy separation (`Direct` vs `StickyResidential`) for
//! WAF blocks and Cloudflare clearance affinity (#69).
//!
//! Normal requests use the direct (non-proxied) tier by default so residential
//! bandwidth is never spent unnecessarily. Only after a host records a WAF
//! refusal (`403`/`429`/challenge) or mints a clearance under sticky routing is
//! the host pinned to a single residential proxy URL for a bounded TTL, keeping
//! `cf_clearance` egress IP affinity aligned with [`crate::clearance::normalize_egress`].

use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use crate::clearance::normalize_egress;

/// Comma-separated list of residential / ISP sticky proxy URLs used ONLY for
/// hosts escalated after a WAF block or clearance mint (#69).
pub const STICKY_PROXIES_ENV: &str = "RUSTSCRAPLING_STICKY_PROXIES";

/// Default domain pin TTL (30 minutes).
pub const DEFAULT_STICKY_TTL: Duration = Duration::from_secs(30 * 60);

/// Maximum number of concurrently pinned hosts kept in memory.
const MAX_STICKY_HOSTS: usize = 4_096;

/// Two-class routing tier for an outbound request (#69).
#[derive(Debug, Clone, Copy, Eq, PartialEq, Ord, PartialOrd, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProxyClass {
    Direct,
    StickyResidential,
}

impl ProxyClass {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Direct => "direct",
            Self::StickyResidential => "sticky_residential",
        }
    }
}

/// Credential-free snapshot of an active domain sticky binding.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct StickyBindingInfo {
    pub host: String,
    pub egress: String,
    pub reason: String,
    pub expires_in_s: u64,
}

#[derive(Debug, Clone)]
struct StickyBinding {
    proxy_index: usize,
    reason: String,
    expires_at: Instant,
}

/// Thread-safe, credential-redacting domain-level sticky proxy router.
#[derive(Debug)]
pub struct StickyProxyRouter {
    proxies: Vec<String>,
    ttl: Duration,
    bindings: Mutex<HashMap<String, StickyBinding>>,
}

impl StickyProxyRouter {
    /// Construct a router from a list of residential/ISP proxy URLs.
    /// Empty entries are dropped. When the list is empty, every host resolves
    /// to [`ProxyClass::Direct`].
    pub fn new(proxies: Vec<String>, ttl: Duration) -> Self {
        let cleaned: Vec<String> = proxies
            .into_iter()
            .map(|p| p.trim().to_owned())
            .filter(|p| !p.is_empty())
            .collect();
        Self {
            proxies: cleaned,
            ttl: ttl.max(Duration::from_secs(1)),
            bindings: Mutex::new(HashMap::new()),
        }
    }

    /// Construct a router reading [`STICKY_PROXIES_ENV`] (`RUSTSCRAPLING_STICKY_PROXIES`).
    pub fn from_env() -> Self {
        let proxies = std::env::var(STICKY_PROXIES_ENV)
            .ok()
            .map(|raw| raw.split(',').map(str::to_owned).collect())
            .unwrap_or_default();
        Self::new(proxies, DEFAULT_STICKY_TTL)
    }

    pub fn is_configured(&self) -> bool {
        !self.proxies.is_empty()
    }

    pub fn proxy_count(&self) -> usize {
        self.proxies.len()
    }

    /// Resolve the active proxy class and URL for `host`.
    ///
    /// Returns `(ProxyClass::Direct, None)` unless `host` was escalated via
    /// [`Self::escalate_host`] and its TTL has not yet expired.
    pub fn resolve_for_host(&self, host: &str) -> (ProxyClass, Option<String>) {
        self.resolve_for_host_at(host, Instant::now())
    }

    pub(crate) fn resolve_for_host_at(
        &self,
        host: &str,
        now: Instant,
    ) -> (ProxyClass, Option<String>) {
        if self.proxies.is_empty() {
            return (ProxyClass::Direct, None);
        }
        let key = canonical_host(host);
        let Ok(mut guard) = self.bindings.lock() else {
            return (ProxyClass::Direct, None);
        };
        if let Some(binding) = guard.get(&key) {
            if now < binding.expires_at {
                if let Some(url) = self.proxies.get(binding.proxy_index) {
                    return (ProxyClass::StickyResidential, Some(url.clone()));
                }
            } else {
                guard.remove(&key);
            }
        }
        (ProxyClass::Direct, None)
    }

    /// Escalate `host` onto a sticky residential proxy after a WAF refusal or
    /// clearance mint. If `host` already has a live binding, refreshes its TTL
    /// and returns the **same** proxy URL to preserve `cf_clearance` IP affinity.
    pub fn escalate_host(&self, host: &str, reason: impl Into<String>) -> Option<String> {
        self.escalate_host_at(host, reason, Instant::now())
    }

    pub(crate) fn escalate_host_at(
        &self,
        host: &str,
        reason: impl Into<String>,
        now: Instant,
    ) -> Option<String> {
        if self.proxies.is_empty() {
            return None;
        }
        let key = canonical_host(host);
        let reason = reason.into();
        let Ok(mut guard) = self.bindings.lock() else {
            return None;
        };
        if let Some(existing) = guard.get_mut(&key) {
            if now < existing.expires_at {
                existing.expires_at = now + self.ttl;
                existing.reason = reason;
                return self.proxies.get(existing.proxy_index).cloned();
            }
        }
        if guard.len() >= MAX_STICKY_HOSTS {
            guard.retain(|_, b| now < b.expires_at);
            if guard.len() >= MAX_STICKY_HOSTS {
                if let Some(oldest_key) = guard
                    .iter()
                    .min_by_key(|(_, b)| b.expires_at)
                    .map(|(k, _)| k.clone())
                {
                    guard.remove(&oldest_key);
                }
            }
        }
        let idx = stable_host_index(&key, self.proxies.len());
        guard.insert(
            key,
            StickyBinding {
                proxy_index: idx,
                reason,
                expires_at: now + self.ttl,
            },
        );
        self.proxies.get(idx).cloned()
    }

    /// Rotate `host` to the next residential proxy when its current pinned
    /// egress is refused even after a fresh clearance.
    pub fn rotate_host(&self, host: &str, reason: impl Into<String>) -> Option<String> {
        if self.proxies.is_empty() {
            return None;
        }
        let key = canonical_host(host);
        let now = Instant::now();
        let Ok(mut guard) = self.bindings.lock() else {
            return None;
        };
        let next_idx = match guard.get(&key) {
            Some(prev) => (prev.proxy_index + 1) % self.proxies.len(),
            None => stable_host_index(&key, self.proxies.len()),
        };
        guard.insert(
            key,
            StickyBinding {
                proxy_index: next_idx,
                reason: reason.into(),
                expires_at: now + self.ttl,
            },
        );
        self.proxies.get(next_idx).cloned()
    }

    /// Remove a domain's sticky binding so subsequent requests return to `Direct`.
    pub fn clear_host(&self, host: &str) {
        if let Ok(mut guard) = self.bindings.lock() {
            guard.remove(&canonical_host(host));
        }
    }

    /// Snapshot active bindings with proxy credentials stripped via [`normalize_egress`].
    pub fn active_bindings_redacted(&self) -> Vec<StickyBindingInfo> {
        let now = Instant::now();
        let Ok(guard) = self.bindings.lock() else {
            return Vec::new();
        };
        let mut out: Vec<StickyBindingInfo> = guard
            .iter()
            .filter_map(|(host, b)| {
                if now >= b.expires_at {
                    return None;
                }
                let raw = self.proxies.get(b.proxy_index)?;
                Some(StickyBindingInfo {
                    host: host.clone(),
                    egress: normalize_egress(Some(raw)),
                    reason: b.reason.clone(),
                    expires_in_s: b.expires_at.saturating_duration_since(now).as_secs(),
                })
            })
            .collect();
        out.sort_by(|a, b| a.host.cmp(&b.host));
        out
    }
}

fn canonical_host(host: &str) -> String {
    host.trim().trim_end_matches('.').to_ascii_lowercase()
}

fn stable_host_index(host: &str, len: usize) -> usize {
    let mut hash: u64 = 0xcbf29ce484222325;
    for b in host.bytes() {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    (hash as usize) % len.max(1)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normal_hosts_stay_direct_until_escalated_then_stick_to_same_egress() {
        let router = StickyProxyRouter::new(
            vec![
                "http://user:secret@res1.proxy.example:8000".into(),
                "http://user:secret@res2.proxy.example:8000".into(),
            ],
            Duration::from_secs(600),
        );
        assert_eq!(
            router.resolve_for_host("example.com"),
            (ProxyClass::Direct, None)
        );
        let first = router
            .escalate_host("Example.COM.", "cloudflare_403")
            .expect("pinned proxy");
        // Repeated escalation and resolution return the exact same proxy URL.
        assert_eq!(
            router.resolve_for_host("example.com"),
            (ProxyClass::StickyResidential, Some(first.clone()))
        );
        assert_eq!(
            router.escalate_host("example.com", "clearance_mint"),
            Some(first.clone())
        );
        // Unrelated host remains direct.
        assert_eq!(
            router.resolve_for_host("docs.rs"),
            (ProxyClass::Direct, None)
        );

        // Redacted diagnostics must never leak credentials.
        let info = router.active_bindings_redacted();
        assert_eq!(info.len(), 1);
        assert!(!info[0].egress.contains("secret"));
        assert!(!info[0].egress.contains("user"));

        // Rotation advances to the other residential proxy.
        let rotated = router.rotate_host("example.com", "refused").unwrap();
        assert_ne!(rotated, first);

        // Clearing returns to Direct.
        router.clear_host("example.com");
        assert_eq!(
            router.resolve_for_host("example.com"),
            (ProxyClass::Direct, None)
        );
    }

    #[test]
    fn sticky_binding_expires_after_ttl() {
        let router = StickyProxyRouter::new(
            vec!["http://res1.proxy.example:8000".into()],
            Duration::from_secs(10),
        );
        let t0 = Instant::now();
        assert!(router.escalate_host_at("target.test", "waf", t0).is_some());
        assert_eq!(
            router
                .resolve_for_host_at("target.test", t0 + Duration::from_secs(5))
                .0,
            ProxyClass::StickyResidential
        );
        assert_eq!(
            router.resolve_for_host_at("target.test", t0 + Duration::from_secs(11)),
            (ProxyClass::Direct, None)
        );
    }
}
