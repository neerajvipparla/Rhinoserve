//! Host-routed reverse proxy: the one front door for every app.
//!
//! A deploy never changes a public port. It changes a route: `host -> project -> upstream`.
//! [`Proxy::set_upstream`] swaps the upstream atomically; the old [`Upstream`] counts its
//! in-flight requests so the deploy pipeline can wait for them to finish before stopping it.
//!
//! Status codes: 404 unknown host, 503 project has no live release or too many requests in flight,
//! 502 upstream refused or failed, 504 upstream sent no response headers in time, 429 over the
//! rate limit or too much at once from one address.

pub mod routes;
mod server;
mod shares;
pub mod stats;

use axum::body::Body;
use axum::extract::Request;
use axum::http::header::{
    CONNECTION, CONTENT_TYPE, COOKIE, HOST, HeaderMap, HeaderName, HeaderValue, RETRY_AFTER, SET_COOKIE, UPGRADE,
};
use axum::http::uri::{Authority, Parts as UriParts, PathAndQuery, Scheme};
use axum::http::{StatusCode, Uri, Version};
use routes::RouteStats;
use server::{Connections, Limits, Port, now};
use axum::response::{IntoResponse, Response};
use http_body::{Body as HttpBody, Frame, SizeHint};
use hyper_util::client::legacy::Client;
use hyper_util::client::legacy::connect::HttpConnector;
use hyper_util::rt::{TokioExecutor, TokioIo, TokioTimer};
use pin_project_lite::pin_project;
pub use server::{LongBody, raise_open_files_limit};
pub use shares::{Share, Shares};
pub use stats::{ProjectStats, Snapshot};
use rhinoserve_core::models::RateLimit;
use std::collections::HashMap;
use std::hash::{BuildHasherDefault, Hasher};
use std::future::Future;
use std::net::{IpAddr, SocketAddr};
use std::pin::{Pin, pin};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

/// Header names built once at compile time. Removing or inserting by `&str` would validate and
/// lower-case the name on every call, on every request.
const X_FORWARDED_FOR: HeaderName = HeaderName::from_static("x-forwarded-for");
const X_FORWARDED_HOST: HeaderName = HeaderName::from_static("x-forwarded-host");
const X_FORWARDED_PROTO: HeaderName = HeaderName::from_static("x-forwarded-proto");
const FORWARDED: HeaderName = HeaderName::from_static("forwarded");
/// The standard hop-by-hop set, which describes one connection and must not be forwarded.
static HOP_BY_HOP: [HeaderName; 9] = [
    CONNECTION,
    HeaderName::from_static("keep-alive"),
    HeaderName::from_static("proxy-authenticate"),
    HeaderName::from_static("proxy-authorization"),
    HeaderName::from_static("proxy-connection"),
    HeaderName::from_static("te"),
    HeaderName::from_static("trailer"),
    HeaderName::from_static("transfer-encoding"),
    UPGRADE,
];

/// FxHash: a very cheap hash for the route tables, whose keys are operator-chosen hostnames and
/// project ids. Not collision resistant, so it is *not* used for anything keyed by client
/// addresses (the rate limiter's buckets keep the default SipHash).
#[derive(Default, Clone, Copy)]
struct FxHasher(u64);

impl Hasher for FxHasher {
    fn write(&mut self, bytes: &[u8]) {
        const K: u64 = 0x517c_c1b7_2722_0a95;
        for chunk in bytes.chunks(8) {
            let mut word = [0u8; 8];
            word[..chunk.len()].copy_from_slice(chunk);
            self.0 = (self.0.rotate_left(5) ^ u64::from_le_bytes(word)).wrapping_mul(K);
        }
    }
    fn write_u64(&mut self, n: u64) {
        self.0 = (self.0.rotate_left(5) ^ n).wrapping_mul(0x517c_c1b7_2722_0a95);
    }
    fn write_i64(&mut self, n: i64) {
        self.write_u64(n as u64);
    }
    fn write_u8(&mut self, n: u8) {
        self.write_u64(u64::from(n));
    }
    fn finish(&self) -> u64 {
        self.0
    }
}

type FxMap<K, V> = HashMap<K, V, BuildHasherDefault<FxHasher>>;

/// The dashboard's sign-in cookie. Defined here because the proxy must never pass it to an app.
pub const SESSION_COOKIE: &str = "rhinoserve_session";

/// Requests for `<CHECK_PATH><token>` are answered by the proxy itself while that token is registered.
pub const CHECK_PATH: &str = "/.well-known/rhinoserve-check/";

/// Pseudo project id for the dashboard itself, so it can be reached on its own hostname.
pub const DASHBOARD: i64 = 0;

