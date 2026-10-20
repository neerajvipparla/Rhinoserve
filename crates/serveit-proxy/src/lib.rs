//! Host-routed reverse proxy: the one front door for every app.
//!
//! A deploy never changes a public port. It changes a route: `host -> project -> upstream`.
//! [`Proxy::set_upstream`] swaps the upstream atomically; the old [`Upstream`] counts its
//! in-flight requests so the deploy pipeline can wait for them to finish before stopping it.
//!
//! Status codes: 404 unknown host, 503 project has no live release, 502 upstream refused or
//! failed, 504 upstream sent no response headers in time, 429 over the rate limit.

use axum::Router;
use axum::body::Body;
use axum::extract::{ConnectInfo, Request, State};
use axum::http::header::{
    CONNECTION, CONTENT_TYPE, HOST, HeaderMap, HeaderName, HeaderValue, RETRY_AFTER, UPGRADE,
};
use axum::http::{StatusCode, Uri, Version};
use axum::response::{IntoResponse, Response};
use http_body::{Body as HttpBody, Frame, SizeHint};
use hyper_util::client::legacy::Client;
use hyper_util::client::legacy::connect::HttpConnector;
use hyper_util::rt::{TokioExecutor, TokioIo};
use pin_project_lite::pin_project;
use serveit_core::models::RateLimit;
use std::collections::HashMap;
use std::future::Future;
use std::net::{IpAddr, SocketAddr};
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};
use tokio::net::TcpListener;

/// Pseudo project id for the dashboard itself, so it can be reached on its own hostname.
pub const DASHBOARD: i64 = 0;

/// How long an upstream may take to send response headers.
const RESPONSE_TIMEOUT: Duration = Duration::from_secs(120);
const BUCKET_EVICT_ABOVE: usize = 10_000;
const BUCKET_IDLE: Duration = Duration::from_secs(120);

/// One running copy of a release, as the proxy sees it.
pub struct Upstream {
    /// The deploy id.
    pub instance: i64,
    pub port: u16,
    inflight: AtomicUsize,
}

impl Upstream {
    pub fn new(instance: i64, port: u16) -> Arc<Self> {
        Arc::new(Self { instance, port, inflight: AtomicUsize::new(0) })
    }

    pub fn inflight(&self) -> usize {
        self.inflight.load(Ordering::SeqCst)
    }

    /// Wait until no request (or upgraded connection) is using this upstream. Returns whether
    /// it drained before `timeout`.
    pub async fn wait_drained(&self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        while self.inflight() > 0 {
            if Instant::now() >= deadline {
                return false;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        true
    }
}

/// Held for as long as a request is being served from an upstream: through the response body,
/// or for the whole life of an upgraded (WebSocket) connection.
struct InflightGuard(Arc<Upstream>);

impl InflightGuard {
    fn new(up: &Arc<Upstream>) -> Self {
        up.inflight.fetch_add(1, Ordering::SeqCst);
        Self(up.clone())
    }
}

impl Drop for InflightGuard {
    fn drop(&mut self) {
        self.0.inflight.fetch_sub(1, Ordering::SeqCst);
    }
}

pin_project! {
    struct GuardedBody<B> {
        #[pin]
        inner: B,
        _guard: InflightGuard,
    }
}

impl<B: HttpBody> HttpBody for GuardedBody<B> {
    type Data = B::Data;
    type Error = B::Error;

    fn poll_frame(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
        self.project().inner.poll_frame(cx)
    }

    fn is_end_stream(&self) -> bool {
        self.inner.is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        self.inner.size_hint()
    }
}

#[derive(Default)]
struct Table {
    hosts: HashMap<String, i64>,
    upstreams: HashMap<i64, Arc<Upstream>>,
    limits: HashMap<i64, RateLimit>,
}

struct Bucket {
    tokens: f64,
    last: Instant,
}

pub struct Proxy {
    table: RwLock<Table>,
    buckets: Mutex<HashMap<(i64, IpAddr), Bucket>>,
    client: Client<HttpConnector, Body>,
    forwarded_proto: &'static str,
}

impl Proxy {
    /// `forwarded_proto` is what apps are told about the public scheme (`http` until the
    /// proxy terminates TLS).
    pub fn new(forwarded_proto: &'static str) -> Arc<Self> {
        let mut http = HttpConnector::new();
        http.set_connect_timeout(Some(Duration::from_secs(5)));
        http.set_nodelay(true);
        let client = Client::builder(TokioExecutor::new())
            .pool_idle_timeout(Duration::from_secs(30))
            .build(http);
        Arc::new(Self {
            table: RwLock::default(),
            buckets: Mutex::default(),
            client,
            forwarded_proto,
        })
    }

    fn table(&self) -> std::sync::RwLockReadGuard<'_, Table> {
        self.table.read().unwrap_or_else(|e| e.into_inner())
    }

    fn table_mut(&self) -> std::sync::RwLockWriteGuard<'_, Table> {
        self.table.write().unwrap_or_else(|e| e.into_inner())
    }

