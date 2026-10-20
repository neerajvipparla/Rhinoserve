use super::*;
use axum::routing::{get, post};
use std::collections::HashMap;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

/// A tiny app: `/` says who it is, `/slow` takes 600ms, `/len` reports the body size, `/hdrs`
/// echoes the forwarding headers it received.
async fn spawn_app(name: &'static str) -> u16 {
    let app = Router::new()
        .route("/", get(move || async move { format!("app {name}") }))
        .route(
            "/slow",
            get(move || async move {
                tokio::time::sleep(Duration::from_millis(600)).await;
                format!("slow {name}")
            }),
        )
        .route("/len", post(|body: Body| async move {
            let bytes = axum::body::to_bytes(body, usize::MAX).await.unwrap();
            bytes.len().to_string()
        }))
        .route("/hdrs", get(|h: HeaderMap| async move {
            let get = |n: &str| h.get(n).and_then(|v| v.to_str().ok()).unwrap_or("-").to_string();
            format!(
                "host={} xff={} xfh={} xfp={} keepalive={}",
                get("host"), get("x-forwarded-for"), get("x-forwarded-host"),
                get("x-forwarded-proto"), get("keep-alive"),
            )
        }));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    port
}

/// A raw upstream that completes an upgrade handshake and then echoes bytes.
async fn spawn_echo_upgrade() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        loop {
            let (mut s, _) = listener.accept().await.unwrap();
            tokio::spawn(async move {
                let mut head = Vec::new();
                let mut b = [0u8; 1];
                while !head.ends_with(b"\r\n\r\n") {
                    if s.read(&mut b).await.unwrap_or(0) == 0 {
                        return;
                    }
                    head.push(b[0]);
                }
                let _ = s
                    .write_all(b"HTTP/1.1 101 Switching Protocols\r\nConnection: Upgrade\r\nUpgrade: echo\r\n\r\n")
                    .await;
                let mut buf = [0u8; 1024];
                loop {
                    match s.read(&mut buf).await {
                        Ok(0) | Err(_) => return,
                        Ok(n) => {
                            if s.write_all(&buf[..n]).await.is_err() {
                                return;
                            }
                        }
                    }
                }
            });
        }
    });
    port
}

async fn spawn_proxy(proxy: &Arc<Proxy>) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(proxy.clone().serve(listener, std::future::pending()));
    addr
}

fn hosts(pairs: &[(&str, i64)]) -> HashMap<String, i64> {
    pairs.iter().map(|(h, p)| (h.to_string(), *p)).collect()
}

/// One request, `Connection: close`, returns (status line code, lowercase head, body).
async fn fetch(addr: SocketAddr, host: &str, method: &str, path: &str, extra: &str, body: &[u8]) -> (u16, String, String) {
    let mut s = TcpStream::connect(addr).await.unwrap();
    let head = format!(
        "{method} {path} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\nContent-Length: {}\r\n{extra}\r\n",
        body.len()
    );
    s.write_all(head.as_bytes()).await.unwrap();
    s.write_all(body).await.unwrap();
    let mut raw = Vec::new();
    s.read_to_end(&mut raw).await.unwrap();
    let raw = String::from_utf8_lossy(&raw).into_owned();
    let (head, body) = raw.split_once("\r\n\r\n").unwrap_or((&raw, ""));
    let code = head.split_whitespace().nth(1).and_then(|c| c.parse().ok()).unwrap_or(0);
    let body = if head.to_ascii_lowercase().contains("transfer-encoding: chunked") {
        dechunk(body)
    } else {
        body.to_string()
    };
    (code, head.to_ascii_lowercase(), body)
}

fn dechunk(mut s: &str) -> String {
    let mut out = String::new();
    while let Some((size, rest)) = s.split_once("\r\n") {
        let n = usize::from_str_radix(size.trim(), 16).unwrap_or(0);
        if n == 0 {
            break;
        }
        out.push_str(&rest[..n]);
        s = rest[n..].trim_start_matches("\r\n");
    }
    out
}

