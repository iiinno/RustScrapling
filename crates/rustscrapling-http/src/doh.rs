//! DNS-over-HTTPS resolver (RFC 8484) for the HTTP client.
//!
//! The destination guard in [`crate::guard`] resolves a name once, checks the
//! addresses and pins them for the connection. Its resolver is pluggable so a
//! test can reproduce DNS rebinding; this module is the production resolver
//! for `HttpOptions::dns_over_https`.
//!
//! It sends A and AAAA questions to one HTTPS endpoint with the
//! `application/dns-message` wire format and never falls back to the system
//! resolver: a failed or malformed DoH answer is a typed [`ErrorKind::Dns`]
//! error, because silently falling back is exactly the DNS leak the option is
//! meant to prevent. The endpoint's own host is bootstrapped through the
//! system resolver, once per client build, as browsers do.
//!
//! Answers are cached for the lifetime of the resolver (and therefore of the
//! client built from it); record TTLs are not applied, matching the pin table
//! that already keeps checked addresses for the client's lifetime.

use std::collections::{HashMap, HashSet};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::{Arc, RwLock};
use std::time::Duration;

use futures_util::StreamExt;
use url::Url;
use wreq::redirect::Policy;
use wreq::Client;

use crate::guard::{self, DestinationResolver, Resolving};
use crate::{ErrorKind, HttpError};

/// RFC 8484 media type.
const DNS_MESSAGE: &str = "application/dns-message";
const MAX_RESPONSE_BYTES: u64 = 64 * 1024;

/// Resolves names through one DNS-over-HTTPS endpoint.
#[derive(Clone)]
pub struct DohResolver {
    endpoint: Url,
    client: Client,
    cache: Arc<RwLock<HashMap<String, Arc<[IpAddr]>>>>,
}

impl DohResolver {
    /// `endpoint` must be `https`; plain `http` is accepted only for loopback
    /// endpoints, which is how a deterministic local test server is reached.
    pub fn new(endpoint: &str) -> Result<Self, HttpError> {
        Self::with_timeouts(endpoint, Duration::from_secs(10), Duration::from_secs(10))
    }

    pub fn with_timeouts(
        endpoint: &str,
        connect_timeout: Duration,
        timeout: Duration,
    ) -> Result<Self, HttpError> {
        let endpoint = Url::parse(endpoint)
            .map_err(|_| HttpError::new(ErrorKind::InvalidRequest, "invalid DoH endpoint URL"))?;
        let host = endpoint
            .host_str()
            .ok_or_else(|| HttpError::new(ErrorKind::InvalidRequest, "DoH endpoint has no host"))?;
        if !endpoint.username().is_empty() || endpoint.password().is_some() {
            return Err(HttpError::new(
                ErrorKind::InvalidRequest,
                "the DoH endpoint must not contain credentials",
            ));
        }
        let loopback = guard::normalize_host(host)
            .parse::<IpAddr>()
            .is_ok_and(|address| address.is_loopback())
            || guard::normalize_host(host) == "localhost";
        if endpoint.scheme() != "https" && !(endpoint.scheme() == "http" && loopback) {
            return Err(HttpError::new(
                ErrorKind::InvalidRequest,
                "the DoH endpoint must use https (plain http is only accepted on loopback)",
            ));
        }
        // The query is dialled directly: routing it through an HTTP proxy
        // would let the proxy answer it, and the point of DoH is that only the
        // HTTPS endpoint sees the name. The endpoint's host is still
        // bootstrapped by the system resolver.
        let mut builder = Client::builder()
            .timeout(timeout)
            .connect_timeout(connect_timeout)
            .redirect(Policy::none())
            .no_proxy();
        if let Some(store) = crate::trust::default_store()? {
            builder = builder.tls_cert_store(store);
        }
        let client = builder
            .build()
            .map_err(|error| HttpError::new(ErrorKind::Dns, format!("DoH client: {error}")))?;
        Ok(Self {
            endpoint,
            client,
            cache: Arc::default(),
        })
    }

    /// The endpoint URL, without query or fragment, for diagnostics.
    pub fn endpoint(&self) -> &str {
        self.endpoint.as_str()
    }

    fn cached(&self, host: &str) -> Option<Arc<[IpAddr]>> {
        self.cache
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(host)
            .cloned()
    }

    fn remember(&self, host: &str, addresses: Vec<IpAddr>) -> Arc<[IpAddr]> {
        let shared: Arc<[IpAddr]> = Arc::from(addresses);
        self.cache
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(host.to_owned(), Arc::clone(&shared));
        shared
    }

