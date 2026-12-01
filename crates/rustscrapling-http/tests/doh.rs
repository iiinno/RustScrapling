//! DNS-over-HTTPS behaviour at the client boundary.
//!
//! A local RFC 8484 server answers A queries with 127.0.0.1 and AAAA queries
//! with an empty NOERROR answer, and a local HTTP origin receives the request.
//! The name `doh-only.test` exists only in the DoH answer, so a request that
//! reaches the origin proves the client dialled the DoH address; the same
//! request without the option fails, which is the differential this test
//! exists for. Nothing leaves the host.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use rustscrapling_http::{ErrorKind, HttpClient, HttpOptions};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

#[derive(Clone, Debug)]
struct Question {
    name: String,
    record_type: u16,
}

fn decode_question(query: &[u8]) -> Question {
    let mut position = 12;
    let mut labels = Vec::new();
    loop {
        let length = query[position] as usize;
        if length == 0 {
            position += 1;
            break;
        }
        labels
            .push(String::from_utf8_lossy(&query[position + 1..position + 1 + length]).to_string());
        position += 1 + length;
    }
    Question {
        name: labels.join("."),
        record_type: u16::from_be_bytes([query[position], query[position + 1]]),
    }
}

fn answer(query: &[u8], question: &Question) -> Vec<u8> {
    let mut response = Vec::new();
    response.extend_from_slice(&query[..2]); // same id
    response.extend_from_slice(&[0x81, 0x80]); // response, recursion available
    response.extend_from_slice(&1u16.to_be_bytes()); // one question
    let has_answer = question.record_type == 1;
    response.extend_from_slice(&(has_answer as u16).to_be_bytes());
    response.extend_from_slice(&0u16.to_be_bytes());
    response.extend_from_slice(&0u16.to_be_bytes());
    response.extend_from_slice(&query[12..]); // the question, unchanged
    if has_answer {
        // Pointer to the question name, A, IN, TTL 60, 127.0.0.1.
        response.extend_from_slice(&[0xc0, 12, 0, 1, 0, 1, 0, 0, 0, 60, 0, 4, 127, 0, 0, 1]);
    }
    response
}

async fn read_request(socket: &mut tokio::net::TcpStream) -> Vec<u8> {
    let mut buffer = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        let read = socket.read(&mut chunk).await.unwrap_or(0);
        if read == 0 {
            break;
        }
        buffer.extend_from_slice(&chunk[..read]);
        if let Some(head) = buffer.windows(4).position(|w| w == b"\r\n\r\n") {
            let text = String::from_utf8_lossy(&buffer[..head]).to_ascii_lowercase();
            let length = text
                .lines()
                .find_map(|line| {
                    let (name, value) = line.split_once(':')?;
                    name.eq_ignore_ascii_case("content-length")
                        .then(|| value.trim().parse::<usize>().unwrap_or(0))
                })
                .unwrap_or(0);
            if buffer.len() >= head + 4 + length {
                break;
            }
        }
    }
    buffer
}

async fn doh_server(questions: Arc<Mutex<Vec<Question>>>, fail: bool) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                return;
            };
            let questions = questions.clone();
            tokio::spawn(async move {
                let request = read_request(&mut socket).await;
                let body_at = request
                    .windows(4)
                    .position(|w| w == b"\r\n\r\n")
                    .map(|position| position + 4)
                    .unwrap_or(request.len());
                let query = &request[body_at..];
                let response = if fail || query.len() < 16 {
                    b"HTTP/1.1 500 Internal Server Error\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_vec()
                } else {
                    let question = decode_question(query);
                    questions.lock().unwrap().push(question.clone());
                    let body = answer(query, &question);
                    let mut head = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/dns-message\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    )
                    .into_bytes();
                    head.extend_from_slice(&body);
                    head
                };
                let _ = socket.write_all(&response).await;
                let _ = socket.shutdown().await;
            });
        }
    });
    format!("http://{address}/dns-query")
}

async fn origin(hits: Arc<AtomicUsize>, hosts: Arc<Mutex<Vec<String>>>) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                return;
            };
            let hits = hits.clone();
            let hosts = hosts.clone();
            tokio::spawn(async move {
                let request = read_request(&mut socket).await;
                hits.fetch_add(1, Ordering::SeqCst);
                let text = String::from_utf8_lossy(&request);
                if let Some(host) = text.lines().find_map(|line| {
                    let (name, value) = line.split_once(':')?;
                    name.eq_ignore_ascii_case("host")
                        .then(|| value.trim().to_owned())
                }) {
                    hosts.lock().unwrap().push(host);
                }
                let _ = socket
                    .write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok",
                    )
                    .await;
                let _ = socket.shutdown().await;
            });
        }
    });
    let port = address.port();
    format!("http://doh-only.test:{port}/")
}

async fn redirecting_origin(hits: Arc<AtomicUsize>) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                return;
            };
            let hits = hits.clone();
            tokio::spawn(async move {
                let request = read_request(&mut socket).await;
                hits.fetch_add(1, Ordering::SeqCst);
                let first_line = String::from_utf8_lossy(&request)
                    .lines()
                    .next()
                    .unwrap_or_default()
                    .to_owned();
                let response = if first_line.starts_with("GET / ") {
                    b"HTTP/1.1 302 Found\r\nLocation: /next\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_vec()
                } else {
                    b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok".to_vec()
                };
                let _ = socket.write_all(&response).await;
                let _ = socket.shutdown().await;
            });
        }
    });
    let port = address.port();
    format!("http://doh-only.test:{port}/")
}