#[tokio::test]
async fn routes_by_host_and_reports_missing_pieces() {
    let proxy = Proxy::new("http");
    let addr = spawn_proxy(&proxy).await;
    proxy.set_hosts(hosts(&[("app.test", 1), ("idle.test", 2), ("dead.test", 3)]));
    let port = spawn_app("one").await;
    proxy.set_upstream(1, Some(Upstream::new(10, port)), None);
    // A port nothing listens on.
    let closed = {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        l.local_addr().unwrap().port()
    };
    proxy.set_upstream(3, Some(Upstream::new(30, closed)), None);

    let (code, _, body) = fetch(addr, "app.test", "GET", "/", "", b"").await;
    assert_eq!((code, body.as_str()), (200, "app one"));
    // Host matching ignores case, port and a trailing dot.
    assert_eq!(fetch(addr, "APP.test.:8080", "GET", "/", "", b"").await.0, 200);
    assert_eq!(fetch(addr, "nope.test", "GET", "/", "", b"").await.0, 404);
    assert_eq!(fetch(addr, "idle.test", "GET", "/", "", b"").await.0, 503);
    assert_eq!(fetch(addr, "dead.test", "GET", "/", "", b"").await.0, 502);
}

#[tokio::test]
async fn sets_forwarding_headers_and_distrusts_the_client() {
    let proxy = Proxy::new("https");
    let addr = spawn_proxy(&proxy).await;
    proxy.set_hosts(hosts(&[("app.test", 1)]));
    proxy.set_upstream(1, Some(Upstream::new(1, spawn_app("one").await)), None);

    let (_, _, body) = fetch(
        addr, "app.test", "GET", "/hdrs",
        "X-Forwarded-For: 6.6.6.6\r\nX-Forwarded-Proto: gopher\r\nKeep-Alive: timeout=5\r\n", b"",
    ).await;
    assert!(body.contains("host=app.test"), "{body}");
    assert!(body.contains("xff=127.0.0.1"), "client-supplied XFF must be replaced: {body}");
    assert!(body.contains("xfh=app.test"), "{body}");
    assert!(body.contains("xfp=https"), "{body}");
    assert!(body.contains("keepalive=-"), "hop-by-hop headers are stripped: {body}");
}

#[tokio::test]
async fn streams_large_request_bodies() {
    let proxy = Proxy::new("http");
    let addr = spawn_proxy(&proxy).await;
    proxy.set_hosts(hosts(&[("app.test", 1)]));
    proxy.set_upstream(1, Some(Upstream::new(1, spawn_app("one").await)), None);
    // Well past axum's 2 MiB extractor default: the proxy must not impose it.
    let payload = vec![b'x'; 6 * 1024 * 1024];
    let (code, _, body) = fetch(addr, "app.test", "POST", "/len", "", &payload).await;
    assert_eq!((code, body.as_str()), (200, "6291456"));
}

#[tokio::test]
async fn swap_sends_new_requests_to_the_new_upstream_and_drains_the_old() {
    let proxy = Proxy::new("http");
    let addr = spawn_proxy(&proxy).await;
    proxy.set_hosts(hosts(&[("app.test", 1)]));
    let old = Upstream::new(1, spawn_app("old").await);
    proxy.set_upstream(1, Some(old.clone()), None);

    // A slow request is mid-flight on the old upstream when the swap happens.
    let slow = tokio::spawn(async move { fetch(addr, "app.test", "GET", "/slow", "", b"").await });
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert_eq!(old.inflight(), 1);

    let new = Upstream::new(2, spawn_app("new").await);
    let previous = proxy.set_upstream(1, Some(new.clone()), None).expect("had an upstream");
    assert_eq!(previous.instance, 1);

    assert_eq!(fetch(addr, "app.test", "GET", "/", "", b"").await.2, "app new", "new traffic moved at once");
    assert!(!old.wait_drained(Duration::from_millis(50)).await, "still serving the slow request");
    let (code, _, body) = slow.await.unwrap();
    assert_eq!((code, body.as_str()), (200, "slow old"), "in-flight request finished on the old release");
    assert!(old.wait_drained(Duration::from_secs(2)).await);
    assert_eq!(old.inflight(), 0);
    assert_eq!(new.inflight(), 0);
}