    async fn query(&self, name: &str, record_type: u16) -> Result<Vec<IpAddr>, HttpError> {
        let query = encode_query(name, record_type)?;
        let response = self
            .client
            .post(self.endpoint.as_str())
            .header("content-type", DNS_MESSAGE)
            .header("accept", DNS_MESSAGE)
            .body(query)
            .send()
            .await
            .map_err(|error| {
                HttpError::new(
                    ErrorKind::Dns,
                    format!("DNS-over-HTTPS query failed: {error}"),
                )
            })?;
        if response.status() != 200 {
            return Err(HttpError::new(
                ErrorKind::Dns,
                format!(
                    "DNS-over-HTTPS endpoint answered HTTP {}",
                    response.status()
                ),
            ));
        }
        if response
            .content_length()
            .is_some_and(|len| len > MAX_RESPONSE_BYTES)
        {
            return Err(HttpError::new(
                ErrorKind::Dns,
                "DNS-over-HTTPS response is too large",
            ));
        }
        let max_bytes = MAX_RESPONSE_BYTES as usize;
        let mut body = Vec::with_capacity(
            response
                .content_length()
                .unwrap_or(0)
                .min(MAX_RESPONSE_BYTES) as usize,
        );
        let mut stream = response.bytes_stream();
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_err(|error| {
                HttpError::new(
                    ErrorKind::Dns,
                    format!("DNS-over-HTTPS response failed: {error}"),
                )
            })?;
            if chunk.len() > max_bytes.saturating_sub(body.len()) {
                return Err(HttpError::new(
                    ErrorKind::Dns,
                    "DNS-over-HTTPS response is too large",
                ));
            }
            body.extend_from_slice(&chunk);
        }
        parse_response(&body[..], name, record_type)
    }
}

impl DestinationResolver for DohResolver {
    fn resolve(&self, host: &str, port: u16) -> Resolving {
        let host = guard::normalize_host(host);
        let resolver = self.clone();
        Box::pin(async move {
            if let Ok(address) = host.parse::<IpAddr>() {
                return Ok(vec![SocketAddr::new(address, port)]);
            }
            let addresses = match resolver.cached(&host) {
                Some(addresses) => addresses,
                None => {
                    // A and AAAA are independent questions. One empty answer
                    // is fine (many names have no AAAA), but a transport or
                    // protocol failure on both is an error, never a reason to
                    // ask the system resolver.
                    let (v4, v6) =
                        tokio::join!(resolver.query(&host, 1), resolver.query(&host, 28));
                    let mut addresses = Vec::new();
                    match (v4, v6) {
                        (Ok(v4), Ok(v6)) => {
                            addresses.extend(v4);
                            addresses.extend(v6);
                        }
                        (Ok(v4), Err(error)) => {
                            if v4.is_empty() {
                                return Err(error);
                            }
                            addresses.extend(v4);
                        }
                        (Err(error), Ok(v6)) => {
                            if v6.is_empty() {
                                return Err(error);
                            }
                            addresses.extend(v6);
                        }
                        (Err(error), Err(_)) => return Err(error),
                    }
                    if addresses.is_empty() {
                        return Err(HttpError::new(
                            ErrorKind::Dns,
                            format!("DNS-over-HTTPS returned no addresses for {host}"),
                        ));
                    }
                    resolver.remember(&host, addresses)
                }
            };
            Ok(addresses
                .iter()
                .map(|&address| SocketAddr::new(address, port))
                .collect())
        })
    }
}

/// One A or AAAA question with recursion desired, sent over HTTPS.
pub(crate) fn encode_query(name: &str, record_type: u16) -> Result<Vec<u8>, HttpError> {
    let name = name.trim_end_matches('.');
    if name.is_empty() || name.len() > 253 {
        return Err(HttpError::new(ErrorKind::Dns, "invalid DNS name"));
    }
    let mut query = Vec::with_capacity(32 + name.len());
    query.extend_from_slice(&0u16.to_be_bytes()); // id: TLS authenticates the answer
    query.extend_from_slice(&0x0100u16.to_be_bytes()); // recursion desired
    query.extend_from_slice(&1u16.to_be_bytes()); // one question
    query.extend_from_slice(&0u16.to_be_bytes()); // answers
    query.extend_from_slice(&0u16.to_be_bytes()); // authority
    query.extend_from_slice(&0u16.to_be_bytes()); // additional
    for label in name.split('.') {
        if label.is_empty() || label.len() > 63 {
            return Err(HttpError::new(ErrorKind::Dns, "invalid DNS label"));
        }
        query.push(label.len() as u8);
        query.extend_from_slice(label.as_bytes());
    }
    query.push(0);
    query.extend_from_slice(&record_type.to_be_bytes());
    query.extend_from_slice(&1u16.to_be_bytes()); // class IN
    Ok(query)
}