/// Requests one release may have in flight, half of them from one visitor. An app that stops
/// answering fills this up and then gets 503s, instead of taking every connection and socket the
/// other apps need.
const MAX_IN_FLIGHT: usize = 200;
/// Requests that may wait for one of those: behind each visitor's own, and behind the release's. A
/// browser asks for up to 250 things at once and does not ask again if it is refused. Each one that
/// waits has a connection, so without this an app that stops answering would take them all.
const MAX_WAITING: usize = 400;
/// Open WebSockets and event streams one release may have (half of all connections), again half of
/// them from one visitor, before more of them count as requests in flight.
const MAX_STREAMS: usize = 1_000;
/// Idle connections kept per app, and for how long. Shorter than our own servers keep an idle
/// connection (the dashboard is an upstream too), so they never close one we are about to use.
const MAX_IDLE: usize = 64;
const IDLE_TIMEOUT: Duration = Duration::from_secs(20);
const BUCKET_EVICT_ABOVE: usize = 10_000;
const BUCKET_IDLE: Duration = Duration::from_secs(120);

/// One running copy of a release, as the proxy sees it.
pub struct Upstream {
    /// The deploy id.
    pub instance: i64,
    pub port: u16,
    /// Everything using this upstream: requests, those waiting for a place, and streams.
    inflight: AtomicUsize,
    /// Free places for requests ([`MAX_IN_FLIGHT`]) and for waiting for one ([`MAX_WAITING`]).
    requests: Arc<Semaphore>,
    waiting: Semaphore,
    /// Free places for WebSockets and event streams ([`MAX_STREAMS`]). They stay open for hours by
    /// design, so they are not held against the requests.
    streams: Arc<Semaphore>,
    /// What each visitor has of the two.
    requests_of: Arc<Shares>,
    streams_of: Arc<Shares>,
    /// `127.0.0.1:<port>`, parsed once here instead of building and parsing a URL per request.
    authority: Authority,
}

impl Upstream {
    pub fn new(instance: i64, port: u16) -> Arc<Self> {
        let authority = format!("127.0.0.1:{port}").parse().expect("a loopback address is a valid authority");
        Arc::new(Self {
            instance,
            port,
            inflight: AtomicUsize::new(0),
            requests: Arc::new(Semaphore::new(MAX_IN_FLIGHT)),
            waiting: Semaphore::new(MAX_WAITING),
            streams: Arc::new(Semaphore::new(MAX_STREAMS)),
            requests_of: Arc::default(),
            streams_of: Arc::default(),
            authority,
        })
    }

