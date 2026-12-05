//! Optional HTTP/3 first attempt, implemented over verified QUIC/TLS.
//! Proxy endpoints are intentionally never bypassed to send direct UDP traffic.

use super::{ErrorKind, HttpError, HttpOptions, HttpResponse};
use bytes::{Buf, Bytes};
use std::net::SocketAddr;
use std::sync::{Arc, OnceLock};
use std::time::Instant;
use url::Url;
use wreq::header::HeaderMap;
use wreq::Method;

pub(super) fn can_attempt(options: &HttpOptions, url: &Url) -> bool {
    if url.scheme() != "https" {
        return false;
    }
    if options.direct {
        return true;
    }
    if options.proxy.is_some()
        || options.proxy_rotator.is_some()
        || options.proxies.contains_key("https")
    {
        return false;
    }
    // The QUIC implementation does not tunnel through HTTP/SOCKS proxies.
    // Preserve the environment's proxy policy by letting wreq handle those.
    !["HTTPS_PROXY", "https_proxy", "ALL_PROXY", "all_proxy"]
        .into_iter()
        .any(|key| std::env::var_os(key).is_some())
}

fn native_roots() -> &'static rustls::RootCertStore {
    static NATIVE_ROOTS: OnceLock<rustls::RootCertStore> = OnceLock::new();
    NATIVE_ROOTS.get_or_init(|| {
        let mut roots = rustls::RootCertStore::empty();
        let native = rustls_native_certs::load_native_certs();
        for cert in native.certs {
            let _ = roots.add(cert);
        }
        roots
    })
}

fn build_client_config(roots: rustls::RootCertStore) -> Result<quinn::ClientConfig, HttpError> {
    // Both ring and aws-lc can be enabled transitively by the HTTP and QUIC
    // stacks. Never rely on rustls' process-global CryptoProvider inference.
    let mut tls = rustls::ClientConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .map_err(|_| HttpError::new(ErrorKind::Tls, "HTTP/3 TLS protocol configuration failed"))?
    .with_root_certificates(roots)
    .with_no_client_auth();
    tls.alpn_protocols = vec![b"h3".to_vec()];
    let tls = quinn::crypto::rustls::QuicClientConfig::try_from(tls)
        .map_err(|_| HttpError::new(ErrorKind::Tls, "invalid QUIC TLS configuration"))?;
    Ok(quinn::ClientConfig::new(Arc::new(tls)))
}

fn client_config(options: &HttpOptions) -> Result<quinn::ClientConfig, HttpError> {
    let env_bundle = std::env::var_os("SSL_CERT_FILE").map(std::path::PathBuf::from);
    let custom_file = options.ca_bundle.as_ref().or(env_bundle.as_ref());
    if let Some(path) = custom_file {
        let mut roots = native_roots().clone();
        let bytes = std::fs::read(path)
            .map_err(|_| HttpError::new(ErrorKind::Tls, "could not read CA bundle"))?;
        let mut found = false;
        for cert in <rustls::pki_types::CertificateDer<'static> as rustls::pki_types::pem::PemObject>::pem_slice_iter(&bytes) {
            let cert = cert.map_err(|_| HttpError::new(ErrorKind::Tls, "invalid CA bundle"))?;
            roots
                .add(cert)
                .map_err(|_| HttpError::new(ErrorKind::Tls, "invalid CA certificate"))?;
            found = true;
        }
        if !found {
            return Err(HttpError::new(
                ErrorKind::Tls,
                "CA bundle contains no certificates",
            ));
        }
        if roots.is_empty() {
            return Err(HttpError::new(
                ErrorKind::Tls,
                "no trusted CA certificates available",
            ));
        }
        return build_client_config(roots);
    }

    static DEFAULT_CONFIG: OnceLock<Result<quinn::ClientConfig, String>> = OnceLock::new();
    let cached = DEFAULT_CONFIG.get_or_init(|| {
        let roots = native_roots().clone();
        if roots.is_empty() {
            return Err("no trusted CA certificates available".to_owned());
        }
        build_client_config(roots).map_err(|e| e.message)
    });
    match cached {
        Ok(cfg) => Ok(cfg.clone()),
        Err(msg) => Err(HttpError::new(ErrorKind::Tls, msg.clone())),
    }
}