    /// Replace the whole host -> project map (hosts must already be normalized).
    pub fn set_hosts(&self, hosts: HashMap<String, i64>) {
        self.table_mut().hosts = hosts;
    }

    /// Atomically point a project at `up` (or at nothing). Returns the previous upstream so
    /// the caller can drain and stop it.
    pub fn set_upstream(
        &self,
        project: i64,
        up: Option<Arc<Upstream>>,
        limit: Option<RateLimit>,
    ) -> Option<Arc<Upstream>> {
        let mut t = self.table_mut();
        match limit {
            Some(l) if up.is_some() => t.limits.insert(project, l),
            _ => t.limits.remove(&project),
        };
        match up {
            Some(up) => t.upstreams.insert(project, up),
            None => t.upstreams.remove(&project),
        }
    }

    pub fn remove_project(&self, project: i64) -> Option<Arc<Upstream>> {
        self.set_upstream(project, None, None)
    }

    pub fn upstream_of(&self, project: i64) -> Option<Arc<Upstream>> {
        self.table().upstreams.get(&project).cloned()
    }

    pub fn router(self: &Arc<Self>) -> Router {
        Router::new().fallback(handle).with_state(self.clone())
    }

    /// Serve on `listener` until `shutdown` resolves.
    pub async fn serve(
        self: Arc<Self>,
        listener: TcpListener,
        shutdown: impl Future<Output = ()> + Send + 'static,
    ) -> std::io::Result<()> {
        axum::serve(
            listener,
            self.router().into_make_service_with_connect_info::<SocketAddr>(),
        )
        .with_graceful_shutdown(shutdown)
        .await
    }

    /// Token bucket per (project, client IP). `Err` carries how long until a token is free.
    fn check_rate(&self, project: i64, ip: IpAddr, limit: RateLimit) -> Result<(), Duration> {
        let now = Instant::now();
        let mut buckets = self.buckets.lock().unwrap_or_else(|e| e.into_inner());
        if buckets.len() > BUCKET_EVICT_ABOVE {
            buckets.retain(|_, b| now.duration_since(b.last) < BUCKET_IDLE);
        }
        let burst = f64::from(limit.burst);
        let rate = f64::from(limit.requests_per_second);
        let bucket = buckets
            .entry((project, ip))
            .or_insert(Bucket { tokens: burst, last: now });
        bucket.tokens =
            (bucket.tokens + now.duration_since(bucket.last).as_secs_f64() * rate).min(burst);
        bucket.last = now;
        if bucket.tokens >= 1.0 {
            bucket.tokens -= 1.0;
            Ok(())
        } else {
            Err(Duration::from_secs_f64((1.0 - bucket.tokens) / rate))
        }
    }