    pub fn inflight(&self) -> usize {
        self.inflight.load(Ordering::Relaxed)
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

/// While this exists, a deploy waits before it stops the upstream.
struct InUse(Arc<Upstream>);

impl InUse {
    fn new(up: &Arc<Upstream>) -> Self {
        up.inflight.fetch_add(1, Ordering::Relaxed);
        Self(up.clone())
    }
}

impl Drop for InUse {
    fn drop(&mut self) {
        self.0.inflight.fetch_sub(1, Ordering::Relaxed);
    }
}

/// Who has too much to do for one more request.
#[derive(Debug, PartialEq)]
enum Full {
    Visitor,
    App,
}

/// Held for as long as a request is being served from an upstream: through the response body,
/// or for the whole life of an upgraded (WebSocket) connection.
struct InflightGuard {
    place: OwnedSemaphorePermit,
    share: Share,
    /// See [`Connections::visit`].
    _visit: Option<Share>,
    /// Last, so that everything else has been given back when a deploy sees that this has gone.
    up: InUse,
}

impl InflightGuard {
    /// Wait for a place, for at most `limit`: first for one of the visitor's own, and only then for
    /// one of the app's. Whoever asks for too much at once waits behind their own requests, and not
    /// in front of everybody else.
    async fn new(up: &Arc<Upstream>, ip: IpAddr, visit: Option<Share>, limit: Duration) -> Result<Self, Full> {
        let up = InUse::new(up);
        let mut share = None;
        let place = tokio::time::timeout(limit, async {
            share = Some(up.0.requests_of.wait(ip, MAX_IN_FLIGHT / 2, MAX_WAITING).await?);
            let places = up.0.requests.clone();
            if let Ok(place) = places.clone().try_acquire_owned() {
                return Some(place);
            }
            let _waiting = up.0.waiting.try_acquire().ok()?;
            places.acquire_owned().await.ok()
        });
        match (place.await.ok().flatten(), share) {
            (Some(place), Some(share)) => Ok(Self { place, share, _visit: visit, up }),
            (None, Some(_)) => Err(Full::App),
            (_, None) => Err(Full::Visitor),
        }
    }

    /// The response turned out to be a WebSocket or an event stream.
    fn mark_stream(&mut self) {
        let up = &self.up.0;
        if let Ok(place) = up.streams.clone().try_acquire_owned()
            && let Some(share) = up.streams_of.take(self.share.visitor, MAX_STREAMS / 2) {
                self.place = place;
                self.share = share;
            }
    }
}

/// Where one request is counted: its project, and the route of that project it hit.
#[derive(Clone)]
struct Tally {
    project: Arc<ProjectStats>,
    route: Arc<ProjectStats>,
}

impl Tally {
    fn record(&self, status: u16, latency_us: u64) {
        self.project.record(status, latency_us);
        self.route.record(status, latency_us);
    }

    fn record_limited(&self) {
        self.project.record_limited();
        self.route.record_limited();
    }

    fn record_upstream_error(&self) {
        self.project.record_upstream_error();
        self.route.record_upstream_error();
    }

    fn add_bytes_out(&self, n: u64) {
        self.project.add_bytes_out(n);
        self.route.add_bytes_out(n);
    }
}

pin_project! {
    struct GuardedBody<B> {
        #[pin]
        inner: B,
        _guard: InflightGuard,
        stats: Tally,
    }
}

impl<B: HttpBody> HttpBody for GuardedBody<B> {
    type Data = B::Data;
    type Error = B::Error;

    fn poll_frame(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
        let this = self.project();
        let polled = this.inner.poll_frame(cx);
        if let Poll::Ready(Some(Ok(frame))) = &polled
            && let Some(data) = frame.data_ref() {
                this.stats.add_bytes_out(bytes::Buf::remaining(data) as u64);
            }
        polled
    }

    fn is_end_stream(&self) -> bool {
        self.inner.is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        self.inner.size_hint()
    }
}

/// Everything the request path needs about one project, so it is a single lookup. The counters
/// live here, not in `Upstream`, so a redeploy (a new upstream) does not reset them.
struct Route {
    upstream: Option<Arc<Upstream>>,
    limit: Option<RateLimit>,
    stats: Arc<ProjectStats>,
    routes: Arc<RouteStats>,
}

impl Route {
    fn new() -> Self {
        Self { upstream: None, limit: None, stats: Arc::default(), routes: Arc::default() }
    }
}

#[derive(Default)]
struct Table {
    hosts: FxMap<String, i64>,
    routes: FxMap<i64, Route>,
}

struct Bucket {
    tokens: f64,
    last: Instant,
}

/// The rate limiter's token buckets are split over this many independently locked shards, so
/// requests from different clients (or projects) rarely wait on each other.
const SHARDS: usize = 16;

fn shard_of(project: i64, ip: IpAddr) -> usize {
    let ip_bits = match ip {
        IpAddr::V4(a) => u64::from(u32::from(a)),
        IpAddr::V6(a) => {
            let b = u128::from(a);
            (b as u64) ^ ((b >> 64) as u64)
        }
    };
    // Only spreads load; the buckets themselves are keyed with the default (SipHash) map.
    ((ip_bits ^ (project as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15)).wrapping_mul(0xFF51_AFD7_ED55_8CCD) >> 32) as usize % SHARDS
}

pub struct Proxy {
    connections: Connections,
    table: RwLock<Table>,
    buckets: [Mutex<HashMap<(i64, IpAddr), Bucket>>; SHARDS],
    client: Client<HttpConnector, Body>,
    forwarded_proto: &'static str,
    /// Believe `X-Forwarded-For` / `-Proto` on connections that come from this machine (a TLS
    /// terminator such as Caddy or nginx in front of us). Never from any other address.
    trust_local_forwarding: AtomicBool,
    /// Tokens of domain checks in progress (see [`CHECK_PATH`]).
    check_tokens: Mutex<std::collections::HashSet<String>>,
    /// Requests for a host no project serves (404) or with no Host at all (400): there is no
    /// project to count them against.
    unrouted: AtomicU64,
}

impl Proxy {
    /// `forwarded_proto` is what apps are told about the public scheme (`http` until the
    /// proxy terminates TLS).
    pub fn new(forwarded_proto: &'static str) -> Arc<Self> {
        Self::with_limits(forwarded_proto, Limits::default())
    }

    fn with_limits(forwarded_proto: &'static str, limits: Limits) -> Arc<Self> {
        let mut http = HttpConnector::new();
        http.set_connect_timeout(Some(Duration::from_secs(5)));
        http.set_nodelay(true);
        let client = Client::builder(TokioExecutor::new())
            // Without a timer, idle connections are only closed when the same app is asked again.
            .pool_timer(TokioTimer::new())
            .pool_idle_timeout(IDLE_TIMEOUT)
            .pool_max_idle_per_host(MAX_IDLE)
            .build(http);
        Arc::new(Self {
            connections: Connections::new(limits),
            table: RwLock::default(),
            buckets: std::array::from_fn(|_| Mutex::default()),
            client,
            forwarded_proto,
            trust_local_forwarding: AtomicBool::new(false),
            check_tokens: Mutex::default(),
            unrouted: AtomicU64::new(0),
        })
    }

    /// Turn on trusting `X-Forwarded-For` and `X-Forwarded-Proto`, but only on connections whose
    /// own address is loopback (a reverse proxy on this machine). The client address is then the
    /// real visitor's, so per-client rate limits and the app's view of the client are right, and
    /// apps are told the scheme the visitor used. From any other address the headers are ignored
    /// exactly as before: a stranger could put anything in them.
    pub fn trust_local_forwarding(&self, on: bool) {
        self.trust_local_forwarding.store(on, Ordering::Relaxed);
    }

    pub fn is_trusting_local_forwarding(&self) -> bool {
        self.trust_local_forwarding.load(Ordering::Relaxed)
    }

    /// Start answering `GET /.well-known/rhinoserve-check/<token>` on every host with the token, so a
    /// domain check can tell whether a request for a domain really reaches this server.
    pub fn register_check(&self, token: &str) {
        self.check_tokens.lock().unwrap_or_else(|e| e.into_inner()).insert(token.to_string());
    }

    pub fn unregister_check(&self, token: &str) {
        self.check_tokens.lock().unwrap_or_else(|e| e.into_inner()).remove(token);
    }

    fn check_answer(&self, path: &str) -> Option<Response> {
        let token = path.strip_prefix(CHECK_PATH)?;
        if !self.check_tokens.lock().unwrap_or_else(|e| e.into_inner()).contains(token) {
            return None;
        }
        let mut res = text(StatusCode::OK, token);
        res.headers_mut().insert("cache-control", HeaderValue::from_static("no-store"));
        res.headers_mut().insert("x-rhinoserve-check", HeaderValue::from_static("ok"));
        Some(res)
    }

    /// Does some project (or the dashboard) answer to this host name? Used to decide whether a
    /// certificate may be issued for it.
    pub fn knows_host(&self, host: &str) -> bool {
        let mut buf = [0u8; 256];
        normalize_into(host, &mut buf).is_some_and(|h| self.table().hosts.contains_key(h))
    }

    fn table(&self) -> std::sync::RwLockReadGuard<'_, Table> {
        self.table.read().unwrap_or_else(|e| e.into_inner())
    }

    fn table_mut(&self) -> std::sync::RwLockWriteGuard<'_, Table> {
        self.table.write().unwrap_or_else(|e| e.into_inner())
    }

