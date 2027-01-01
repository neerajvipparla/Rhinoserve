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
    assert!(!proxy.table().routes.contains_key(&7), "the route, limit and counters are all gone");
}

fn snap_of(proxy: &Arc<Proxy>, project: i64) -> Snapshot {
    proxy.snapshots().into_iter().find(|(id, _)| *id == project).expect("project has counters").1
}

#[tokio::test]
async fn counts_every_outcome_against_the_right_project() {
    let proxy = Proxy::new("http");
    let addr = spawn_proxy(&proxy).await;
    proxy.set_hosts(hosts(&[("a.test", 1), ("b.test", 2), ("idle.test", 3), ("dead.test", 4)]));
    let (pa, pb) = (spawn_app("a").await, spawn_app("b").await);
    proxy.set_upstream(1, Some(Upstream::new(10, pa)), Some(RateLimit { requests_per_second: 1, burst: 3 }));
    proxy.set_upstream(2, Some(Upstream::new(20, pb)), None);
    let closed = {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        l.local_addr().unwrap().port()
    };
    proxy.set_upstream(4, Some(Upstream::new(40, closed)), None);

    // Project 1: a burst of 3 allowed, then 2 limited. Project 2: 4 plain requests.
    for _ in 0..5 {
        fetch(addr, "a.test", "GET", "/", "", b"").await;
    }
    for _ in 0..4 {
        assert_eq!(fetch(addr, "b.test", "GET", "/", "", b"").await.0, 200);
    }
    assert_eq!(fetch(addr, "idle.test", "GET", "/", "", b"").await.0, 503);
    assert_eq!(fetch(addr, "dead.test", "GET", "/", "", b"").await.0, 502);
    assert_eq!(fetch(addr, "nobody.test", "GET", "/", "", b"").await.0, 404);
    assert_eq!(fetch(addr, "also-nobody.test", "GET", "/x", "", b"").await.0, 404);

    let (a, b, idle, dead) = (snap_of(&proxy, 1), snap_of(&proxy, 2), snap_of(&proxy, 3), snap_of(&proxy, 4));
    assert_eq!((a.requests, a.s2xx, a.s4xx, a.limited), (5, 3, 2, 2), "3 served, 2 rate limited: {a:?}");
    assert_eq!((b.requests, b.s2xx, b.s4xx, b.s5xx, b.limited), (4, 4, 0, 0, 0), "project 2 is untouched by project 1's limit");
    assert_eq!((idle.requests, idle.s5xx), (1, 1), "a 503 for a project with no live release is its own error");
    assert_eq!((dead.requests, dead.s5xx, dead.upstream_errors), (1, 1, 1), "a 502 is counted as an upstream error");
    assert_eq!(proxy.unrouted(), 2, "unknown hosts belong to no project");
    assert_eq!(b.latency.iter().sum::<u64>(), 4, "each request recorded one latency");
    assert!(b.quantile_ms(0.95).is_some());
    assert!(b.bytes_out >= 4 * "app b".len() as u64, "bytes served are counted: {}", b.bytes_out);
}

fn route_snap(proxy: &Arc<Proxy>, project: i64, route: &str) -> Snapshot {
    let all = proxy.route_snapshots().into_iter().find(|(id, _)| *id == project).map(|(_, r)| r).unwrap_or_default();
    all.into_iter().find(|(name, _)| name == route).unwrap_or_else(|| panic!("no counters for {route}")).1
}

