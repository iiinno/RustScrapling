//! Destination resolution guard (D-014, D-023).
//!
//! The internal-address policy has to answer two questions that used to be
//! answered by two different DNS lookups: "is this destination allowed?" and
//! "which address do I dial?". A name can answer differently to the second
//! lookup — that is DNS rebinding — so a name checked as public could be
//! dialled as loopback/private.
//!
//! This module closes that window. [`crate::HttpClient`] resolves a destination
//! once, applies the policy to *those* addresses and stores them in
//! [`DestinationPins`], which is the resolver every connection of the client
//! uses. The connector therefore dials exactly the addresses that passed the
//! check; it never re-resolves a checked name.
//!
//! A poisoned pin lock is recovered rather than skipped (D-024): skipping the
//! write would leave the name unpinned, and the connector would fall back to an
//! unchecked system lookup. Reads recover the same way, so an existing pin is
//! never replaced by a fresh, unchecked answer.

use std::collections::HashMap;
use std::future::Future;
use std::net::{IpAddr, SocketAddr};
use std::pin::Pin;
use std::sync::{Arc, RwLock};

use crate::{ErrorKind, HttpError};

/// Boxed future returned by [`DestinationResolver`].
pub type Resolving = Pin<Box<dyn Future<Output = Result<Vec<SocketAddr>, HttpError>> + Send>>;

/// Host-name resolution for the destination guard.
///
/// Implemented by [`SystemResolver`] in production and by test doubles that
/// answer differently on each query, which is how DNS rebinding is reproduced
/// without a DNS server.
pub trait DestinationResolver: Send + Sync {
    /// Resolve `host` for a destination port. Addresses may carry any port;
    /// the request's port always wins.
    fn resolve(&self, host: &str, port: u16) -> Resolving;
}

/// The resolver used when `HttpOptions::destination_resolver` is `None`.
#[derive(Clone, Copy, Debug, Default)]
pub struct SystemResolver;

impl DestinationResolver for SystemResolver {
    fn resolve(&self, host: &str, port: u16) -> Resolving {
        let host = host.to_owned();
        Box::pin(async move {
            let addresses: Vec<SocketAddr> = tokio::net::lookup_host((host.as_str(), port))
                .await
                .map_err(|_| HttpError::new(ErrorKind::Dns, "DNS lookup failed"))?
                .collect();
            Ok(addresses)
        })
    }
}

/// `host` without IPv6 brackets, trailing dot or uppercase.
///
/// The pin table, the destination check and the MCP allowlist all compare
/// hosts through this function, so `[::1].` and `INTERNAL.example.` address the
/// same entry as `::1` and `internal.example` (D-024).
pub(crate) fn is_normalized_host(host: &str) -> bool {
    !host.is_empty()
        && !host.starts_with('[')
        && !host.ends_with(']')
        && !host.ends_with('.')
        && host
            .bytes()
            .all(|b| !b.is_ascii_uppercase() && !b.is_ascii_whitespace())
}

pub fn normalize_host(host: &str) -> String {
    let host = host.trim().trim_end_matches('.');
    let host = host.strip_prefix('[').unwrap_or(host);
    let host = host.strip_suffix(']').unwrap_or(host);
    host.to_ascii_lowercase()
}

/// Checked addresses of one client, shared with the connection machinery.
///
/// Entries only ever contain addresses that passed the destination check, so
/// reusing one is never weaker than re-resolving the name.
#[derive(Clone)]
pub(crate) struct DestinationPins {
    pins: Arc<RwLock<HashMap<String, Arc<Vec<SocketAddr>>>>>,
    /// Resolver for names this client has not pinned yet. The system resolver
    /// by default; `HttpOptions::dns_over_https` replaces it so every lookup,
    /// not just the guarded ones, goes through the DoH endpoint.
    resolver: Arc<dyn DestinationResolver>,
    /// Optional per-request trace: a pinned name is answered without a lookup,
    /// and a name that has to be resolved is timed here (G-05 diagnosis).
    trace: Option<crate::metrics::Tracer>,
}

impl Default for DestinationPins {
    fn default() -> Self {
        Self {
            pins: Arc::default(),
            resolver: Arc::new(SystemResolver),
            trace: None,
        }
    }
}

impl DestinationPins {
    pub(crate) fn set_resolver(&mut self, resolver: Arc<dyn DestinationResolver>) {
        self.resolver = resolver;
    }