    /// Replace the whole host -> project map (hosts must already be normalized).
    pub fn set_hosts(&self, hosts: HashMap<String, i64>) {
        let mut t = self.table_mut();
        for &project in hosts.values() {
            t.routes.entry(project).or_insert_with(Route::new);
        }
        t.hosts = hosts.into_iter().collect();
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
        let route = t.routes.entry(project).or_insert_with(Route::new);
        route.limit = if up.is_some() { limit } else { None };
        std::mem::replace(&mut route.upstream, up)
    }

    /// Forget a project entirely (it was deleted), counters included. Returns its upstream.
    pub fn remove_project(&self, project: i64) -> Option<Arc<Upstream>> {
        self.table_mut().routes.remove(&project).and_then(|r| r.upstream)
    }

    pub fn upstream_of(&self, project: i64) -> Option<Arc<Upstream>> {
        self.table().routes.get(&project).and_then(|r| r.upstream.clone())
    }

    /// Current counters for every project that has a route (the dashboard pseudo-project is
    /// left out), for the sampler to diff against its previous reading.
    pub fn snapshots(&self) -> Vec<(i64, Snapshot)> {
        self.table()
            .routes
            .iter()
            .filter(|(id, _)| **id != DASHBOARD)
            .map(|(id, r)| (*id, r.stats.snapshot()))
            .collect()
    }

    /// A project's live counters, if it has a route.
    pub fn stats_of(&self, project: i64) -> Option<Arc<ProjectStats>> {
        self.table().routes.get(&project).map(|r| r.stats.clone())
    }

    /// Current per-route counters of every project that has a route.
    pub fn route_snapshots(&self) -> Vec<(i64, Vec<(String, Snapshot)>)> {
        self.table()
            .routes
            .iter()
            .filter(|(id, _)| **id != DASHBOARD)
            .map(|(id, r)| (*id, r.routes.snapshots()))
            .filter(|(_, routes)| !routes.is_empty())
            .collect()
    }

    /// A project's live per-route counters, if it has a route.
    pub fn route_stats_of(&self, project: i64) -> Option<Arc<RouteStats>> {
        self.table().routes.get(&project).map(|r| r.routes.clone())
    }

    /// Requests that matched no project (unknown host, or no Host header).
    pub fn unrouted(&self) -> u64 {
        self.unrouted.load(Ordering::Relaxed)
    }

    /// Make sure `project` has a route (and so counters) even before it has a domain or a release,
    /// so a fixed public port can answer 503 for it and count what it serves.
    pub fn ensure_route(&self, project: i64) {
        self.table_mut().routes.entry(project).or_insert_with(Route::new);
    }

    /// Serve `listener` as the public port of one project: every request on it goes to that
    /// project, whatever its Host header says (or whether it has one). Same rate limiting, metrics
    /// and zero-downtime swaps as host routing. Runs until the task is aborted or `shutdown` resolves.
    pub async fn serve_project(
        self: Arc<Self>,
        project: i64,
        listener: impl Into<Arc<TcpListener>>,
        shutdown: impl Future<Output = ()> + Send + 'static,
    ) -> std::io::Result<()> {
        self.ensure_route(project);
        self.serve_as(listener.into(), shutdown, Some(project)).await
    }