/// An answer record of interest. Host names are lower case and have no
/// trailing dot.
#[derive(Debug, PartialEq, Eq)]
enum Record {
    Address { owner: String, address: IpAddr },
    Cname { owner: String, target: String },
}

pub(crate) fn parse_response(
    message: &[u8],
    query_name: &str,
    record_type: u16,
) -> Result<Vec<IpAddr>, HttpError> {
    if message.len() < 12 {
        return Err(HttpError::new(
            ErrorKind::Dns,
            "short DNS-over-HTTPS answer",
        ));
    }
    let flags = u16::from_be_bytes([message[2], message[3]]);
    match flags & 0x000f {
        0 => {}
        3 => {
            return Err(HttpError::new(
                ErrorKind::Dns,
                format!(
                    "DNS name does not exist: {}",
                    query_name.trim_end_matches('.')
                ),
            ))
        }
        code => {
            return Err(HttpError::new(
                ErrorKind::Dns,
                format!("DNS-over-HTTPS answer code {code}"),
            ))
        }
    }
    let questions = u16::from_be_bytes([message[4], message[5]]) as usize;
    let answers = u16::from_be_bytes([message[6], message[7]]) as usize;
    let mut position = 12;
    for _ in 0..questions {
        let (_, next) = read_name(message, position)?;
        if next + 4 > message.len() {
            return Err(HttpError::new(ErrorKind::Dns, "truncated DNS question"));
        }
        position = next + 4;
    }
    let mut records = Vec::new();
    for _ in 0..answers {
        let (owner, next) = read_name(message, position)?;
        if next + 10 > message.len() {
            return Err(HttpError::new(ErrorKind::Dns, "truncated DNS answer"));
        }
        let kind = u16::from_be_bytes([message[next], message[next + 1]]);
        let length = u16::from_be_bytes([message[next + 8], message[next + 9]]) as usize;
        let start = next + 10;
        if start + length > message.len() {
            return Err(HttpError::new(ErrorKind::Dns, "truncated DNS record"));
        }
        match (kind, length) {
            (1, 4) => records.push(Record::Address {
                owner,
                address: IpAddr::V4(Ipv4Addr::new(
                    message[start],
                    message[start + 1],
                    message[start + 2],
                    message[start + 3],
                )),
            }),
            (28, 16) => {
                let mut octets = [0u8; 16];
                octets.copy_from_slice(&message[start..start + 16]);
                records.push(Record::Address {
                    owner,
                    address: IpAddr::V6(Ipv6Addr::from(octets)),
                });
            }
            (5, _) => {
                let (target, _) = read_name(message, start)?;
                records.push(Record::Cname { owner, target });
            }
            _ => {}
        }
        position = start + length;
    }
    // Follow the CNAME chain inside this answer before selecting addresses.
    // Fast path: most DNS responses contain no CNAME records, avoiding HashSet allocation.
    let query_norm = normalize_name(query_name);
    let has_cname = records
        .iter()
        .any(|record| matches!(record, Record::Cname { .. }));
    let mut addresses: Vec<IpAddr> = if !has_cname {
        records
            .into_iter()
            .filter_map(|record| match record {
                Record::Address { owner, address } if owner == query_norm => Some(address),
                _ => None,
            })
            .collect()
    } else {
        let mut names: HashSet<String> = HashSet::from([query_norm]);
        loop {
            let mut grown = false;
            for record in &records {
                if let Record::Cname { owner, target } = record {
                    if names.contains(owner) && names.insert(target.clone()) {
                        grown = true;
                    }
                }
            }
            if !grown {
                break;
            }
        }
        records
            .into_iter()
            .filter_map(|record| match record {
                Record::Address { owner, address } if names.contains(&owner) => Some(address),
                _ => None,
            })
            .collect()
    };
    if record_type == 1 {
        addresses.retain(IpAddr::is_ipv4);
    } else if record_type == 28 {
        addresses.retain(IpAddr::is_ipv6);
    } else {
        return Err(HttpError::new(
            ErrorKind::Dns,
            "only A and AAAA records are supported",
        ));
    }
    Ok(addresses)
}

fn normalize_name(name: &str) -> String {
    name.trim_end_matches('.').to_ascii_lowercase()
}

