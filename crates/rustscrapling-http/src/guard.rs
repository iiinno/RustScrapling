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
pub(crate) fn normalize_host(host: &str) -> String {
    host.trim_start_matches('[')
        .trim_end_matches(']')
        .trim_end_matches('.')
        .to_ascii_lowercase()
}

/// Checked addresses of one client, shared with the connection machinery.
///
/// Entries only ever contain addresses that passed the destination check, so
/// reusing one is never weaker than re-resolving the name.
#[derive(Clone, Default)]
pub(crate) struct DestinationPins {
    pins: Arc<RwLock<HashMap<String, Arc<Vec<SocketAddr>>>>>,
}

impl DestinationPins {
    /// Record the addresses `host` was checked as. Ports are cleared because
    /// the request's URI decides the port (`resolve` overrides them).
    pub(crate) fn pin(&self, host: &str, addresses: &[SocketAddr]) {
        let mut addresses = addresses.to_vec();
        for address in &mut addresses {
            address.set_port(0);
        }
        if let Ok(mut pins) = self.pins.write() {
            pins.insert(normalize_host(host), Arc::new(addresses));
        }
    }

    pub(crate) fn pinned(&self, host: &str) -> Option<Arc<Vec<SocketAddr>>> {
        self.pins.read().ok()?.get(&normalize_host(host)).cloned()
    }

    /// The checked addresses of `host`, without ports.
    pub(crate) fn pinned_ips(&self, host: &str) -> Option<Vec<IpAddr>> {
        self.pinned(host)
            .map(|addresses| addresses.iter().map(SocketAddr::ip).collect())
    }
}

impl wreq::dns::Resolve for DestinationPins {
    fn resolve(&self, name: wreq::dns::Name) -> wreq::dns::Resolving {
        if let Some(pinned) = self.pinned(name.as_str()) {
            let addresses: wreq::dns::Addrs = Box::new(pinned.as_ref().clone().into_iter());
            return Box::pin(std::future::ready(Ok(addresses)));
        }
        // No checked address for this name: resolve it now. Callers that
        // require a guard always pin first, so this path only serves names
        // the policy does not cover (proxies) and unchecked clients.
        type BoxError = Box<dyn std::error::Error + Send + Sync>;
        let host = name.as_str().to_owned();
        Box::pin(async move {
            let addresses: Vec<SocketAddr> = tokio::net::lookup_host((host.as_str(), 0u16))
                .await
                .map_err(|error| Box::new(error) as BoxError)?
                .collect();
            let addresses: wreq::dns::Addrs = Box::new(addresses.into_iter());
            Ok(addresses)
        })
    }
}