fn options(doh: Option<String>) -> HttpOptions {
    HttpOptions {
        impersonate: None,
        direct: true,
        retries: 0,
        timeout: Duration::from_secs(5),
        connect_timeout: Duration::from_secs(5),
        read_timeout: Duration::from_secs(5),
        dns_over_https: doh,
        ..HttpOptions::default()
    }
}

#[tokio::test]
async fn doh_answers_are_the_addresses_that_are_dialled() {
    let questions = Arc::new(Mutex::new(Vec::new()));
    let endpoint = doh_server(questions.clone(), false).await;
    let hits = Arc::new(AtomicUsize::new(0));
    let hosts = Arc::new(Mutex::new(Vec::new()));
    let url = origin(hits.clone(), hosts.clone()).await;

    let client = HttpClient::new(options(Some(endpoint))).unwrap();
    let response = client.get(url.clone()).await.unwrap();
    assert_eq!(response.status, 200);
    assert_eq!(response.body, b"ok");
    assert_eq!(hits.load(Ordering::SeqCst), 1);
    assert!(hosts.lock().unwrap()[0].starts_with("doh-only.test:"));

    let mut asked: Vec<(String, u16)> = questions
        .lock()
        .unwrap()
        .iter()
        .map(|question| (question.name.clone(), question.record_type))
        .collect();
    asked.sort();
    assert_eq!(
        asked,
        vec![
            ("doh-only.test".to_owned(), 1),
            ("doh-only.test".to_owned(), 28)
        ]
    );

    // The pinned answer is reused: a second request must not re-query DoH.
    client.get(url).await.unwrap();
    assert_eq!(hits.load(Ordering::SeqCst), 2);
    assert_eq!(questions.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn doh_answers_still_obey_the_internal_policy_when_it_is_enabled() {
    let questions = Arc::new(Mutex::new(Vec::new()));
    let endpoint = doh_server(questions.clone(), false).await;
    let hits = Arc::new(AtomicUsize::new(0));
    let hosts = Arc::new(Mutex::new(Vec::new()));
    let url = origin(hits.clone(), hosts.clone()).await;
    let mut settings = options(Some(endpoint));
    settings.block_internal_destinations = true;
    let client = HttpClient::new(settings).unwrap();
    let error = client.get(url).await.unwrap_err();
    assert_eq!(error.kind, ErrorKind::Blocked, "{error}");
    assert_eq!(hits.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn doh_clients_follow_redirects_and_keep_the_pinned_answer() {
    let questions = Arc::new(Mutex::new(Vec::new()));
    let endpoint = doh_server(questions.clone(), false).await;
    let hits = Arc::new(AtomicUsize::new(0));
    let url = redirecting_origin(hits.clone()).await;
    let client = HttpClient::new(options(Some(endpoint))).unwrap();
    let response = client.get(url).await.unwrap();
    assert_eq!(response.status, 200);
    assert!(
        response.final_url.ends_with("/next"),
        "{}",
        response.final_url
    );
    assert_eq!(response.body, b"ok");
    assert_eq!(hits.load(Ordering::SeqCst), 2);
    // Both hops are the same name, so the resolver cache answers the second
    // check without another DoH query.
    assert_eq!(questions.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn without_doh_the_same_name_does_not_reach_the_origin() {
    let hits = Arc::new(AtomicUsize::new(0));
    let hosts = Arc::new(Mutex::new(Vec::new()));
    let url = origin(hits.clone(), hosts.clone()).await;
    let client = HttpClient::new(options(None)).unwrap();
    let error = client.get(url).await.unwrap_err();
    assert!(
        matches!(error.kind, ErrorKind::Dns | ErrorKind::Transport),
        "{error}"
    );
    assert_eq!(hits.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn a_failing_doh_endpoint_never_falls_back_to_the_system_resolver() {
    let questions = Arc::new(Mutex::new(Vec::new()));
    let endpoint = doh_server(questions.clone(), true).await;
    let hits = Arc::new(AtomicUsize::new(0));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let listener_hits = hits.clone();
    tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                return;
            };
            listener_hits.fetch_add(1, Ordering::SeqCst);
            let _ = socket
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok")
                .await;
        }
    });
    // `localhost` resolves through the system resolver; a failure here must
    // therefore be a DoH failure, not a system answer.
    let client = HttpClient::new(options(Some(endpoint))).unwrap();
    let error = client
        .get(format!("http://localhost:{port}/"))
        .await
        .unwrap_err();
    assert_eq!(error.kind, ErrorKind::Dns, "{error}");
    assert_eq!(hits.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn doh_and_a_test_resolver_cannot_be_combined() {
    let mut settings = options(Some("https://cloudflare-dns.com/dns-query".to_owned()));
    settings.destination_resolver = Some(Arc::new(rustscrapling_http::SystemResolver));
    let error = HttpClient::new(settings).err().unwrap();
    assert_eq!(error.kind, ErrorKind::InvalidRequest, "{error}");
}

#[tokio::test]
async fn a_plain_http_doh_endpoint_is_refused_off_loopback() {
    let error = HttpClient::new(options(Some("http://dns.example/dns-query".to_owned())))
        .err()
        .unwrap();
    assert_eq!(error.kind, ErrorKind::InvalidRequest, "{error}");
}
