use super::*;
use axum::Router;
use axum::routing::{get, post};
use axum::serve::ListenerExt;
use std::collections::HashMap;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

/// End this process if it is still here in five minutes. A broken limit makes a test wait for ever,
/// and stopping `cargo test` does not always stop the tests.
fn give_up_in_the_end() {
    // SAFETY: only sets a timer. Nothing else here uses it, and its signal ends the process.
    unsafe { libc::alarm(300) };
}

/// A tiny app: `/` says who it is, `/slow` takes 600ms, `/len` reports the body size, `/hdrs`
/// echoes the forwarding headers it received.
async fn spawn_app(name: &'static str) -> u16 {
    give_up_in_the_end();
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
            let _ = s.set_zero_linger(); // see connect_one_of_many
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
    spawn_proxy_on(proxy, "127.0.0.1:0").await
}

/// On `[::1]:0`, clients have another address than on `127.0.0.1:0`.
async fn spawn_proxy_on(proxy: &Arc<Proxy>, bind: &str) -> SocketAddr {
    give_up_in_the_end();
    let listener = TcpListener::bind(bind).await.unwrap();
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

    // Some proxies add a header of their own instead: the last one is theirs, the first the visitor's.
    let (_, body) = seen_by_app(&proxy, "127.0.0.1:5007", &[("x-forwarded-for", "9.9.9.9"), ("x-forwarded-for", "8.8.8.8, 1.2.3.6")]).await;
    assert!(body.contains("xff=1.2.3.6"), "{body}");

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

// ---- slow and hostile clients ----

/// Without a share per address, because most of these tests have only one.
fn limits(connections: usize, head_ms: u64, stall_ms: u64) -> Limits {
    Limits { connections: (connections, usize::MAX), head: Duration::from_millis(head_ms), stall: Duration::from_millis(stall_ms), ..Limits::default() }
}

/// A proxy with these limits, serving app "one" on `app.test`.
async fn limited_proxy(limits: Limits) -> (Arc<Proxy>, SocketAddr, Arc<Upstream>) {
    let proxy = Proxy::with_limits("http", limits);
    let addr = spawn_proxy(&proxy).await;
    proxy.set_hosts(hosts(&[("app.test", 1)]));
    let up = Upstream::new(1, spawn_app("one").await);
    proxy.set_upstream(1, Some(up.clone()), None);
    (proxy, addr, up)
}

/// For tests that open very many: closing one leaves nothing behind (TIME_WAIT would use up the
/// machine's ports). Their apps do the same, because the proxy closes its side first.
async fn connect_one_of_many(addr: SocketAddr) -> TcpStream {
    let s = TcpStream::connect(addr).await.unwrap();
    let _ = s.set_zero_linger(); // fails if it has been closed already, which is just as good
    s
}

/// How long until the other side closes this connection, ignoring anything it sends first.
async fn closed_after(s: &mut TcpStream) -> Duration {
    let started = Instant::now();
    let mut buf = [0u8; 4096];
    let closed = async { while !matches!(s.read(&mut buf).await, Ok(0) | Err(_)) {} };
    tokio::time::timeout(Duration::from_secs(10), closed).await.expect("the connection was never closed");
    started.elapsed()
}

/// An app that accepts requests and never answers them.
async fn spawn_stuck_app() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        let mut held = Vec::new();
        loop {
            let (s, _) = listener.accept().await.unwrap();
            let _ = s.set_zero_linger(); // see connect_one_of_many
            held.push(s);
        }
    });
    port
}

async fn open_tunnel(addr: SocketAddr, host: &str) -> TcpStream {
    let mut s = connect_one_of_many(addr).await;
    s.write_all(format!("GET /chat HTTP/1.1\r\nHost: {host}\r\nConnection: Upgrade\r\nUpgrade: echo\r\n\r\n").as_bytes()).await.unwrap();
    let (mut head, mut b) = (Vec::new(), [0u8; 1]);
    while !head.ends_with(b"\r\n\r\n") {
        assert_ne!(s.read(&mut b).await.unwrap(), 0, "closed during the handshake");
        head.push(b[0]);
    }
    assert!(head.starts_with(b"HTTP/1.1 101"), "{}", String::from_utf8_lossy(&head));
    s
}

async fn echoes(s: &mut TcpStream) -> bool {
    let mut buf = [0u8; 4];
    s.write_all(b"ping").await.is_ok() && s.read_exact(&mut buf).await.is_ok() && &buf == b"ping"
}