    /// Serve on `listener` until `shutdown` resolves.
    pub async fn serve(
        self: Arc<Self>,
        listener: TcpListener,
        shutdown: impl Future<Output = ()> + Send + 'static,
    ) -> std::io::Result<()> {
        self.serve_as(listener.into(), shutdown, None).await
    }

    async fn serve_as(self: Arc<Self>, listener: Arc<TcpListener>, shutdown: impl Future<Output = ()>, fixed: Option<i64>) -> std::io::Result<()> {
        let proxy = self.clone();
        let handler = move |peer, req| {
            let proxy = proxy.clone();
            async move { proxy.forward(peer, req, fixed).await }
        };
        self.serve_with(Port::Apps, listener, shutdown, handler).await;
        Ok(())
    }

    /// Token bucket per (project, client IP). `Err` carries how long until a token is free.
    #[cfg(test)]
    fn check_rate(&self, project: i64, ip: IpAddr, limit: RateLimit) -> Result<(), Duration> {
        self.check_rate_at(project, ip, limit, Instant::now())
    }

    fn check_rate_at(&self, project: i64, ip: IpAddr, limit: RateLimit, now: Instant) -> Result<(), Duration> {
        let mut buckets = self.buckets[shard_of(project, ip)].lock().unwrap_or_else(|e| e.into_inner());
        if buckets.len() > BUCKET_EVICT_ABOVE / SHARDS {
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

    /// `fixed` is the project a public-port listener belongs to; `None` routes by Host header.
    async fn forward(&self, peer: SocketAddr, mut req: Request, fixed: Option<i64>) -> Response {
        // A domain check in progress: answer it before any routing (one prefix compare per request).
        if req.uri().path().starts_with(CHECK_PATH)
            && let Some(res) = self.check_answer(req.uri().path()) {
                return res;
            }
        let started = Instant::now();
        let micros = |since: Instant| since.elapsed().as_micros().min(u64::MAX as u128) as u64;
        // The host is matched out of a stack buffer: no allocation on the request path.
        let mut host_buf = [0u8; 256];
        let host = match fixed {
            // A public port needs no host: whatever arrives belongs to its project.
            Some(_) => "",
            None => {
                let Some(host) = raw_host(&req).and_then(|raw| normalize_into(raw, &mut host_buf)) else {
                    self.unrouted.fetch_add(1, Ordering::Relaxed);
                    return text(StatusCode::BAD_REQUEST, "missing or invalid Host header");
                };
                host
            }
        };
        let (project, upstream, limit, stats) = {
            let t = self.table();
            let project = match fixed {
                Some(project) => project,
                None => {
                    let Some(&project) = t.hosts.get(host) else {
                        self.unrouted.fetch_add(1, Ordering::Relaxed);
                        return text(StatusCode::NOT_FOUND, "no project is served on this host");
                    };
                    project
                }
            };
            let Some(route) = t.routes.get(&project) else {
                self.unrouted.fetch_add(1, Ordering::Relaxed);
                return text(StatusCode::NOT_FOUND, "no project is served on this host");
            };
            let stats = Tally {
                project: route.stats.clone(),
                route: route.routes.get(req.method().as_str(), req.uri().path()),
            };
            let Some(upstream) = route.upstream.clone() else {
                stats.record(503, 0);
                return text(StatusCode::SERVICE_UNAVAILABLE, "this project has no live release");
            };
            (project, upstream, route.limit, stats)
        };

        // The peer address, never X-Forwarded-For: a client could put anything in that header...
        let mut client_ip = peer.ip().to_canonical();
        let mut proto = self.forwarded_proto;
        // ...except from a reverse proxy on this very machine, when the operator said so.
        let local_proxy = client_ip.is_loopback() && self.trust_local_forwarding.load(Ordering::Relaxed);
        if local_proxy {
            let h = req.headers();
            client_ip = forwarded_for(h).unwrap_or(client_ip);
            match h.get(&X_FORWARDED_PROTO).and_then(|v| v.to_str().ok()).map(str::trim) {
                Some(p) if p.eq_ignore_ascii_case("https") => proto = "https",
                Some(p) if p.eq_ignore_ascii_case("http") => proto = "http",
                _ => {}
            }
        }
        if let Some(limit) = limit
            && let Err(wait) = self.check_rate_at(project, client_ip, limit, started) {
                stats.record(429, micros(started));
                stats.record_limited();
                let secs = wait.as_secs_f64().ceil().max(1.0) as u64;
                let mut res = text(StatusCode::TOO_MANY_REQUESTS, "rate limit exceeded");
                res.headers_mut().insert(RETRY_AFTER, HeaderValue::from(secs));
                return res;
            }

        // One visitor gets a part of what there is: of all connections, if this one is a local
        // proxy's (otherwise that was settled when it was accepted), and of this app's requests.
        let place = match local_proxy.then(|| self.connections.visit(client_ip)) {
            Some(None) => Err(Full::Visitor),
            visit => InflightGuard::new(&upstream, client_ip, visit.flatten(), self.connections.limits.place).await,
        };
        // The time it waited for a place is left out of the response times: they tell how fast the
        // app is, and one visitor who asks for too much at once must not make it look slow.
        let mut guard = match place {
            Ok(guard) => guard,
            Err(Full::Visitor) => {
                stats.record(429, 0);
                stats.record_limited();
                return too_many();
            }
            Err(Full::App) => {
                stats.record(503, 0);
                return busy("this app is handling too many requests; try again in a moment");
            }
        };
        let started = Instant::now();
        let upgrade = is_upgrade(req.headers());
        let client_upgrade = upgrade.then(|| hyper::upgrade::on(&mut req));

        let (parts, mut body) = req.into_parts();
        let Some(uri) = upstream_uri(&upstream, parts.uri.path_and_query()) else {
            return text(StatusCode::BAD_REQUEST, "invalid request target");
        };
        let mut headers = parts.headers;
        let original_host = headers.get(HOST).cloned();
        strip_hop_by_hop(&mut headers, upgrade);
        if project != DASHBOARD {
            strip_session_cookie(&mut headers);
        }
        for name in [&X_FORWARDED_FOR, &X_FORWARDED_HOST, &X_FORWARDED_PROTO, &FORWARDED] {
            headers.remove(name);
        }
        headers.insert(X_FORWARDED_FOR, ip_header_value(client_ip));
        headers.insert(X_FORWARDED_PROTO, HeaderValue::from_static(proto));
        match original_host {
            Some(h) => {
                headers.insert(X_FORWARDED_HOST, h);
            }
            // No Host (only possible on a public port): the HTTP client fills in the upstream's.
            None if host.is_empty() => {}
            None => {
                headers.insert(HOST, header_value(host));
                headers.insert(X_FORWARDED_HOST, header_value(host));
            }
        }

        // While a visitor is uploading, the app is not the one being waited for.
        let upload = (!body.is_end_stream()).then(|| Arc::new(AtomicU64::new(now())));
        if let Some(asked) = &upload {
            body = Body::new(Upload { inner: body, asked: asked.clone() });
        }
        let mut out = Request::new(body);
        *out.method_mut() = parts.method;
        *out.uri_mut() = uri;
        *out.version_mut() = Version::HTTP_11;
        *out.headers_mut() = headers;

        let limit = self.connections.limits.answer;
        let answer = self.client.request(out);
        let answer = match &upload {
            None => tokio::time::timeout(limit, answer).await.ok(),
            Some(asked) => tokio::select! {
                biased;
                answer = answer => Some(answer),
                _ = silent(asked, limit) => None,
            },
        };
        let mut response = match answer {
            None => {
                stats.record(504, micros(started));
                stats.record_upstream_error();
                return text(StatusCode::GATEWAY_TIMEOUT, "upstream timed out");
            }
            Some(Err(e)) => {
                tracing::debug!(port = upstream.port, "upstream error: {e}");
                stats.record(502, micros(started));
                stats.record_upstream_error();
                return text(StatusCode::BAD_GATEWAY, "upstream unavailable");
            }
            Some(Ok(r)) => r,
        };
        if project != DASHBOARD {
            strip_session_set_cookie(response.headers_mut());
        }
        // Latency is time until the response starts (headers), the usual definition: it does
        // not grow with the size of a download or the speed of the client.
        stats.record(response.status().as_u16(), micros(started));

        if let Some(client_upgrade) = client_upgrade
            && response.status() == StatusCode::SWITCHING_PROTOCOLS {
                guard.mark_stream();
                let upstream_upgrade = hyper::upgrade::on(&mut response);
                let (parts, _) = response.into_parts();
                let Limits { head: goodbye, stall, .. } = self.connections.limits;
                tokio::spawn(async move {
                    // Held until the tunnel closes, so a drain waits for open WebSockets.
                    let _guard = guard;
                    if let (Ok(client_io), Ok(upstream_io)) =
                        (client_upgrade.await, upstream_upgrade.await)
                    {
                        tunnel(TokioIo::new(client_io), TokioIo::new(upstream_io), goodbye, stall).await;
                    }
                });
                return Response::from_parts(parts, Body::empty());
            }

        let (mut parts, body) = response.into_parts();
        strip_hop_by_hop(&mut parts.headers, false);
        if parts.headers.get(CONTENT_TYPE).is_some_and(|v| v.as_bytes().starts_with(b"text/event-stream")) {
            guard.mark_stream();
        }
        Response::from_parts(parts, Body::new(GuardedBody { inner: body, _guard: guard, stats }))
    }
}

fn text(code: StatusCode, msg: &str) -> Response {
    (code, [(CONTENT_TYPE, "text/plain; charset=utf-8")], format!("{msg}\n")).into_response()
}

/// 503: it exists, but has too much to do right now.
fn busy(msg: &str) -> Response {
    let mut res = text(StatusCode::SERVICE_UNAVAILABLE, msg);
    res.headers_mut().insert(RETRY_AFTER, HeaderValue::from_static("1"));
    res
}

/// 429: one visitor has too much going on at once.
fn too_many() -> Response {
    let mut res = text(StatusCode::TOO_MANY_REQUESTS, "too many requests from your address at the same time; try again in a moment");
    res.headers_mut().insert(RETRY_AFTER, HeaderValue::from_static("1"));
    res
}

/// The visitor's address according to the nearest proxy: the last entry of `X-Forwarded-For`.
/// Everything before it can be made up by the visitor. Some proxies add their entry as a header of
/// its own, so the last header counts. Only for requests that come from a proxy we believe.
pub fn forwarded_for(headers: &HeaderMap) -> Option<IpAddr> {
    let last = headers.get_all(&X_FORWARDED_FOR).iter().next_back()?.to_str().ok()?.rsplit(',').next()?;
    Some(last.trim().parse::<IpAddr>().ok()?.to_canonical())
}

/// A request body on its way to an app. `asked` is since when the app has had all there is of it,
/// or 0 while the visitor still has to send more.
struct Upload {
    inner: Body,
    asked: Arc<AtomicU64>,
}

impl HttpBody for Upload {
    type Data = bytes::Bytes;
    type Error = axum::Error;

    fn poll_frame(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
        let polled = Pin::new(&mut self.inner).poll_frame(cx);
        self.asked.store(if polled.is_pending() { 0 } else { now() }, Ordering::Relaxed);
        polled
    }

    fn is_end_stream(&self) -> bool {
        self.inner.is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        self.inner.size_hint()
    }
}

/// Done once an app has had everything an [`Upload`] could give it for `limit`, without answering.
async fn silent(asked: &AtomicU64, limit: Duration) {
    loop {
        let left = match asked.load(Ordering::Relaxed) {
            0 => limit,
            since => Duration::from_millis(since).saturating_add(limit).saturating_sub(Duration::from_millis(now())),
        };
        if left.is_zero() {
            return;
        }
        tokio::time::sleep(left).await;
    }
}

/// Pass bytes both ways between a visitor and an app until both have finished. Once one of them
/// has, the other gets `goodbye` to finish too: a broken app might never do it, and would keep the
/// connection of every visitor who has left. Nor may either leave what it is sent lying for `stall`.
async fn tunnel<A: AsyncRead + AsyncWrite, B: AsyncRead + AsyncWrite>(visitor: A, app: B, goodbye: Duration, stall: Duration) {
    async fn pass(mut from: impl AsyncRead + Unpin, mut to: impl AsyncWrite + Unpin, stall: Duration) -> std::io::Result<()> {
        let mut buf = vec![0u8; 8 * 1024];
        loop {
            let n = from.read(&mut buf).await?;
            if n == 0 {
                return to.shutdown().await;
            }
            tokio::time::timeout(stall, async {
                to.write_all(&buf[..n]).await?;
                to.flush().await
            })
            .await??;
        }
    }
    let ((from_visitor, to_visitor), (from_app, to_app)) = (tokio::io::split(visitor), tokio::io::split(app));
    let mut up = pin!(pass(from_visitor, to_app, stall));
    let mut down = pin!(pass(from_app, to_visitor, stall));
    tokio::select! {
        ended = &mut up => if ended.is_ok() { let _ = tokio::time::timeout(goodbye, down).await; },
        ended = &mut down => if ended.is_ok() { let _ = tokio::time::timeout(goodbye, up).await; },
    }
}

fn header_value(s: &str) -> HeaderValue {
    HeaderValue::from_str(s).unwrap_or_else(|_| HeaderValue::from_static("invalid"))
}

/// Lower-case `raw` into `buf`, dropping any port and trailing dot, and return it as a `&str`
/// borrowed from `buf`. Bracketed IPv6 literals keep their brackets. `None` for an empty or
/// over-long (> 256 bytes) host. No allocation.
fn normalize_into<'a>(raw: &str, buf: &'a mut [u8; 256]) -> Option<&'a str> {
    let bytes = raw.trim().as_bytes();
    let end = if bytes.first() == Some(&b'[') {
        bytes.iter().position(|&b| b == b']').map(|i| i + 1)?
    } else {
        bytes.iter().position(|&b| b == b':').unwrap_or(bytes.len())
    };
    let mut host = &bytes[..end];
    while host.last() == Some(&b'.') {
        host = &host[..host.len() - 1];
    }
    if host.is_empty() || host.len() > buf.len() {
        return None;
    }
    for (dst, src) in buf.iter_mut().zip(host) {
        *dst = src.to_ascii_lowercase();
    }
    std::str::from_utf8(&buf[..host.len()]).ok()
}