#[tokio::test]
async fn counts_served_and_unserved_requests_per_route() {
    let proxy = Proxy::new("http");
    let addr = spawn_proxy(&proxy).await;
    proxy.set_hosts(hosts(&[("a.test", 1), ("lim.test", 2), ("dead.test", 3), ("idle.test", 4)]));
    proxy.set_upstream(1, Some(Upstream::new(10, spawn_app("a").await)), None);
    proxy.set_upstream(2, Some(Upstream::new(20, spawn_app("lim").await)), Some(RateLimit { requests_per_second: 1, burst: 2 }));
    let closed = {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        l.local_addr().unwrap().port()
    };
    proxy.set_upstream(3, Some(Upstream::new(30, closed)), None);
    proxy.set_upstream(4, None, None);

    for _ in 0..3 {
        fetch(addr, "a.test", "GET", "/", "", b"").await;
    }
    fetch(addr, "a.test", "POST", "/len?x=1", "", b"12345").await;
    fetch(addr, "a.test", "POST", "/len", "", b"1").await;
    // Two different ids of an unknown route are one route, and they are 404s, not served.
    for id in [11, 12, 13] {
        assert_eq!(fetch(addr, "a.test", "GET", &format!("/orders/{id}"), "", b"").await.0, 404);
    }
    // The rate limit is per project; the 429s are attributed to the route that was refused.
    for _ in 0..4 {
        fetch(addr, "lim.test", "GET", "/", "", b"").await;
    }
    for _ in 0..2 {
        fetch(addr, "dead.test", "GET", "/api/v1/ping", "", b"").await;
    }
    fetch(addr, "idle.test", "GET", "/", "", b"").await;

    let home = route_snap(&proxy, 1, "GET /");
    assert_eq!((home.requests, home.s2xx, home.s4xx, home.s5xx), (3, 3, 0, 0));
    let post = route_snap(&proxy, 1, "POST /len");
    assert_eq!((post.requests, post.s2xx), (2, 2), "the query string does not make a new route");
    assert!(post.bytes_out > 0);
    let orders = route_snap(&proxy, 1, "GET /orders/:id");
    assert_eq!((orders.requests, orders.s2xx, orders.s4xx), (3, 0, 3), "3 ids, 1 route, 0 served");

    let limited = route_snap(&proxy, 2, "GET /");
    assert_eq!((limited.requests, limited.s2xx, limited.limited), (4, 2, 2), "{limited:?}");
    let dead = route_snap(&proxy, 3, "GET /api/v1/ping");
    assert_eq!((dead.requests, dead.s5xx, dead.upstream_errors), (2, 2, 2));
    let idle = route_snap(&proxy, 4, "GET /");
    assert_eq!((idle.requests, idle.s5xx), (1, 1), "a project with no release still counts the route");

    // Per-route totals add up to the project's: nothing is lost or double counted.
    for project in [1, 2, 3, 4] {
        let sum: u64 = proxy.route_snapshots().into_iter().find(|(id, _)| *id == project).unwrap().1.iter().map(|(_, s)| s.requests).sum();
        assert_eq!(sum, snap_of(&proxy, project).requests, "project {project}");
    }
    assert!(proxy.route_stats_of(1).is_some() && proxy.route_stats_of(99).is_none());
    proxy.remove_project(1);
    assert!(proxy.route_snapshots().iter().all(|(id, _)| *id != 1), "a deleted project's routes go with it");
}

#[tokio::test]
async fn a_scan_of_random_paths_cannot_grow_the_route_table() {
    let proxy = Proxy::new("http");
    let addr = spawn_proxy(&proxy).await;
    proxy.set_hosts(hosts(&[("a.test", 1)]));
    proxy.set_upstream(1, Some(Upstream::new(10, spawn_app("a").await)), None);
    for i in 0..(routes::MAX_ROUTES + 40) {
        // Distinct, letters-only names: each is its own route until the cap is reached.
        let name: String = [i / 26, i % 26].iter().map(|&c| (b'a' + c as u8) as char).collect();
        fetch(addr, "a.test", "GET", &format!("/scan-{name}"), "", b"").await;
    }
    let routes = proxy.route_stats_of(1).unwrap();
    assert_eq!(routes.len(), routes::MAX_ROUTES, "capped");
    let snaps = routes.snapshots();
    assert_eq!(snaps.last().unwrap().0, routes::OTHER);
    assert_eq!(snaps.iter().map(|(_, s)| s.requests).sum::<u64>(), (routes::MAX_ROUTES + 40) as u64, "every request is still counted");
}