#[tokio::test]
async fn a_client_that_sends_its_headers_slowly_or_not_at_all_is_dropped() {
    let (_proxy, addr, _) = limited_proxy(limits(100, 400, 60_000)).await;

    // One byte at a time, never finishing: each byte must not buy more time.
    let (mut read, mut write) = TcpStream::connect(addr).await.unwrap().into_split();
    tokio::spawn(async move {
        for b in b"GET / HTTP/1.1\r\nHost: app.test\r\nX-Slow: ".iter().chain(std::iter::repeat(&b'a')) {
            if write.write_all(&[*b]).await.is_err() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    });
    let started = Instant::now();
    let mut buf = [0u8; 64];
    let end = tokio::time::timeout(Duration::from_secs(5), read.read(&mut buf)).await.expect("still open after 5s");
    assert!(matches!(end, Ok(0) | Err(_)), "no answer, just closed: {end:?}");
    assert!((300..3000).contains(&started.elapsed().as_millis()), "{:?}", started.elapsed());

    // Nothing at all, and nothing more after a response (an idle keep-alive connection).
    let mut silent = TcpStream::connect(addr).await.unwrap();
    let mut idle = TcpStream::connect(addr).await.unwrap();
    tokio::time::sleep(Duration::from_millis(200)).await;
    idle.write_all(b"GET / HTTP/1.1\r\nHost: app.test\r\n\r\n").await.unwrap();
    let (silent, idle) = tokio::join!(closed_after(&mut silent), closed_after(&mut idle));
    assert!(silent < idle, "a request starts the clock again: {silent:?} then {idle:?}");
}

#[tokio::test]
async fn a_client_that_stalls_mid_request_or_stops_reading_is_dropped_but_a_slow_app_is_not() {
    let (proxy, addr, up) = limited_proxy(limits(100, 60_000, 400)).await;

    // Promises ten bytes, sends one.
    let mut half = TcpStream::connect(addr).await.unwrap();
    half.write_all(b"POST /len HTTP/1.1\r\nHost: app.test\r\nContent-Length: 10\r\n\r\nx").await.unwrap();
    assert!(closed_after(&mut half).await < Duration::from_secs(3));

    // Asks for far more than the socket buffers hold, then reads nothing.
    let big = Router::new().route("/", get(|| async { vec![b'x'; 64 << 20] }));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let big_up = Upstream::new(2, listener.local_addr().unwrap().port());
    tokio::spawn(async move { axum::serve(listener, big).await.unwrap() });
    proxy.set_hosts(hosts(&[("app.test", 1), ("big.test", 2)]));
    proxy.set_upstream(2, Some(big_up.clone()), None);
    let mut deaf = TcpStream::connect(addr).await.unwrap();
    deaf.write_all(b"GET / HTTP/1.1\r\nHost: big.test\r\n\r\n").await.unwrap();
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(big_up.inflight(), 1);
    assert!(big_up.wait_drained(Duration::from_secs(3)).await, "the app is released");

    // The app takes longer (600ms) than a client may stall: that is not the client's fault.
    assert_eq!(fetch(addr, "app.test", "GET", "/slow", "", b"").await.2, "slow one");
    assert!(up.wait_drained(Duration::from_secs(1)).await);
}

#[tokio::test]
async fn two_thousand_idle_connections_do_not_stop_a_new_visitor() {
    raise_open_files_limit();
    let all = Limits::default().connections.0;
    let (proxy, addr, _) = limited_proxy(Limits { connections: (all, usize::MAX), ..Limits::default() }).await;
    let mut idle = Vec::new();
    for i in 0..2_200 {
        let mut s = connect_one_of_many(addr).await;
        if i % 2 == 0 {
            s.write_all(b"GET / HTTP/1.1\r\nHost: app").await.unwrap(); // half a head is idle too
        }
        idle.push(s);
    }
    for _ in 0..20 {
        let started = Instant::now();
        assert_eq!(fetch(addr, "app.test", "GET", "/", "", b"").await.0, 200);
        assert!(started.elapsed() < Duration::from_secs(1), "waited {:?}", started.elapsed());
    }
    // The ones closed to make room are the ones that were idle longest.
    assert!(closed_after(&mut idle[0]).await < Duration::from_millis(500));
    let newest = idle.last_mut().unwrap();
    newest.write_all(b"GET / HTTP/1.1\r\nHost: app.test\r\nConnection: close\r\n\r\n").await.unwrap();
    let mut answer = String::new();
    newest.read_to_string(&mut answer).await.unwrap();
    assert!(answer.ends_with("app one"), "{answer}");
    drop(idle);
    for _ in 0..100 {
        if proxy.connections.free() == (all, 0) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("connections are still counted after they closed: {:?} free", proxy.connections.free());
}

#[tokio::test]
async fn when_every_connection_is_in_use_visitors_wait_for_one_and_requests_are_never_cut_off() {
    let (_proxy, addr, _) = limited_proxy(limits(2, 60_000, 60_000)).await;
    let slow = || tokio::spawn(async move { fetch(addr, "app.test", "GET", "/slow", "", b"").await.2 });
    let (a, b) = (slow(), slow());
    tokio::time::sleep(Duration::from_millis(150)).await;
    let started = Instant::now();
    assert_eq!(fetch(addr, "app.test", "GET", "/", "", b"").await.2, "app one");
    assert!(started.elapsed() > Duration::from_millis(200), "there was no room before one finished");
    assert_eq!((a.await.unwrap().as_str(), b.await.unwrap().as_str()), ("slow one", "slow one"));
}

#[tokio::test]
async fn visitors_who_arrive_together_when_there_is_room_for_one_are_all_served_in_turn() {
    let (_proxy, addr, _) = limited_proxy(limits(1, 60_000, 60_000)).await;
    let visitors: Vec<_> = (0..10)
        .map(|_| {
            tokio::spawn(async move {
                let mut s = TcpStream::connect(addr).await.unwrap();
                tokio::time::sleep(Duration::from_millis(10)).await; // the request comes a little later
                let _ = s.write_all(b"GET / HTTP/1.1\r\nHost: app.test\r\nConnection: close\r\n\r\n").await;
                let mut answer = String::new();
                let _ = s.read_to_string(&mut answer).await;
                answer.ends_with("app one")
            })
        })
        .collect();
    for v in visitors {
        assert!(v.await.unwrap(), "closed to make room for the next before it could ask for anything");
    }
}

/// A connection on which this visitor, behind a proxy on this machine, has asked for `/`.
async fn ask_as(addr: SocketAddr, host: &str, visitor: &str) -> TcpStream {
    let mut s = connect_one_of_many(addr).await;
    s.write_all(format!("GET / HTTP/1.1\r\nHost: {host}\r\nX-Forwarded-For: {visitor}\r\n\r\n").as_bytes()).await.unwrap();
    s
}

fn from(visitor: &str) -> String {
    format!("X-Forwarded-For: {visitor}\r\n")
}

#[tokio::test]
async fn an_app_that_never_answers_gets_503s_and_does_not_affect_another() {
    let place = Duration::from_millis(300);
    let (proxy, addr, _) = limited_proxy(Limits { place, ..Limits::default() }).await;
    proxy.trust_local_forwarding(true);
    proxy.set_hosts(hosts(&[("app.test", 1), ("stuck.test", 2)]));
    let stuck = Upstream::new(2, spawn_stuck_app().await);
    proxy.set_upstream(2, Some(stuck.clone()), None);
    let mut waiting = Vec::new();
    let ask = |n: usize, visitor: &'static str| async move {
        let mut asked = Vec::new();
        for _ in 0..n {
            asked.push(ask_as(addr, "stuck.test", visitor).await);
        }
        asked
    };
    let in_flight = |n: usize| {
        let stuck = stuck.clone();
        async move {
            while stuck.inflight() < n {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        }
    };

    // One visitor can only take half of what the app can do, so that others still reach it.
    waiting.extend(ask(MAX_IN_FLIGHT / 2, "192.0.2.1").await);
    in_flight(MAX_IN_FLIGHT / 2).await;
    let asked = Instant::now();
    let (code, head, body) = fetch(addr, "stuck.test", "GET", "/", &from("192.0.2.1"), b"").await;
    assert_eq!(code, 429, "{body}");
    assert!(asked.elapsed() >= place, "it waits for a place first");
    assert!(head.contains("retry-after: 1") && body.contains("from your address"), "{head} {body}");
    assert_eq!(fetch(addr, "app.test", "GET", "/", &from("192.0.2.1"), b"").await.0, 200, "the share is per app");
    waiting.extend(ask(MAX_IN_FLIGHT / 2, "192.0.2.2").await);
    in_flight(MAX_IN_FLIGHT).await;

    let asked = Instant::now();
    let (code, head, body) = fetch(addr, "stuck.test", "GET", "/", &from("192.0.2.3"), b"").await;
    assert_eq!(code, 503, "{body}");
    assert!(asked.elapsed() >= place, "this one too");
    assert!(head.contains("retry-after: 1") && body.contains("too many requests"), "{head} {body}");
    assert_eq!(stuck.inflight(), MAX_IN_FLIGHT, "a refused request is not counted");
    let snap = snap_of(&proxy, 2);
    assert_eq!((snap.s5xx, snap.limited), (1, 1), "but it is recorded");
    assert!(snap.quantile_ms(1.0).unwrap() < 100.0, "the time it waited does not make the app look slow");
    assert_eq!(fetch(addr, "app.test", "GET", "/", &from("192.0.2.3"), b"").await.0, 200, "the other app is fine");

    // Visitors who give up make room again.
    drop(waiting);
    assert!(stuck.wait_drained(Duration::from_secs(2)).await);
    assert_eq!(stuck.requests_of.visitors(), 0);
}

/// Over HTTP/2 one browser asks for a whole page of pictures at once, and it shows a broken picture
/// for each one that is refused.
#[tokio::test]
async fn a_page_with_more_pictures_than_one_visitor_may_ask_for_at_once_loads_completely() {
    let (proxy, addr, _) = limited_proxy(Limits::default()).await;
    proxy.trust_local_forwarding(true);
    proxy.set_hosts(hosts(&[("gallery.test", 2)]));
    // Answers `/` only once the gate is open, and counts how many it is working on.
    let (gate, now, most) = (Arc::new(tokio::sync::Semaphore::new(0)), Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
    let picture = {
        let (gate, now, most) = (gate.clone(), now.clone(), most.clone());
        move || async move {
            most.fetch_max(now.fetch_add(1, Ordering::SeqCst) + 1, Ordering::SeqCst);
            let _open = gate.acquire().await;
            now.fetch_sub(1, Ordering::SeqCst);
            "picture"
        }
    };
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let up = Upstream::new(2, listener.local_addr().unwrap().port());
    let listener = listener.tap_io(|s| {
        let _ = s.set_zero_linger(); // see connect_one_of_many
    });
    tokio::spawn(async move { axum::serve(listener, Router::new().route("/", get(picture)).route("/quick", get(|| async { "quick" }))).await.unwrap() });
    proxy.set_upstream(2, Some(up.clone()), None);

    let mut page = Vec::new();
    for _ in 0..150 {
        page.push(ask_as(addr, "gallery.test", "192.0.2.1").await);
    }
    while now.load(Ordering::SeqCst) < MAX_IN_FLIGHT / 2 {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    // None of them has been answered, and somebody else is served all the same.
    let somebody_else = from("192.0.2.2");
    let other = fetch(addr, "gallery.test", "GET", "/quick", &somebody_else, b"");
    let other = tokio::time::timeout(Duration::from_secs(2), other).await.expect("has to wait behind the others");
    assert_eq!((other.0, other.2.as_str()), (200, "quick"));
    assert_eq!(now.load(Ordering::SeqCst), MAX_IN_FLIGHT / 2);

    gate.add_permits(150);
    for s in &mut page {
        let mut start = [0u8; 12];
        s.read_exact(&mut start).await.unwrap();
        assert_eq!(String::from_utf8_lossy(&start), "HTTP/1.1 200", "a broken picture");
    }
    assert_eq!(most.load(Ordering::SeqCst), MAX_IN_FLIGHT / 2, "never more than that at once");
    drop(page);
    assert!(up.wait_drained(Duration::from_secs(2)).await);
}

#[tokio::test]
async fn while_a_request_waits_for_a_place_no_time_runs_and_a_deploy_waits_too() {
    let answer = Duration::from_millis(300);
    let (proxy, addr, up) = limited_proxy(Limits { answer, ..Limits::default() }).await;
    let ip = "127.0.0.1".parse().unwrap();
    let theirs: Vec<_> = (0..MAX_IN_FLIGHT / 2).map_while(|_| up.requests_of.take(ip, MAX_IN_FLIGHT / 2)).collect();
    let waiting = tokio::spawn(async move { fetch(addr, "app.test", "POST", "/len", "", b"hello").await });
    let mut leaves = connect_one_of_many(addr).await;
    leaves.write_all(b"GET / HTTP/1.1\r\nHost: app.test\r\n\r\n").await.unwrap();
    tokio::time::sleep(answer * 2).await;
    assert!(!waiting.is_finished());
    assert_eq!(up.inflight(), 2, "otherwise a deploy would stop the app they are waiting for");

    drop(leaves);
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(up.inflight(), 1, "a visitor who leaves does not wait any longer");

    drop(theirs);
    let (code, _, body) = waiting.await.unwrap();
    assert_eq!((code, body.as_str()), (200, "5"), "the app had its full time to answer");
    assert!(snap_of(&proxy, 1).quantile_ms(1.0).unwrap() < answer.as_secs_f64() * 1e3, "and is not called slow");
    assert!(up.wait_drained(Duration::from_secs(1)).await);
    assert_eq!((up.requests_of.visitors(), up.requests.available_permits(), up.waiting.available_permits()), (0, MAX_IN_FLIGHT, MAX_WAITING));
}

/// What a future has come to by now, if it is done.
pub(crate) fn ready<F: Future>(f: &mut Pin<Box<F>>) -> Option<F::Output> {
    match f.as_mut().poll(&mut Context::from_waker(std::task::Waker::noop())) {
        Poll::Ready(output) => Some(output),
        Poll::Pending => None,
    }
}

#[tokio::test]
async fn visitors_wait_behind_their_own_requests_first_and_only_so_many_wait() {
    let up = Upstream::new(1, 1);
    let ask = |visitor: u8| Box::pin(InflightGuard::new(&up, IpAddr::from([192, 0, 2, visitor]), None, Duration::from_secs(60)));
    let mut served: Vec<_> = (0..MAX_IN_FLIGHT / 2).map(|_| ready(&mut ask(1)).unwrap().unwrap()).collect();
    let mut greedy: Vec<_> = (0..MAX_WAITING).map(|_| ask(1)).collect();
    assert!(greedy.iter_mut().all(|f| ready(f).is_none()));
    assert_eq!(ready(&mut ask(1)).unwrap().err(), Some(Full::Visitor), "at once, if that many wait already");

    // Others do not notice any of that.
    served.extend((0..MAX_IN_FLIGHT / 2).map(|_| ready(&mut ask(2)).unwrap().unwrap()));
    let mut others: Vec<_> = (0..MAX_WAITING).map(|n| ask(3 + (n * 2 / MAX_IN_FLIGHT) as u8)).collect();
    assert!(others.iter_mut().all(|f| ready(f).is_none()), "the app has as much to do as it may have");
    assert_eq!(ready(&mut ask(99)).unwrap().err(), Some(Full::App), "at once, if that many wait already");

    // A greedy visitor's request ends. The place goes to whoever waited for the app, not to them.
    served.swap_remove(0);
    assert!(ready(&mut others[0]).is_some_and(|r| r.is_ok()) && ready(&mut greedy[0]).is_none());

    drop((served, greedy, others));
    assert_eq!((up.inflight(), up.requests_of.visitors(), up.requests.available_permits(), up.waiting.available_permits()), (0, 0, MAX_IN_FLIGHT, MAX_WAITING));
}

#[tokio::test]
async fn one_visitor_gets_half_of_the_websockets_and_event_streams_of_an_app() {
    let up = Upstream::new(1, 1);
    let streams = || MAX_STREAMS - up.streams.available_permits();
    let open = async |ip: &str| {
        let mut guard = InflightGuard::new(&up, ip.parse().unwrap(), None, Duration::ZERO).await.ok()?;
        guard.mark_stream();
        Some(guard)
    };
    let mut held = Vec::new();
    while let Some(guard) = open("192.0.2.1").await {
        held.push(guard);
    }
    assert_eq!(streams(), MAX_STREAMS / 2);
    assert_eq!(held.len(), MAX_STREAMS / 2 + MAX_IN_FLIGHT / 2, "the rest counts as requests in flight, until that share is used up too");
    let other = open("192.0.2.2").await;
    assert!(other.is_some() && streams() == MAX_STREAMS / 2 + 1, "there is room for another visitor");
    drop((held, other));
    assert_eq!((up.inflight(), streams(), up.requests_of.visitors(), up.streams_of.visitors()), (0, 0, 0, 0));
}

#[tokio::test]
async fn one_address_gets_a_share_of_the_connections_and_its_own_idle_ones_make_room() {
    let (proxy, one, _) = limited_proxy(Limits { connections: (4, 2), ..limits(4, 60_000, 60_000) }).await;
    let other = spawn_proxy_on(&proxy, "[::1]:0").await;
    let mut neighbour = TcpStream::connect(other).await.unwrap(); // idle longest of all
    tokio::time::sleep(Duration::from_millis(100)).await;
    let mut idle = TcpStream::connect(one).await.unwrap();
    let slow = || tokio::spawn(async move { fetch(one, "app.test", "GET", "/slow", "", b"").await.2 });
    let a = slow();
    tokio::time::sleep(Duration::from_millis(100)).await;
    let b = slow();
    assert!(closed_after(&mut idle).await < Duration::from_millis(300), "their own idle connection makes room");

    // Both of theirs are in use now.
    let mut third = TcpStream::connect(one).await.unwrap();
    assert!(closed_after(&mut third).await < Duration::from_millis(300), "refused, not left waiting");
    assert_eq!(fetch(other, "app.test", "GET", "/", "", b"").await.0, 200, "another visitor gets in");
    neighbour.write_all(b"GET / HTTP/1.1\r\nHost: app.test\r\nConnection: close\r\n\r\n").await.unwrap();
    let mut answer = String::new();
    neighbour.read_to_string(&mut answer).await.unwrap();
    assert!(answer.ends_with("app one"), "and nobody else's connection was closed: {answer}");
    assert_eq!((a.await.unwrap().as_str(), b.await.unwrap().as_str()), ("slow one", "slow one"));
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(proxy.connections.free(), (4, 0));
}

#[tokio::test]
async fn visitors_behind_a_local_proxy_are_told_apart() {
    let (proxy, addr, _) = limited_proxy(Limits { connections: (100, 2), ..limits(100, 60_000, 60_000) }).await;
    proxy.trust_local_forwarding(true);
    proxy.set_hosts(hosts(&[("app.test", 1), ("stuck.test", 2)]));
    let stuck = Upstream::new(2, spawn_stuck_app().await);
    proxy.set_upstream(2, Some(stuck.clone()), None);
    let _held = (ask_as(addr, "stuck.test", "192.0.2.1").await, ask_as(addr, "stuck.test", "192.0.2.1").await);
    while stuck.inflight() < 2 {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(fetch(addr, "app.test", "GET", "/", &from("192.0.2.1"), b"").await.0, 429, "two connections are this visitor's share");
    for n in 2..12 {
        assert_eq!(fetch(addr, "app.test", "GET", "/", &from(&format!("192.0.2.{n}")), b"").await.0, 200, "all from 127.0.0.1, but not one visitor");
    }
    assert_eq!(proxy.connections.free().1, 1, "only who is being served is remembered");
}

#[tokio::test]
async fn the_dashboards_own_port_has_connections_that_visitors_of_apps_cannot_take() {
    let proxy = Proxy::with_limits("http", Limits { dashboard: (1, 1), ..limits(2, 60_000, 60_000) });
    let addr = spawn_proxy(&proxy).await;
    proxy.set_hosts(hosts(&[("ws.test", 1)]));
    proxy.set_upstream(1, Some(Upstream::new(1, spawn_echo_upgrade().await)), None);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let dashboard = listener.local_addr().unwrap();
    tokio::spawn(proxy.clone().serve_router(listener, Router::new().route("/", get(|| async { "dashboard" })), std::future::pending()));

    let _taken = (open_tunnel(addr, "ws.test").await, open_tunnel(addr, "ws.test").await);
    let mut owner = TcpStream::connect(dashboard).await.unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;
    // This visitor waits, and must not get the owner's idle connection closed.
    let mut visitor = TcpStream::connect(addr).await.unwrap();
    visitor.write_all(b"GET / HTTP/1.1\r\nHost: ws.test\r\n\r\n").await.unwrap();
    tokio::time::sleep(Duration::from_millis(200)).await;
    owner.write_all(b"GET / HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n").await.unwrap();
    let mut answer = String::new();
    tokio::time::timeout(Duration::from_secs(5), owner.read_to_string(&mut answer)).await.expect("the owner has to wait").unwrap();
    assert!(answer.ends_with("dashboard"), "{answer}");
    for _ in 0..3 {
        assert_eq!(fetch(dashboard, "x", "GET", "/", "", b"").await.2, "dashboard");
    }
}

/// An app that agrees to an upgrade, then does not close its side, and reads only if told to.
async fn spawn_clingy_app(reads: bool) -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        loop {
            let (mut s, _) = listener.accept().await.unwrap();
            tokio::spawn(async move {
                let _ = s.read(&mut [0u8; 1024]).await;
                s.write_all(b"HTTP/1.1 101 Switching Protocols\r\nConnection: Upgrade\r\nUpgrade: x\r\n\r\n").await.unwrap();
                while reads && s.read(&mut [0u8; 1024]).await.is_ok_and(|n| n > 0) {}
                std::future::pending::<()>().await;
            });
        }
    });
    port
}

#[tokio::test]
async fn a_websocket_ends_soon_after_the_visitor_leaves_even_if_the_app_does_not_close_it() {
    for reads in [true, false] {
        let proxy = Proxy::with_limits("http", limits(10, 300, 300));
        let addr = spawn_proxy(&proxy).await;
        proxy.set_hosts(hosts(&[("ws.test", 1)]));
        let up = Upstream::new(1, spawn_clingy_app(reads).await);
        proxy.set_upstream(1, Some(up.clone()), None);
        let mut visitor = open_tunnel(addr, "ws.test").await;
        if !reads {
            // More than fits on the way to the app, so the proxy is stuck with some of it.
            let fill = vec![0u8; 64 * 1024];
            while tokio::time::timeout(Duration::from_millis(100), visitor.write_all(&fill)).await.is_ok() {}
        }
        drop(visitor);
        assert!(up.wait_drained(Duration::from_secs(3)).await, "app that reads: {reads}");
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(proxy.connections.free(), (10, 0));
    }
}

#[tokio::test]
async fn an_event_stream_ends_after_the_visitor_leaves_even_if_they_sent_something_first() {
    let (proxy, addr, _) = limited_proxy(limits(10, 300, 300)).await;
    let events = Router::new().route("/", get(|| async { ([(CONTENT_TYPE, "text/event-stream")], Body::new(Endless)) }));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let up = Upstream::new(3, listener.local_addr().unwrap().port());
    tokio::spawn(async move { axum::serve(listener, events).await.unwrap() });
    proxy.set_hosts(hosts(&[("sse.test", 3)]));
    proxy.set_upstream(3, Some(up.clone()), None);
    let mut s = TcpStream::connect(addr).await.unwrap();
    s.write_all(b"GET / HTTP/1.1\r\nHost: sse.test\r\n\r\n").await.unwrap();
    let _ = s.read(&mut [0u8; 1024]).await.unwrap();
    for _ in 0..3 {
        s.write_all(b"x").await.unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(up.inflight(), 1, "they are still listening");
    drop(s);
    assert!(up.wait_drained(Duration::from_secs(2)).await);
}

#[tokio::test]
async fn the_time_an_app_has_to_answer_does_not_include_the_upload() {
    let (proxy, addr, _) = limited_proxy(Limits { answer: Duration::from_millis(300), ..limits(10, 5_000, 5_000) }).await;
    let post = |host: &str| format!("POST /len HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\nContent-Length: 8\r\n\r\n");
    let mut s = TcpStream::connect(addr).await.unwrap();
    s.write_all(post("app.test").as_bytes()).await.unwrap();
    for _ in 0..8 {
        tokio::time::sleep(Duration::from_millis(100)).await;
        s.write_all(b"x").await.unwrap();
    }
    let mut answer = String::new();
    s.read_to_string(&mut answer).await.unwrap();
    assert!(answer.starts_with("HTTP/1.1 200") && answer.ends_with('8'), "{answer}");

    // The limit still holds for the app: with the body, without one, and if it never takes it all.
    proxy.set_hosts(hosts(&[("stuck.test", 2)]));
    proxy.set_upstream(2, Some(Upstream::new(2, spawn_stuck_app().await)), None);
    for body in [0, 8, 32 << 20] {
        let (mut read, mut write) = TcpStream::connect(addr).await.unwrap().into_split();
        let started = Instant::now();
        let upload = tokio::spawn(async move {
            let _ = write.write_all(format!("POST / HTTP/1.1\r\nHost: stuck.test\r\nContent-Length: {body}\r\n\r\n").as_bytes()).await;
            let _ = write.write_all(&vec![0u8; body]).await;
            write
        });
        let mut answer = [0u8; 12];
        tokio::time::timeout(Duration::from_secs(5), read.read_exact(&mut answer)).await.expect("the app may take for ever").unwrap();
        assert_eq!(&answer, b"HTTP/1.1 504", "a body of {body}");
        assert!((250..2_000).contains(&started.elapsed().as_millis()), "{:?}", started.elapsed());
        upload.abort();
    }
}

#[tokio::test]
async fn closing_a_listener_also_ends_its_keep_alive_connections() {
    let (proxy, _, _) = limited_proxy(limits(10, 60_000, 60_000)).await;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(proxy.clone().serve_project(1, listener, std::future::pending()));
    let mut visitor = TcpStream::connect(addr).await.unwrap();
    visitor.write_all(b"GET / HTTP/1.1\r\nHost: x\r\n\r\n").await.unwrap();
    let _ = visitor.read(&mut [0u8; 1024]).await.unwrap();
    let slow = tokio::spawn(async move { fetch(addr, "x", "GET", "/slow", "", b"").await.2 });
    tokio::time::sleep(Duration::from_millis(100)).await;
    server.abort();
    assert!(closed_after(&mut visitor).await < Duration::from_millis(300), "it would go on reaching this project");
    assert_eq!(slow.await.unwrap(), "slow one", "a request that is being served is finished first");
}

#[tokio::test]
async fn websockets_and_event_streams_outlive_the_timeouts_and_are_not_requests_in_flight() {
    let (proxy, addr, _) = limited_proxy(limits(1_000, 200, 200)).await;
    let events = Router::new().route("/", get(|| async { ([(CONTENT_TYPE, "text/event-stream")], Body::new(Endless)) }));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let sse = Upstream::new(3, listener.local_addr().unwrap().port());
    let listener = listener.tap_io(|s| {
        let _ = s.set_zero_linger();
    });
    tokio::spawn(async move { axum::serve(listener, events).await.unwrap() });
    let ws = Upstream::new(2, spawn_echo_upgrade().await);
    proxy.set_hosts(hosts(&[("ws.test", 2), ("sse.test", 3)]));
    proxy.set_upstream(2, Some(ws.clone()), None);
    proxy.set_upstream(3, Some(sse.clone()), None);

    // More of each than there may be requests in flight.
    let mut tunnels = Vec::new();
    let mut streams = Vec::new();
    for _ in 0..MAX_IN_FLIGHT + 5 {
        tunnels.push(open_tunnel(addr, "ws.test").await);
        let mut s = connect_one_of_many(addr).await;
        s.write_all(b"GET / HTTP/1.1\r\nHost: sse.test\r\n\r\n").await.unwrap();
        let mut start = [0u8; 12];
        s.read_exact(&mut start).await.unwrap();
        assert_eq!(&start, b"HTTP/1.1 200");
        streams.push(s);
    }
    assert_eq!((ws.inflight(), sse.inflight()), (MAX_IN_FLIGHT + 5, MAX_IN_FLIGHT + 5), "a drain still waits for them");

    tokio::time::sleep(Duration::from_millis(700)).await;
    assert!(echoes(&mut tunnels[0]).await, "a quiet WebSocket is left alone");
    let still_open = tokio::time::timeout(Duration::from_millis(100), closed_after(&mut streams[0])).await.is_err();
    assert!(still_open, "so is a quiet event stream");

    drop((tunnels, streams));
    assert!(ws.wait_drained(Duration::from_secs(2)).await && sse.wait_drained(Duration::from_secs(2)).await);
    assert_eq!((ws.streams.available_permits(), sse.streams.available_permits()), (MAX_STREAMS, MAX_STREAMS));
}

/// A body that says nothing and never ends.
struct Endless;

impl HttpBody for Endless {
    type Data = bytes::Bytes;
    type Error = std::convert::Infallible;
    fn poll_frame(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
        Poll::Pending
    }
}

#[tokio::test]
async fn a_websocket_counts_as_a_connection_until_it_closes() {
    let proxy = Proxy::with_limits("http", limits(1, 60_000, 60_000));
    let addr = spawn_proxy(&proxy).await;
    proxy.set_hosts(hosts(&[("ws.test", 1), ("app.test", 2)]));
    proxy.set_upstream(1, Some(Upstream::new(1, spawn_echo_upgrade().await)), None);
    proxy.set_upstream(2, Some(Upstream::new(2, spawn_app("one").await)), None);
    let mut ws = open_tunnel(addr, "ws.test").await;
    let visitor = tokio::spawn(async move { fetch(addr, "app.test", "GET", "/", "", b"").await.0 });
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(!visitor.is_finished(), "the only connection is taken");
    assert!(echoes(&mut ws).await, "and an open WebSocket is never closed to make room");
    drop(ws);
    assert_eq!(visitor.await.unwrap(), 200);
}

#[tokio::test]
async fn shutting_down_finishes_requests_and_closes_idle_connections() {
    let proxy = Proxy::new("http");
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let server = tokio::spawn(proxy.clone().serve(listener, async { stopped.await.unwrap() }));
    let other = spawn_proxy(&proxy).await;
    proxy.set_hosts(hosts(&[("app.test", 1)]));
    proxy.set_upstream(1, Some(Upstream::new(1, spawn_app("one").await)), None);

    let mut idle = TcpStream::connect(addr).await.unwrap();
    let mut elsewhere = TcpStream::connect(other).await.unwrap();
    let slow = tokio::spawn(async move { fetch(addr, "app.test", "GET", "/slow", "", b"").await.2 });
    tokio::time::sleep(Duration::from_millis(150)).await;
    stop.send(()).unwrap();
    assert!(closed_after(&mut idle).await < Duration::from_millis(300));
    assert!(TcpStream::connect(addr).await.is_err(), "no new connections");
    assert!(!server.is_finished(), "a request is still being served");
    assert_eq!(slow.await.unwrap(), "slow one");
    tokio::time::timeout(Duration::from_secs(2), server).await.expect("done once the last request is").unwrap().unwrap();
    // Another listener's connections are not affected.
    elsewhere.write_all(b"GET / HTTP/1.1\r\nHost: app.test\r\nConnection: close\r\n\r\n").await.unwrap();
    let mut answer = String::new();
    elsewhere.read_to_string(&mut answer).await.unwrap();
    assert!(answer.ends_with("app one"), "{answer}");
}

#[tokio::test]
async fn a_request_head_far_over_64_kb_is_refused() {
    let (_proxy, addr, _) = limited_proxy(Limits::default()).await;
    let padding = |n: usize| format!("X-Big: {}\r\n", "a".repeat(n));
    assert_eq!(fetch(addr, "app.test", "GET", "/", &padding(60_000), b"").await.0, 200);
    let mut s = TcpStream::connect(addr).await.unwrap();
    // The server may answer and close before all of this is sent.
    let _ = s.write_all(format!("GET / HTTP/1.1\r\nHost: app.test\r\n{}\r\n", padding(200_000)).as_bytes()).await;
    let mut answer = Vec::new();
    let _ = s.read_to_end(&mut answer).await;
    assert!(answer.is_empty() || answer.starts_with(b"HTTP/1.1 431"), "{}", String::from_utf8_lossy(&answer));
}

#[tokio::test]
async fn the_dashboard_is_served_under_the_same_limits_and_sees_who_is_asking() {
    use axum::extract::ConnectInfo;
    let (proxy, _, _) = limited_proxy(limits(100, 300, 300)).await;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let router = Router::new()
        .route("/", get(|ConnectInfo(peer): ConnectInfo<SocketAddr>| async move { peer.ip().to_string() }))
        .route("/login", post(|body: String| async move { body }));
    tokio::spawn(proxy.serve_router(listener, router, std::future::pending()));
    assert_eq!(fetch(addr, "x", "GET", "/", "", b"").await.2, "127.0.0.1");
    assert_eq!(fetch(addr, "x", "POST", "/login", "", b"hello").await.2, "hello");
}

#[tokio::test]
async fn slow_sign_ins_cannot_keep_others_out_of_the_dashboard() {
    let (proxy, _, _) = limited_proxy(limits(1_000, 2_000, 60_000)).await;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let router = Router::new().route("/", get(|| async { "dashboard" })).route("/login", post(|body: String| async move { body }));
    tokio::spawn(proxy.serve_router(listener, router, std::future::pending()));

    // More than there are places, each sending another byte again and again and never finishing.
    let started = Instant::now();
    let mut stuck = Vec::new();
    for _ in 0..MAX_IN_FLIGHT + 20 {
        let (read, mut write) = tokio::io::split(connect_one_of_many(addr).await);
        write.write_all(format!("POST /login HTTP/1.1\r\nHost: x\r\n{}Content-Length: 1000\r\n\r\n", from("192.0.2.1")).as_bytes()).await.unwrap();
        tokio::spawn(async move {
            while write.write_all(b"x").await.is_ok() {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        });
        stuck.push(read);
    }
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(started.elapsed() < Duration::from_millis(1_900), "this machine is too slow for this test");
    assert_eq!(fetch(addr, "x", "GET", "/", &from("192.0.2.1"), b"").await.0, 429, "that visitor has to wait");
    assert_eq!(fetch(addr, "x", "GET", "/", &from("192.0.2.2"), b"").await.2, "dashboard", "nobody else does");
    assert_eq!(fetch(addr, "x", "POST", "/login", &from("192.0.2.2"), b"hello").await.2, "hello");

    // And not for long: the whole body has to come within the time for a request head.
    let all_gone = async {
        for s in &mut stuck {
            let mut buf = [0u8; 1024];
            while !matches!(s.read(&mut buf).await, Ok(0) | Err(_)) {}
        }
    };
    tokio::time::timeout(Duration::from_secs(5), all_gone).await.expect("a byte now and then buys no more time");
    assert_eq!(fetch(addr, "x", "GET", "/", &from("192.0.2.1"), b"").await.2, "dashboard");
}

#[tokio::test]
async fn a_reader_that_knows_the_sender_can_give_a_long_body_its_time_but_not_a_silent_one() {
    let (proxy, _, _) = limited_proxy(limits(100, 1_000, 60_000)).await;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let router = Router::new().route("/login", post(|body: String| async move { body })).route(
        "/upload",
        post(|axum::Extension(long): axum::Extension<LongBody>, body: Body| async move {
            long.allow();
            axum::body::to_bytes(body, 100).await.map_or(0, |b| b.len()).to_string()
        }),
    );
    tokio::spawn(proxy.serve_router(listener, router, std::future::pending()));

    // A byte every 200 ms for 2.4 s, and then silence: how each ends, and after how long.
    let send = |path: &'static str, bytes: usize| async move {
        let (mut read, mut write) = tokio::io::split(TcpStream::connect(addr).await.unwrap());
        let started = Instant::now();
        write.write_all(format!("POST {path} HTTP/1.1\r\nHost: x\r\nConnection: close\r\nContent-Length: 12\r\n\r\n").as_bytes()).await.unwrap();
        tokio::spawn(async move {
            for _ in 0..bytes {
                let _ = write.write_all(b"x").await;
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
            tokio::time::sleep(Duration::from_secs(20)).await;
        });
        let mut answer = Vec::new();
        let _ = tokio::time::timeout(Duration::from_secs(10), read.read_to_end(&mut answer)).await.expect("it ends");
        (String::from_utf8_lossy(&answer).into_owned(), started.elapsed())
    };
    let ((long, _), (silent, after), (form, soon)) = tokio::join!(send("/upload", 12), send("/upload", 3), send("/login", 12));
    assert!(long.starts_with("HTTP/1.1 200") && long.ends_with("12"), "{long}");
    assert!(silent.is_empty() && after >= Duration::from_millis(1_200), "{after:?} {silent}");
    assert!(form.is_empty() && soon < Duration::from_millis(2_000), "{soon:?} {form}");
}

// ---- the dashboard's session cookie ----

#[test]
fn only_the_session_cookie_is_removed_and_the_rest_is_untouched() {
    let strip = |cookies: &[&[u8]]| {
        let mut h = HeaderMap::new();
        for c in cookies {
            h.append("cookie", HeaderValue::from_bytes(c).unwrap());
        }
        strip_session_cookie(&mut h);
        h.get_all("cookie").iter().map(|v| v.as_bytes().to_vec()).collect::<Vec<_>>()
    };
    let none: Vec<Vec<u8>> = vec![];
    assert_eq!(strip(&[b"rhinoserve_session=abc"]), none, "nothing left: no header");
    assert_eq!(strip(&[b" rhinoserve_session=abc ; "]), none);
    assert_eq!(strip(&[b"a=1; rhinoserve_session=abc; b=2"]), [b"a=1; b=2"]);
    assert_eq!(strip(&[b"rhinoserve_session=abc; b=2"]), [b"b=2"]);
    assert_eq!(strip(&[b"a=1; rhinoserve_session=abc"]), [b"a=1"]);
    assert_eq!(strip(&[b"rhinoserve_session=x;rhinoserve_session=y;a=1"]), [b"a=1"], "every copy of it");
    assert_eq!(strip(&[b"rhinoserve_session =abc; b=2"]), [b"b=2"], "a lenient app would read this one too");
    // Anything else stays as it came, odd spacing, quotes, `=` and non-ASCII bytes included.
    for same in [&b"a=1;b=2;  c=\"x y\"; d=e=f=="[..], b"xrhinoserve_session=1; rhinoserve_session2=2", b"note=rhinoserve_session", b"RHINOSERVE_SESSION=1", b"n\xc3\xa9=\xff\xfe;;", b""] {
        assert_eq!(strip(&[same]), [same]);
    }
    assert_eq!(strip(&[b"a=\xff;  rhinoserve_session=abc;;  b=\"2\""]), [b"a=\xff;;  b=\"2\""]);
    // Several headers: each is looked at, and the order is kept.
    assert_eq!(strip(&[b"a=1", b"rhinoserve_session=abc", b"b=2; rhinoserve_session=abc", b"c=3"]), [b"a=1", b"b=2", b"c=3"]);
}

#[test]
fn an_app_cannot_set_the_session_cookie() {
    let mut h = HeaderMap::new();
    for c in ["a=1; Path=/", "rhinoserve_session=evil; Path=/", " rhinoserve_session = evil", "=rhinoserve_session=evil", "rhinoserve_session=; Max-Age=0", "b=rhinoserve_session", "rhinoserve_session2=ok"] {
        h.append("set-cookie", c.parse().unwrap());
    }
    strip_session_set_cookie(&mut h);
    let left: Vec<_> = h.get_all("set-cookie").iter().map(|v| v.to_str().unwrap()).collect();
    assert_eq!(left, ["a=1; Path=/", "b=rhinoserve_session", "rhinoserve_session2=ok"]);
}

#[tokio::test]
async fn apps_never_see_or_set_the_session_cookie_but_the_dashboard_does() {
    let app = Router::new().route("/", get(|h: HeaderMap| async move {
        let seen: Vec<_> = h.get_all("cookie").iter().map(|v| v.to_str().unwrap().to_string()).collect();
        ([("set-cookie", "rhinoserve_session=new")], [("set-cookie2", "x")], format!("{seen:?}"))
    }));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let proxy = Proxy::new("http");
    let addr = spawn_proxy(&proxy).await;
    proxy.set_hosts(hosts(&[("app.test", 1), ("dash.test", DASHBOARD)]));
    proxy.set_upstream(1, Some(Upstream::new(1, port)), None);
    proxy.set_upstream(DASHBOARD, Some(Upstream::new(0, port)), None);
    let fixed = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let fixed_addr = fixed.local_addr().unwrap();
    tokio::spawn(proxy.clone().serve_project(1, fixed, std::future::pending()));

    let cookies = "Cookie: theme=dark; rhinoserve_session=secret\r\nCookie: rhinoserve_session=secret\r\nCookie: cart=7\r\n";
    for at in [addr, fixed_addr] {
        let (_, head, body) = fetch(at, "app.test", "GET", "/", cookies, b"").await;
        assert_eq!(body, r#"["theme=dark", "cart=7"]"#);
        assert!(!head.contains("rhinoserve_session"), "{head}");
    }
    assert_eq!(fetch(addr, "app.test", "GET", "/", "Cookie: rhinoserve_session=secret\r\n", b"").await.2, "[]");
    let (_, head, body) = fetch(addr, "dash.test", "GET", "/", cookies, b"").await;
    assert_eq!(body, r#"["theme=dark; rhinoserve_session=secret", "rhinoserve_session=secret", "cart=7"]"#);
    assert!(head.contains("set-cookie: rhinoserve_session=new"), "{head}");
}