/// Lowercase, drop any port and trailing dot. Bracketed IPv6 literals keep their brackets.
pub fn normalize_host(raw: &str) -> String {
    let mut buf = [0u8; 256];
    normalize_into(raw, &mut buf).map(str::to_string).unwrap_or_default()
}

fn raw_host(req: &Request) -> Option<&str> {
    req.headers()
        .get(HOST)
        .and_then(|h| h.to_str().ok())
        .or_else(|| req.uri().authority().map(|a| a.as_str()))
}

/// `http://127.0.0.1:<port><path?query>` from parts: the authority was parsed once when the
/// upstream was created and the path is a cheap reference-counted clone, so no URL string is
/// built or parsed per request.
fn upstream_uri(up: &Upstream, path_and_query: Option<&PathAndQuery>) -> Option<Uri> {
    let mut parts = UriParts::default();
    parts.scheme = Some(Scheme::HTTP);
    parts.authority = Some(up.authority.clone());
    parts.path_and_query = Some(path_and_query.cloned().unwrap_or_else(|| PathAndQuery::from_static("/")));
    Uri::from_parts(parts).ok()
}

/// The client address as a header value, formatted straight into a stack buffer.
fn ip_header_value(ip: IpAddr) -> HeaderValue {
    use std::io::Write;
    let mut buf = [0u8; 46];
    let mut cursor = &mut buf[..];
    let _ = write!(cursor, "{ip}");
    let written = 46 - cursor.len();
    HeaderValue::from_bytes(&buf[..written]).unwrap_or_else(|_| HeaderValue::from_static("invalid"))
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
    let upgrade = if keep_upgrade { headers.get(UPGRADE).cloned() } else { None };
    // Headers named by `Connection` are hop-by-hop too. Rare, so the common case allocates nothing.
    if headers.contains_key(CONNECTION) {
        let named: Vec<HeaderName> = headers
            .get_all(CONNECTION)
            .iter()
            .filter_map(|v| v.to_str().ok())
            .flat_map(|v| v.split(','))
            .filter_map(|t| HeaderName::from_bytes(t.trim().as_bytes()).ok())
            .collect();
        for name in named {
            headers.remove(name);
        }
    }
    for name in HOP_BY_HOP.iter() {
        headers.remove(name);
    }
    if let Some(upgrade) = upgrade {
        headers.insert(CONNECTION, HeaderValue::from_static("upgrade"));
        headers.insert(UPGRADE, upgrade);
    }
}