/// A public port: every request goes to its project whatever Host says, or without one.
#[tokio::test]
async fn a_public_port_serves_its_project_for_any_host_and_survives_a_swap() {
    let proxy = Proxy::new("http");
    let (a, b) = (spawn_app("a").await, spawn_app("b").await);
    proxy.set_upstream(1, Some(Upstream::new(10, a)), Some(RateLimit { requests_per_second: 1, burst: 3 }));
    proxy.set_upstream(2, Some(Upstream::new(20, b)), None);
    let l1 = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port1 = l1.local_addr().unwrap();
    let task = tokio::spawn(proxy.clone().serve_project(1, l1, std::future::pending()));
    let l2 = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port2 = l2.local_addr().unwrap();
    tokio::spawn(proxy.clone().serve_project(2, l2, std::future::pending()));

    // Any Host, including one no project has, reaches the port's project; two ports, two projects.
    let (code, _, body) = fetch(port1, "totally.unknown.example", "GET", "/", "", b"").await;
    assert_eq!((code, body.as_str()), (200, "app a"));
    assert_eq!(fetch(port2, "127.0.0.1:1", "GET", "/", "", b"").await.2, "app b");

    // No Host header at all (HTTP/1.0 style) still works, and the app sees a Host.
    let mut s = TcpStream::connect(port2).await.unwrap();
    s.write_all(b"GET /hdrs HTTP/1.0\r\n\r\n").await.unwrap();
    let mut raw = String::new();
    s.read_to_string(&mut raw).await.unwrap();
    assert!(raw.starts_with("HTTP/1.1 200") || raw.starts_with("HTTP/1.0 200"), "{raw}");
    assert!(raw.contains("host=127.0.0.1:"), "the upstream's own authority is used: {raw}");

    // Rate limiting and counters apply exactly as on the host-routed path.
    for _ in 0..4 {
        fetch(port1, "x", "GET", "/", "", b"").await;
    }
    let s1 = snap_of(&proxy, 1);
    assert_eq!((s1.requests, s1.s2xx, s1.limited), (5, 3, 2), "{s1:?}");
    assert_eq!(proxy.unrouted(), 0, "a public port never counts as unrouted");

    // A new release behind the same port: the port does not change, so nothing client-side does.
    let c = spawn_app("a2").await;
    proxy.set_upstream(2, Some(Upstream::new(21, c)), None);
    assert_eq!(fetch(port2, "x", "GET", "/", "", b"").await.2, "app a2");

    // A project with no live release answers 503 on its port, and an aborted listener is gone.
    proxy.set_upstream(2, None, None);
    assert_eq!(fetch(port2, "x", "GET", "/", "", b"").await.0, 503);
    task.abort();
    let _ = task.await;
    assert!(TcpStream::connect(port1).await.is_err(), "the port is closed once its listener stops");
}

/// Call the proxy as if `peer` had connected, and return what the app saw.
async fn seen_by_app(proxy: &Arc<Proxy>, peer: &str, headers: &[(&str, &str)]) -> (u16, String) {
    seen_by_app_on(proxy, "free.test", peer, headers).await
}

async fn seen_by_app_on(proxy: &Arc<Proxy>, host: &str, peer: &str, headers: &[(&str, &str)]) -> (u16, String) {
    let mut req = Request::builder().uri("/hdrs").header("host", host);
    for (k, v) in headers {
        req = req.header(*k, *v);
    }
    let res = proxy.forward(peer.parse().unwrap(), req.body(Body::empty()).unwrap(), None).await;
    let status = res.status().as_u16();
    (status, String::from_utf8(axum::body::to_bytes(res.into_body(), usize::MAX).await.unwrap().to_vec()).unwrap())
}