#[tokio::test]
async fn tunnels_upgrades_and_holds_the_upstream_open() {
    let proxy = Proxy::new("http");
    let addr = spawn_proxy(&proxy).await;
    proxy.set_hosts(hosts(&[("ws.test", 1)]));
    let up = Upstream::new(1, spawn_echo_upgrade().await);
    proxy.set_upstream(1, Some(up.clone()), None);

    let mut s = TcpStream::connect(addr).await.unwrap();
    s.write_all(b"GET /chat HTTP/1.1\r\nHost: ws.test\r\nConnection: Upgrade\r\nUpgrade: echo\r\n\r\n")
        .await
        .unwrap();
    let mut head = Vec::new();
    let mut b = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        assert_ne!(s.read(&mut b).await.unwrap(), 0, "closed during handshake");
        head.push(b[0]);
    }
    assert!(String::from_utf8_lossy(&head).starts_with("HTTP/1.1 101"), "{}", String::from_utf8_lossy(&head));

    s.write_all(b"hello through the proxy").await.unwrap();
    let mut echo = vec![0u8; 23];
    s.read_exact(&mut echo).await.unwrap();
    assert_eq!(echo, b"hello through the proxy");

    assert_eq!(up.inflight(), 1, "an open tunnel keeps the upstream busy");
    drop(s);
    assert!(up.wait_drained(Duration::from_secs(2)).await, "closing the tunnel releases it");
}

#[tokio::test]
async fn rate_limits_per_client_with_retry_after() {
    let proxy = Proxy::new("http");
    let addr = spawn_proxy(&proxy).await;
    proxy.set_hosts(hosts(&[("app.test", 1)]));
    let limit = RateLimit { requests_per_second: 1, burst: 3 };
    proxy.set_upstream(1, Some(Upstream::new(1, spawn_app("one").await)), Some(limit));

    for i in 0..3 {
        assert_eq!(fetch(addr, "app.test", "GET", "/", "", b"").await.0, 200, "request {i} is within the burst");
    }
    let (code, head, _) = fetch(addr, "app.test", "GET", "/", "", b"").await;
    assert_eq!(code, 429);
    assert!(head.contains("retry-after: 1"), "{head}");
}

#[test]
fn buckets_are_per_ip_and_per_project_and_refill() {
    let proxy = Proxy::new("http");
    let limit = RateLimit { requests_per_second: 100, burst: 2 };
    let (a, b): (IpAddr, IpAddr) = ("10.0.0.1".parse().unwrap(), "10.0.0.2".parse().unwrap());
    assert!(proxy.check_rate(1, a, limit).is_ok());
    assert!(proxy.check_rate(1, a, limit).is_ok());
    assert!(proxy.check_rate(1, a, limit).is_err(), "a is spent");
    assert!(proxy.check_rate(1, b, limit).is_ok(), "b has its own bucket");
    assert!(proxy.check_rate(2, a, limit).is_ok(), "so does the same IP on another project");
    std::thread::sleep(Duration::from_millis(30)); // 100 rps refills ~3 tokens
    assert!(proxy.check_rate(1, a, limit).is_ok(), "refilled");
}

#[test]
fn removing_a_project_clears_its_route_and_limit() {
    let proxy = Proxy::new("http");
    proxy.set_upstream(7, Some(Upstream::new(1, 1234)), Some(RateLimit { requests_per_second: 1, burst: 1 }));
    assert!(proxy.upstream_of(7).is_some());
    assert_eq!(proxy.remove_project(7).unwrap().port, 1234);
    assert!(proxy.upstream_of(7).is_none());
    assert!(proxy.table().limits.is_empty());
}

#[test]
fn normalizes_hosts() {
    assert_eq!(normalize_host("Example.COM"), "example.com");
    assert_eq!(normalize_host("example.com:8080"), "example.com");
    assert_eq!(normalize_host("example.com."), "example.com");
    assert_eq!(normalize_host("[::1]:8080"), "[::1]");
    assert_eq!(normalize_host(""), "");
}