    pub(crate) fn set_tracer(&mut self, trace: crate::metrics::Tracer) {
        self.trace = Some(trace);
    }
    /// Record the addresses `host` was checked as. Ports are cleared because
    /// the request's URI decides the port (`resolve` overrides them).
    ///
    /// A poisoned lock is recovered instead of dropping the pin: a skipped
    /// write would let the connector re-resolve the name unchecked (D-024).
    pub(crate) fn pin(&self, host: &str, addresses: &[SocketAddr]) {
        let mut addresses = addresses.to_vec();
        for address in &mut addresses {
            address.set_port(0);
        }
        let key = if is_normalized_host(host) {
            host.to_owned()
        } else {
            normalize_host(host)
        };
        let mut pins = self
            .pins
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        pins.insert(key, Arc::new(addresses));
    }

    pub(crate) fn pinned(&self, host: &str) -> Option<Arc<Vec<SocketAddr>>> {
        let pins = self
            .pins
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if is_normalized_host(host) {
            pins.get(host).cloned()
        } else {
            pins.get(&normalize_host(host)).cloned()
        }
    }

    /// The checked addresses of `host`, without ports.
    pub(crate) fn pinned_ips(&self, host: &str) -> Option<Vec<IpAddr>> {
        self.pinned(host)
            .map(|addresses| addresses.iter().map(SocketAddr::ip).collect())
    }
}

struct PinnedAddrs {
    addrs: Arc<Vec<SocketAddr>>,
    idx: usize,
}

impl Iterator for PinnedAddrs {
    type Item = SocketAddr;

    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        let addr = *self.addrs.get(self.idx)?;
        self.idx += 1;
        Some(addr)
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        let rem = self.addrs.len().saturating_sub(self.idx);
        (rem, Some(rem))
    }
}

impl wreq::dns::Resolve for DestinationPins {
    fn resolve(&self, name: wreq::dns::Name) -> wreq::dns::Resolving {
        if let Some(pinned) = self.pinned(name.as_str()) {
            if let Some(trace) = &self.trace {
                trace.resolved(name.as_str(), std::time::Duration::ZERO, true, pinned.len());
            }
            let addresses: wreq::dns::Addrs = Box::new(PinnedAddrs {
                addrs: pinned,
                idx: 0,
            });
            return Box::pin(std::future::ready(Ok(addresses)));
        }
        // No checked address for this name: resolve it now through the
        // client's resolver. Callers that require a guard always pin first,
        // so this path only serves names the policy does not cover (a proxy
        // configured by the operator's environment) and unchecked clients.
        type BoxError = Box<dyn std::error::Error + Send + Sync>;
        let host = name.as_str().to_owned();
        let trace = self.trace.clone();
        let resolver = Arc::clone(&self.resolver);
        Box::pin(async move {
            let started = std::time::Instant::now();
            let addresses: Vec<SocketAddr> = resolver
                .resolve(&host, 0u16)
                .await
                .map_err(|error| Box::new(error) as BoxError)?;
            if let Some(trace) = &trace {
                trace.resolved(&host, started.elapsed(), false, addresses.len());
            }
            let addresses: wreq::dns::Addrs = Box::new(addresses.into_iter());
            Ok(addresses)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv4Addr;

    #[test]
    fn host_normalization_strips_brackets_dots_and_case() {
        assert_eq!(normalize_host("[::1]"), "::1");
        assert_eq!(normalize_host("[::1]."), "::1");
        assert_eq!(normalize_host("EXAMPLE.com."), "example.com");
        assert_eq!(normalize_host("example.com"), "example.com");
        assert_eq!(normalize_host("  example.com  "), "example.com");
    }

    /// D-024: a poisoned pin lock must not silently drop the pin, because the
    /// connector would then re-resolve the name without the destination check.
    #[tokio::test]
    async fn a_poisoned_pin_table_still_pins_and_resolves() {
        let pins = DestinationPins::default();
        assert!(!pins.pins.is_poisoned(), "the lock starts clean");
        let poisoner = pins.clone();
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
            let _guard = poisoner
                .pins
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            panic!("poison the pin table on purpose");
        }));
        assert!(pins.pins.is_poisoned(), "the test has to poison the lock");
        let address = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(93, 184, 216, 34)), 443);
        pins.pin("rebind.test", &[address]);
        assert_eq!(pins.pinned_ips("rebind.test"), Some(vec![address.ip()]));
        // The connector's resolver reads the same recovered table.
        let resolved = wreq::dns::Resolve::resolve(&pins, wreq::dns::Name::from("rebind.test"))
            .await
            .expect("the pinned name resolves");
        assert_eq!(
            resolved.map(|addr| addr.ip()).collect::<Vec<_>>(),
            vec![address.ip()]
        );
    }
}