/// Read a possibly compressed name. Returns the name and the position just
/// after it in the record being parsed (not after a jump target).
fn read_name(message: &[u8], start: usize) -> Result<(String, usize), HttpError> {
    let mut out = String::with_capacity(32);
    let mut position = start;
    let mut end = None;
    let mut jumps = 0;
    loop {
        let length = *message
            .get(position)
            .ok_or_else(|| HttpError::new(ErrorKind::Dns, "truncated DNS name"))?
            as usize;
        if length & 0xc0 == 0xc0 {
            let low = *message
                .get(position + 1)
                .ok_or_else(|| HttpError::new(ErrorKind::Dns, "truncated DNS pointer"))?
                as usize;
            if end.is_none() {
                end = Some(position + 2);
            }
            position = ((length & 0x3f) << 8) | low;
            jumps += 1;
            if jumps > 128 {
                return Err(HttpError::new(ErrorKind::Dns, "DNS name pointer loop"));
            }
        } else if length == 0 {
            position += 1;
            if end.is_none() {
                end = Some(position);
            }
            break;
        } else if length <= 63 {
            let label = message
                .get(position + 1..position + 1 + length)
                .ok_or_else(|| HttpError::new(ErrorKind::Dns, "truncated DNS label"))?;
            if !out.is_empty() {
                out.push('.');
            }
            match std::str::from_utf8(label) {
                Ok(text) => {
                    for ch in text.chars() {
                        out.push(ch.to_ascii_lowercase());
                    }
                }
                Err(_) => {
                    let lossy = String::from_utf8_lossy(label);
                    for ch in lossy.chars() {
                        out.push(ch.to_ascii_lowercase());
                    }
                }
            }
            position += 1 + length;
        } else {
            return Err(HttpError::new(ErrorKind::Dns, "invalid DNS label length"));
        }
    }
    Ok((out, end.unwrap_or(position)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_query_is_wire_format() {
        let query = encode_query("example.com", 1).unwrap();
        assert_eq!(&query[..2], &[0, 0]);
        assert_eq!(&query[2..4], &[1, 0]);
        assert_eq!(&query[4..6], &[0, 1]);
        assert_eq!(&query[12..], b"\x07example\x03com\x00\x00\x01\x00\x01");
    }

    #[test]
    fn a_compressed_answer_is_parsed() {
        let mut message = vec![
            0, 0, 0x81, 0x80, 0, 1, 0, 2, 0, 0, 0, 0, 7, b'e', b'x', b'a', b'm', b'p', b'l', b'e',
            3, b'c', b'o', b'm', 0, 0, 1, 0, 1,
        ];
        // Two answers, both pointing their owner at offset 12.
        message.extend_from_slice(&[0xc0, 12, 0, 1, 0, 1, 0, 0, 0, 60, 0, 4, 93, 184, 216, 34]);
        message.extend_from_slice(&[0xc0, 12, 0, 1, 0, 1, 0, 0, 0, 60, 0, 4, 1, 2, 3, 4]);
        assert_eq!(
            parse_response(&message, "example.com", 1).unwrap(),
            vec![
                IpAddr::V4(Ipv4Addr::new(93, 184, 216, 34)),
                IpAddr::V4(Ipv4Addr::new(1, 2, 3, 4))
            ]
        );
    }

    #[test]
    fn a_cname_chain_selects_the_target_address() {
        // Header, question (`www.example.com`), CNAME owner pointer to the
        // question name, uncompressed CNAME target, then an A record owned by
        // a pointer to the CNAME target.
        let mut message = vec![
            0, 0, 0x81, 0x80, 0, 1, 0, 2, 0, 0, 0, 0, 3, b'w', b'w', b'w', 7, b'e', b'x', b'a',
            b'm', b'p', b'l', b'e', 3, b'c', b'o', b'm', 0, 0, 1, 0, 1,
        ];
        assert_eq!(message.len(), 33);
        message.extend_from_slice(&[
            0xc0, 12, 0, 5, 0, 1, 0, 0, 0, 60, 0, 13, 7, b'e', b'x', b'a', b'm', b'p', b'l', b'e',
            3, b'c', b'o', b'm', 0,
        ]);
        assert_eq!(message.len(), 58);
        message.extend_from_slice(&[0xc0, 45, 0, 1, 0, 1, 0, 0, 0, 60, 0, 4, 203, 0, 113, 5]);
        assert_eq!(
            parse_response(&message, "www.example.com", 1).unwrap(),
            vec![IpAddr::V4(Ipv4Addr::new(203, 0, 113, 5))]
        );
    }

    #[test]
    fn nxdomain_is_a_typed_error() {
        let message = [0, 0, 0x81, 0x83, 0, 0, 0, 0, 0, 0, 0, 0];
        let error = parse_response(&message, "missing.test", 1).unwrap_err();
        assert_eq!(error.kind, ErrorKind::Dns);
    }

    #[test]
    fn plain_http_is_loopback_only() {
        assert!(DohResolver::new("http://127.0.0.1:8053/dns-query").is_ok());
        assert!(DohResolver::new("http://dns.example/dns-query").is_err());
        assert!(DohResolver::new("https://cloudflare-dns.com/dns-query").is_ok());
    }
}