/// The URL host without IPv6 brackets, trailing dot or case.
///
/// `Url::host_str` keeps the brackets of an IPv6 literal (`[::1]`), which
/// neither `lookup_host` nor the QUIC server name accepts (D-024).
pub(super) fn request_host(url: &Url) -> Result<String, HttpError> {
    let host = url
        .host_str()
        .ok_or_else(|| HttpError::new(ErrorKind::InvalidRequest, "URL has no host"))?;
    Ok(super::guard::normalize_host(host))
}

pub(super) async fn fetch(
    options: &HttpOptions,
    method: &Method,
    url: &Url,
    headers: &HeaderMap,
    body: Option<&[u8]>,
    pinned: Option<&[std::net::IpAddr]>,
    trace: Option<&super::metrics::Tracer>,
) -> Result<HttpResponse, HttpError> {
    let started = Instant::now();
    let host = request_host(url)?;
    let port = url
        .port_or_known_default()
        .ok_or_else(|| HttpError::new(ErrorKind::InvalidRequest, "URL has no port"))?;
    // Dial the addresses the destination guard checked when it pinned them
    // (D-023); a second resolution here would reopen DNS rebinding. A literal
    // host is still resolved, which yields that literal.
    let dns_started = Instant::now();
    let addrs: Vec<SocketAddr> = match pinned {
        Some(addresses) => {
            if let Some(trace) = trace {
                let took = Instant::now().saturating_duration_since(dns_started);
                trace.resolved(&host, took, true, addresses.len());
            }
            addresses
                .iter()
                .map(|address| SocketAddr::new(*address, port))
                .collect()
        }
        None => {
            let addrs: Vec<SocketAddr> = tokio::net::lookup_host((host.as_str(), port))
                .await
                .map_err(|_| HttpError::new(ErrorKind::Dns, "HTTP/3 DNS lookup failed"))?
                .collect();
            if let Some(trace) = trace {
                trace.resolved(&host, dns_started.elapsed(), false, addrs.len());
            }
            addrs
        }
    };
    let addr = addrs
        .iter()
        .find(|addr| addr.is_ipv4())
        .or_else(|| addrs.first())
        .ok_or_else(|| HttpError::new(ErrorKind::Dns, "HTTP/3 DNS lookup returned no addresses"))?;

    let client_config = client_config(options)?;
    let bind: SocketAddr = if addr.is_ipv4() {
        "0.0.0.0:0"
    } else {
        "[::]:0"
    }
    .parse()
    .expect("valid bind address");
    let mut endpoint = quinn::Endpoint::client(bind)
        .map_err(|_| HttpError::new(ErrorKind::Transport, "could not bind UDP socket"))?;
    endpoint.set_default_client_config(client_config);
    let connect_started = Instant::now();
    let conn = endpoint
        .connect(*addr, host.as_str())
        .map_err(|_| HttpError::new(ErrorKind::Transport, "HTTP/3 connection setup failed"))?
        .await
        .map_err(|_| HttpError::new(ErrorKind::Transport, "HTTP/3 handshake failed"))?;
    let connect_ms = connect_started.elapsed().as_secs_f64() * 1000.0;

    let (mut driver, mut sender) = h3::client::new(h3_quinn::Connection::new(conn.clone()))
        .await
        .map_err(|_| HttpError::new(ErrorKind::Transport, "HTTP/3 negotiation failed"))?;
    let driver = tokio::spawn(async move {
        std::future::poll_fn(|cx| driver.poll_close(cx)).await;
    });

    let mut sent_at = None;
    let mut headers_at = None;
    let result = async {
        let mut builder = http::Request::builder()
            .method(method.clone())
            .uri(url.as_str());
        for (name, value) in headers {
            builder = builder.header(name, value);
        }
        let request = builder.body(()).map_err(|_| {
            HttpError::new(ErrorKind::InvalidRequest, "invalid HTTP/3 request headers")
        })?;
        let mut stream = sender
            .send_request(request)
            .await
            .map_err(|_| HttpError::new(ErrorKind::Transport, "HTTP/3 request failed"))?;
        sent_at = Some(Instant::now());
        if let Some(body) = body {
            stream
                .send_data(Bytes::copy_from_slice(body))
                .await
                .map_err(|_| HttpError::new(ErrorKind::Transport, "HTTP/3 request body failed"))?;
        }
        stream
            .finish()
            .await
            .map_err(|_| HttpError::new(ErrorKind::Transport, "HTTP/3 request finish failed"))?;
        let response = stream
            .recv_response()
            .await
            .map_err(|_| HttpError::new(ErrorKind::Transport, "HTTP/3 response failed"))?;
        headers_at = Some(Instant::now());
        let status = response.status().as_u16();
        let mut response_headers = Vec::with_capacity(response.headers().len());
        for (name, value) in response.headers() {
            response_headers.push((
                name.as_str().to_owned(),
                super::header_value_to_string(value),
            ));
        }
        response_headers.sort_unstable();
        let content_length = response
            .headers()
            .get(http::header::CONTENT_LENGTH)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.parse::<u64>().ok());
        if content_length.is_some_and(|v| v > options.max_body_bytes as u64) {
            return Err(HttpError::new(
                ErrorKind::BodyTooLarge,
                "HTTP/3 response exceeds body limit",
            ));
        }
        let mut received = Vec::with_capacity(
            content_length
                .unwrap_or(0)
                .min(options.max_body_bytes as u64)
                .min(1024 * 1024) as usize,
        );
        while let Some(mut chunk) = stream
            .recv_data()
            .await
            .map_err(|_| HttpError::new(ErrorKind::Transport, "HTTP/3 response body failed"))?
        {
            let len = chunk.remaining();
            if len > options.max_body_bytes.saturating_sub(received.len()) {
                return Err(HttpError::new(
                    ErrorKind::BodyTooLarge,
                    "HTTP/3 response exceeded body limit",
                ));
            }
            received.extend_from_slice(&chunk.copy_to_bytes(len));
        }
        Ok(HttpResponse {
            status,
            final_url: url.to_string(),
            headers: response_headers,
            body: received,
            http_version: "HTTP/3".into(),
            attempts: 1,
            http3_attempted: true,
            ip_family: Some(super::IpFamily::from_ip(addr.ip())),
            ip_family_failed_over: false,
        })
    }
    .await;
    driver.abort();
    conn.close(0u32.into(), b"completed");
    if let Some(trace) = trace {
        let finished = Instant::now();
        let ((status, error, bytes), headers_at) = match &result {
            Ok(response) => (
                (Some(response.status), None, response.body.len()),
                headers_at.unwrap_or(finished),
            ),
            Err(error) => ((None, Some(error.kind.as_str()), 0), finished),
        };
        trace.request(super::metrics::Attempt {
            method: method.as_str(),
            url,
            started,
            sent: sent_at.unwrap_or(started),
            headers_at,
            finished,
            status,
            error,
            http_version: "HTTP/3",
            attempts: 1,
            bytes,
            remote: Some(*addr),
            local: None,
            sent_headers: None,
            probe: None,
            connect_ms: Some(connect_ms),
        });
    }
    result
}

#[cfg(test)]
mod tests {
    use super::request_host;

    /// D-024: an IPv6 literal reaches `lookup_host` and the QUIC server name
    /// without brackets, so `https://[::1]/` can complete a handshake.
    #[test]
    fn ipv6_brackets_are_stripped_for_dialling_and_the_server_name() {
        let url = url::Url::parse("https://[::1]:8443/h3").unwrap();
        assert_eq!(request_host(&url).unwrap(), "::1");
        let url = url::Url::parse("https://example.invalid/h3").unwrap();
        assert_eq!(request_host(&url).unwrap(), "example.invalid");
        let url = url::Url::parse("https://[2001:db8::1]:443/").unwrap();
        assert_eq!(request_host(&url).unwrap(), "2001:db8::1");
    }
}