#[tokio::test]
async fn forwarding_headers_are_believed_only_from_this_machine_and_only_when_enabled() {
    let proxy = Proxy::new("http");
    proxy.set_hosts(hosts(&[("limited.test", 1), ("free.test", 2)]));
    proxy.set_upstream(1, Some(Upstream::new(10, spawn_app("a").await)), Some(RateLimit { requests_per_second: 1, burst: 1 }));
    proxy.set_upstream(2, Some(Upstream::new(20, spawn_app("b").await)), None);
    let spoof = [("x-forwarded-for", "9.9.9.9, 1.2.3.4"), ("x-forwarded-proto", "https")];

    // Off (the default): nothing in those headers is believed, even from this machine.
    let (_, body) = seen_by_app(&proxy, "127.0.0.1:5000", &spoof).await;
    assert!(body.contains("xff=127.0.0.1") && body.contains("xfp=http"), "{body}");

    // On: a reverse proxy on this machine (Caddy, nginx) is believed. The last entry is the one it added.
    proxy.trust_local_forwarding(true);
    let (_, body) = seen_by_app(&proxy, "127.0.0.1:5001", &[("x-forwarded-for", "9.9.9.9, 1.2.3.5"), ("x-forwarded-proto", "https")]).await;
    assert!(body.contains("xff=1.2.3.5") && body.contains("xfp=https"), "{body}");
    let (_, body) = seen_by_app(&proxy, "[::1]:5002", &[("x-forwarded-for", "2001:db8::7"), ("x-forwarded-proto", "HTTPS")]).await;
    assert!(body.contains("xff=2001:db8::7") && body.contains("xfp=https"), "IPv6 loopback and header case: {body}");

    // From any other address they are ignored: a stranger could write anything.
    let (_, body) = seen_by_app(&proxy, "203.0.113.9:5003", &spoof).await;
    assert!(body.contains("xff=203.0.113.9") && body.contains("xfp=http"), "{body}");

    // Junk falls back to what the connection says.
    let (_, body) = seen_by_app(&proxy, "127.0.0.1:5004", &[("x-forwarded-for", "not-an-ip"), ("x-forwarded-proto", "gopher")]).await;
    assert!(body.contains("xff=127.0.0.1") && body.contains("xfp=http"), "{body}");

    // Rate limits follow the real visitor: two visitors behind one proxy have separate buckets
    // (burst 1), and the same visitor twice is limited. Without this every visitor would share one.
    let mut codes = Vec::new();
    for visitor in ["1.1.1.1", "2.2.2.2", "1.1.1.1"] {
        codes.push(seen_by_app_on(&proxy, "limited.test", "127.0.0.1:5005", &[("x-forwarded-for", visitor)]).await.0);
    }
    assert_eq!(codes, vec![200, 200, 429], "per-visitor limits behind a trusted proxy");

    // Turned off again, the same headers are inert.
    proxy.trust_local_forwarding(false);
    let (_, body) = seen_by_app(&proxy, "127.0.0.1:5006", &[("x-forwarded-for", "7.7.7.7"), ("x-forwarded-proto", "https")]).await;
    assert!(body.contains("xff=127.0.0.1") && body.contains("xfp=http"), "{body}");
}

#[tokio::test]
async fn a_registered_check_token_is_answered_on_any_host_and_only_while_registered() {
    let proxy = Proxy::new("http");
    proxy.set_hosts(hosts(&[("a.test", 1)]));
    proxy.set_upstream(1, Some(Upstream::new(10, spawn_app("a").await)), None);
    let ask = |host: &'static str, path: &'static str| {
        let proxy = proxy.clone();
        async move {
            let req = Request::builder().uri(path).header("host", host).body(Body::empty()).unwrap();
            let res = proxy.forward("127.0.0.1:1".parse().unwrap(), req, None).await;
            let (code, ok) = (res.status().as_u16(), res.headers().get("x-rhinoserve-check").is_some());
            (code, ok, String::from_utf8(axum::body::to_bytes(res.into_body(), usize::MAX).await.unwrap().to_vec()).unwrap())
        }
    };
    // Not registered: an ordinary request (404 for an unknown host, the app's answer for a known one).
    assert_eq!(ask("nobody.test", "/.well-known/rhinoserve-check/abc123").await.0, 404);
    proxy.register_check("abc123");
    let (code, marked, body) = ask("nobody.test", "/.well-known/rhinoserve-check/abc123").await;
    assert_eq!((code, marked, body.trim()), (200, true, "abc123"), "answered even for a host no project serves");
    assert_eq!(ask("a.test", "/.well-known/rhinoserve-check/abc123").await.2.trim(), "abc123");
    assert_eq!(ask("a.test", "/.well-known/rhinoserve-check/other").await.0, 404, "only the registered token");
    assert_eq!(ask("a.test", "/.well-known/rhinoserve-check/").await.0, 404);
    proxy.unregister_check("abc123");
    assert_eq!(ask("a.test", "/.well-known/rhinoserve-check/abc123").await.0, 404, "gone once unregistered");
}