/// Is this `name=value` pair (from a `Cookie` or `Set-Cookie` header) the dashboard's session?
fn is_session_pair(pair: &[u8]) -> bool {
    pair.split(|&b| b == b'=').next().is_some_and(|name| name.trim_ascii() == SESSION_COOKIE.as_bytes())
}

/// Take the dashboard's session out of a request on its way to an app. Browsers send it to every
/// port of the dashboard's host, and whoever has it *is* the admin. All other cookies are passed on
/// exactly as they came.
fn strip_session_cookie(headers: &mut HeaderMap) {
    let pairs = |v: &HeaderValue| v.as_bytes().split(|&b| b == b';').any(is_session_pair);
    // Nearly always there is nothing to do, and then nothing is copied.
    if !headers.get_all(COOKIE).iter().any(pairs) {
        return;
    }
    let kept: Vec<HeaderValue> = headers
        .get_all(COOKIE)
        .iter()
        .filter_map(|v| {
            if !pairs(v) {
                return Some(v.clone());
            }
            let rest: Vec<&[u8]> = v.as_bytes().split(|&b| b == b';').filter(|pair| !is_session_pair(pair)).collect();
            let rest = rest.join(&b';');
            let rest = rest.trim_ascii_start(); // the space after the first `;`, if that pair went
            (!rest.is_empty()).then(|| HeaderValue::from_bytes(rest).ok()).flatten()
        })
        .collect();
    headers.remove(COOKIE);
    for v in kept {
        headers.append(COOKIE, v);
    }
}

/// Keep an app from setting (or clearing) the dashboard's session in a visitor's browser.
fn strip_session_set_cookie(headers: &mut HeaderMap) {
    // `=name=value` is a cookie without a name, which browsers send back as `name=value`.
    let session = |v: &HeaderValue| {
        let v = v.as_bytes();
        is_session_pair(v) || v.trim_ascii_start().strip_prefix(b"=").is_some_and(is_session_pair)
    };
    if !headers.get_all(SET_COOKIE).iter().any(session) {
        return;
    }
    let kept: Vec<HeaderValue> = headers.get_all(SET_COOKIE).iter().filter(|v| !session(v)).cloned().collect();
    headers.remove(SET_COOKIE);
    for v in kept {
        headers.append(SET_COOKIE, v);
    }
}

#[cfg(test)]
mod tests;