    async fn forward(&self, peer: SocketAddr, mut req: Request) -> Response {
        let Some(host) = request_host(&req) else {
            return text(StatusCode::BAD_REQUEST, "missing Host header");
        };
        let (project, upstream, limit) = {
            let t = self.table();
            let Some(&project) = t.hosts.get(&host) else {
                return text(StatusCode::NOT_FOUND, "no project is served on this host");
            };
            let Some(upstream) = t.upstreams.get(&project).cloned() else {
                return text(StatusCode::SERVICE_UNAVAILABLE, "this project has no live release");
            };
            (project, upstream, t.limits.get(&project).copied())
        };

        // The peer address, never X-Forwarded-For: a client could put anything in that header.
        let client_ip = peer.ip().to_canonical();
        if let Some(limit) = limit {
            if let Err(wait) = self.check_rate(project, client_ip, limit) {
                let secs = wait.as_secs_f64().ceil().max(1.0) as u64;
                let mut res = text(StatusCode::TOO_MANY_REQUESTS, "rate limit exceeded");
                res.headers_mut().insert(RETRY_AFTER, HeaderValue::from(secs));
                return res;
            }
        }

        let guard = InflightGuard::new(&upstream);
        let upgrade = is_upgrade(req.headers());
        let client_upgrade = upgrade.then(|| hyper::upgrade::on(&mut req));

        let (parts, body) = req.into_parts();
        let path = parts.uri.path_and_query().map_or("/", |p| p.as_str());
        let Ok(uri) = format!("http://127.0.0.1:{}{}", upstream.port, path).parse::<Uri>() else {
            return text(StatusCode::BAD_REQUEST, "invalid request target");
        };
        let mut headers = parts.headers;
        let original_host = headers.get(HOST).cloned();
        strip_hop_by_hop(&mut headers, upgrade);
        for name in ["x-forwarded-for", "x-forwarded-host", "x-forwarded-proto", "forwarded"] {
            headers.remove(name);
        }
        headers.insert("x-forwarded-for", header_value(&client_ip.to_string()));
        headers.insert("x-forwarded-proto", HeaderValue::from_static(self.forwarded_proto));
        match original_host {
            Some(h) => {
                headers.insert("x-forwarded-host", h);
            }
            None => {
                headers.insert(HOST, header_value(&host));
                headers.insert("x-forwarded-host", header_value(&host));
            }
        }

        let mut out = Request::new(body);
        *out.method_mut() = parts.method;
        *out.uri_mut() = uri;
        *out.version_mut() = Version::HTTP_11;
        *out.headers_mut() = headers;

        let response = match tokio::time::timeout(RESPONSE_TIMEOUT, self.client.request(out)).await
        {
            Err(_) => return text(StatusCode::GATEWAY_TIMEOUT, "upstream timed out"),
            Ok(Err(e)) => {
                tracing::debug!(port = upstream.port, "upstream error: {e}");
                return text(StatusCode::BAD_GATEWAY, "upstream unavailable");
            }
            Ok(Ok(r)) => r,
        };

        if let Some(client_upgrade) = client_upgrade {
            if response.status() == StatusCode::SWITCHING_PROTOCOLS {
                let mut response = response;
                let upstream_upgrade = hyper::upgrade::on(&mut response);
                let (parts, _) = response.into_parts();
                tokio::spawn(async move {
                    // Held until the tunnel closes, so a drain waits for open WebSockets.
                    let _guard = guard;
                    if let (Ok(client_io), Ok(upstream_io)) =
                        (client_upgrade.await, upstream_upgrade.await)
                    {
                        let (mut c, mut u) = (TokioIo::new(client_io), TokioIo::new(upstream_io));
                        let _ = tokio::io::copy_bidirectional(&mut c, &mut u).await;
                    }
                });
                return Response::from_parts(parts, Body::empty());
            }
        }

        let (mut parts, body) = response.into_parts();
        strip_hop_by_hop(&mut parts.headers, false);
        Response::from_parts(parts, Body::new(GuardedBody { inner: body, _guard: guard }))
    }
}

async fn handle(
    State(proxy): State<Arc<Proxy>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    req: Request,
) -> Response {
    proxy.forward(peer, req).await
}

fn text(code: StatusCode, msg: &str) -> Response {
    (code, [(CONTENT_TYPE, "text/plain; charset=utf-8")], format!("{msg}\n")).into_response()
}

fn header_value(s: &str) -> HeaderValue {
    HeaderValue::from_str(s).unwrap_or_else(|_| HeaderValue::from_static("invalid"))
}

/// Lowercase, drop any port and trailing dot. Bracketed IPv6 literals keep their brackets.
pub fn normalize_host(raw: &str) -> String {
    let host = raw.trim().to_ascii_lowercase();
    let host = if host.starts_with('[') {
        host.split_once(']').map_or(host.as_str(), |(h, _)| &host[..h.len() + 1]).to_string()
    } else {
        host.split(':').next().unwrap_or("").to_string()
    };
    host.trim_end_matches('.').to_string()
}

fn request_host(req: &Request) -> Option<String> {
    let raw = req
        .headers()
        .get(HOST)
        .and_then(|h| h.to_str().ok())
        .map(str::to_string)
        .or_else(|| req.uri().authority().map(|a| a.to_string()))?;
    let host = normalize_host(&raw);
    (!host.is_empty()).then_some(host)
}

fn is_upgrade(headers: &HeaderMap) -> bool {
    headers.contains_key(UPGRADE)
        && headers
            .get_all(CONNECTION)
            .iter()
            .filter_map(|v| v.to_str().ok())
            .flat_map(|v| v.split(','))
            .any(|t| t.trim().eq_ignore_ascii_case("upgrade"))
}

/// Remove headers that describe one hop, including any the `Connection` header names. For an
/// upgrade the `Connection: upgrade` / `Upgrade` pair is put back, since it is the point.
fn strip_hop_by_hop(headers: &mut HeaderMap, keep_upgrade: bool) {
    const HOP: [&str; 9] = [
        "connection",
        "keep-alive",
        "proxy-authenticate",
        "proxy-authorization",
        "proxy-connection",
        "te",
        "trailer",
        "transfer-encoding",
        "upgrade",
    ];
    let upgrade = headers.get(UPGRADE).cloned();
    let named: Vec<HeaderName> = headers
        .get_all(CONNECTION)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(','))
        .filter_map(|t| HeaderName::from_bytes(t.trim().as_bytes()).ok())
        .collect();
    for name in HOP {
        headers.remove(name);
    }
    for name in named {
        headers.remove(name);
    }
    if keep_upgrade {
        if let Some(upgrade) = upgrade {
            headers.insert(CONNECTION, HeaderValue::from_static("upgrade"));
            headers.insert(UPGRADE, upgrade);
        }
    }
}

#[cfg(test)]
mod tests;