#[test]
fn knows_host_matches_what_the_router_serves() {
    let proxy = Proxy::new("http");
    proxy.set_hosts(hosts(&[("app.example.com", 1), ("dash.example.com", DASHBOARD)]));
    for yes in ["app.example.com", "APP.Example.COM", "app.example.com.", "app.example.com:443", "dash.example.com"] {
        assert!(proxy.knows_host(yes), "{yes}");
    }
    for no in ["", "example.com", "evil.app.example.com", "app.example.com.evil.test", "[::1]", &"a".repeat(300)] {
        assert!(!proxy.knows_host(no), "{no}");
    }
}

#[tokio::test]
async fn counters_survive_a_redeploy_swap_and_bytes_match_what_clients_got() {
    let proxy = Proxy::new("http");
    let addr = spawn_proxy(&proxy).await;
    proxy.set_hosts(hosts(&[("app.test", 1)]));
    proxy.set_upstream(1, Some(Upstream::new(1, spawn_app("old").await)), None);
    let mut received = 0;
    for _ in 0..3 {
        received += fetch(addr, "app.test", "GET", "/", "", b"").await.2.len() as u64;
    }
    let before = snap_of(&proxy, 1);
    assert_eq!((before.requests, before.bytes_out), (3, received));

    // A new release replaces the upstream: the totals must keep counting, not restart.
    proxy.set_upstream(1, Some(Upstream::new(2, spawn_app("new").await)), None);
    received += fetch(addr, "app.test", "GET", "/", "", b"").await.2.len() as u64;
    let after = snap_of(&proxy, 1);
    assert_eq!(after.requests, 4, "the swap did not reset the counters");
    assert_eq!(after.bytes_out, received, "bytes counted equal bytes received");
    // The sampler's view: the difference since its previous reading.
    let delta = after.since(&before);
    assert_eq!((delta.requests, delta.s2xx), (1, 1));

    // Deleting the project drops its counters; the dashboard pseudo-project is never reported.
    proxy.set_upstream(DASHBOARD, Some(Upstream::new(0, 1234)), None);
    assert!(proxy.snapshots().iter().all(|(id, _)| *id != DASHBOARD));
    proxy.remove_project(1);
    assert!(proxy.snapshots().is_empty());
}

#[test]
fn normalizes_hosts() {
    assert_eq!(normalize_host("Example.COM"), "example.com");
    assert_eq!(normalize_host("example.com:8080"), "example.com");
    assert_eq!(normalize_host("example.com."), "example.com");
    assert_eq!(normalize_host("[::1]:8080"), "[::1]");
    assert_eq!(normalize_host(""), "");
}

#[test]
fn host_matching_edge_cases_without_allocation() {
    let n = |raw: &str| {
        let mut buf = [0u8; 256];
        normalize_into(raw, &mut buf).map(str::to_string)
    };
    assert_eq!(n("Example.COM:8080").as_deref(), Some("example.com"));
    assert_eq!(n("  api.test.  ").as_deref(), Some("api.test"));
    assert_eq!(n("[::1]:80").as_deref(), Some("[::1]"));
    assert_eq!(n("[2001:DB8::1]").as_deref(), Some("[2001:db8::1]"));
    assert_eq!(n("[::1").as_deref(), None, "an unterminated IPv6 literal is rejected, not guessed");
    assert_eq!(n("").as_deref(), None);
    assert_eq!(n(":8080").as_deref(), None, "a port with no host");
    assert_eq!(n("...").as_deref(), None);
    assert_eq!(n(&"a".repeat(256)).as_deref().map(str::len), Some(256), "exactly the buffer size fits");
    assert_eq!(n(&"a".repeat(257)), None, "longer than any hostname: refused, never truncated into a match");
    // Non-ASCII bytes are not lowercased and simply fail to match any route.
    assert!(n("EXÄMPLE.test").is_some());
    // The public String form agrees.
    assert_eq!(normalize_host("A.B.Test:1"), "a.b.test");
    assert_eq!(normalize_host(&"x".repeat(300)), "");
}

#[test]
fn the_upstream_uri_keeps_path_and_query_and_defaults_to_root() {
    let up = Upstream::new(1, 4321);
    let uri = |pq: Option<&str>| {
        let pq = pq.map(|s| s.parse::<PathAndQuery>().unwrap());
        upstream_uri(&up, pq.as_ref()).unwrap().to_string()
    };
    assert_eq!(uri(Some("/a/b?x=1&y=%20z")), "http://127.0.0.1:4321/a/b?x=1&y=%20z");
    assert_eq!(uri(Some("/")), "http://127.0.0.1:4321/");
    assert_eq!(uri(Some("/?")), "http://127.0.0.1:4321/?");
    assert_eq!(uri(None), "http://127.0.0.1:4321/", "no path (e.g. OPTIONS *) goes to the root");
    assert_eq!(Upstream::new(2, 1).authority.as_str(), "127.0.0.1:1");
}

#[test]
fn client_address_headers_are_exact() {
    for ip in ["203.0.113.9", "10.0.0.1", "::1", "2001:db8::ff", "::ffff:192.0.2.1", "255.255.255.255"] {
        let addr: IpAddr = ip.parse().unwrap();
        assert_eq!(ip_header_value(addr).to_str().unwrap(), addr.to_string());
    }
    // The longest textual IPv6 form still fits the 46-byte buffer.
    let longest: IpAddr = "ffff:ffff:ffff:ffff:ffff:ffff:255.255.255.255".parse().unwrap();
    assert_eq!(ip_header_value(longest).to_str().unwrap(), longest.to_string());
}

#[test]
fn rate_limit_shards_spread_clients_and_never_mix_them_up() {
    let mut hits = [0usize; SHARDS];
    for project in 1..=4 {
        for host in 0..=250u32 {
            let ip = IpAddr::V4(std::net::Ipv4Addr::from(0x0a00_0000 + host * 7919));
            let s = shard_of(project, ip);
            assert!(s < SHARDS);
            assert_eq!(s, shard_of(project, ip), "a client always lands on the same shard");
            hits[s] += 1;
        }
    }
    let (min, max) = (hits.iter().min().unwrap(), hits.iter().max().unwrap());
    assert!(*min > 0 && *max < 3 * (1004 / SHARDS), "clients spread over the shards: {hits:?}");
    // Two clients on different shards (or the same) never share tokens.
    let proxy = Proxy::new("http");
    let limit = RateLimit { requests_per_second: 1, burst: 1 };
    let (a, b): (IpAddr, IpAddr) = ("192.0.2.1".parse().unwrap(), "192.0.2.2".parse().unwrap());
    assert!(proxy.check_rate(1, a, limit).is_ok());
    assert!(proxy.check_rate(1, a, limit).is_err());
    assert!(proxy.check_rate(1, b, limit).is_ok(), "the other client is untouched");
    let v6: IpAddr = "2001:db8::1".parse().unwrap();
    assert!(proxy.check_rate(1, v6, limit).is_ok());
}

#[tokio::test]
async fn hop_by_hop_headers_are_stripped_in_both_directions_and_upgrades_survive() {
    use axum::http::HeaderMap;
    let mut h = HeaderMap::new();
    h.insert("connection", "keep-alive, x-secret-hop".parse().unwrap());
    h.insert("x-secret-hop", "1".parse().unwrap());
    h.insert("keep-alive", "timeout=5".parse().unwrap());
    h.insert("te", "trailers".parse().unwrap());
    h.insert("transfer-encoding", "chunked".parse().unwrap());
    h.insert("x-app-header", "kept".parse().unwrap());
    strip_hop_by_hop(&mut h, false);
    assert!(h.keys().map(|k| k.as_str()).eq(["x-app-header"]), "{h:?}");

    let mut up = HeaderMap::new();
    up.insert("connection", "Upgrade".parse().unwrap());
    up.insert("upgrade", "websocket".parse().unwrap());
    strip_hop_by_hop(&mut up, true);
    assert_eq!((up["connection"].to_str().unwrap(), up["upgrade"].to_str().unwrap()), ("upgrade", "websocket"));
    // The fast path (no Connection header at all) allocates nothing and changes nothing else.
    let mut plain = HeaderMap::new();
    plain.insert("x-a", "1".parse().unwrap());
    strip_hop_by_hop(&mut plain, false);
    assert_eq!(plain.len(), 1);
}
