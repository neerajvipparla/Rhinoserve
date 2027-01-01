//! The accept loop behind every listener: the proxy, the fixed public ports and the dashboard.
//!
//! `axum::serve` waits for a client as long as the client likes, so anyone could hold connections
//! open until the server ran out of them. Here each connection knows what it is waiting for its
//! client to do, and for how long:
//!
//! * to send a whole request head, within [`Limits::head`] of connecting or of the last response
//!   (so that is also how long an idle keep-alive connection lasts);
//! * to send more of a request body, or to take more of a response, within [`Limits::stall`]. The
//!   dashboard wants the *whole* body within [`Limits::head`], unless the one who reads it knows who
//!   is sending and asked for a [`LongBody`].
//!
//! Waiting for an *app* is not limited here; the proxy does that. All listeners share one limit on
//! open connections. At the limit, a new visitor takes the place of the connection that has been
//! idle longest; if every one is in use, visitors wait in the kernel's queue, which costs nothing.
//! The dashboard's own port has some connections of its own on top, so that its owner can get in
//! and stop whatever uses up the rest.
//!
//! One address gets about half of the connections. Past that its own idle ones make room, or it is
//! refused. A reverse proxy on this machine carries many visitors, so there the proxy counts each
//! visitor's requests instead (see [`Connections::visit`]).
//!
//! One timer per connection covers all of this. hyper's own header timeout would set up a new
//! timer for every request, and could not tell us which connections are idle.

use crate::shares::{Share, Shares, visitor};
use crate::{MAX_IN_FLIGHT, Proxy, busy, forwarded_for, too_many};
use axum::Router;
use axum::body::Body;
use axum::extract::{ConnectInfo, Request};
use axum::response::Response;
use bytes::Bytes;
use http_body::{Body as HttpBody, Frame, SizeHint};
use hyper::body::Incoming;
use hyper::server::conn::http1;
use hyper::service::{Service, service_fn};
use hyper_util::rt::TokioIo;
use hyper_util::service::TowerToHyperService;
use std::collections::HashMap;
use std::convert::Infallible;
use std::future::Future;
use std::io::{self, ErrorKind, IoSlice};
use std::net::{IpAddr, SocketAddr};
use std::os::fd::{AsRawFd, RawFd};
use std::pin::{Pin, pin};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed, Ordering::SeqCst};
use std::sync::{Arc, LazyLock, Mutex};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Notify, OwnedSemaphorePermit, Semaphore, watch};

/// Buffer for reading requests. hyper answers 431 to a head that fills it.
const MAX_HEAD: usize = 64 * 1024;
/// Head timeout for connections from a trusted reverse proxy on this machine. Longer than the two
/// minutes Caddy keeps an idle connection, so we never close one it is about to use again.
const LOCAL_PROXY_HEAD: Duration = Duration::from_secs(150);
/// How long to wait before trying again when there is no room for a connection, and how long a new
/// one is left alone.
const RETRY: Duration = Duration::from_millis(50);
/// Files and sockets this process may have open: a visitor and an app connection for each of
/// [`Limits::connections`], idle connections to apps, and room to spare.
const OPEN_FILES: libc::rlim_t = 10_240;

pub(crate) struct Limits {
    /// Open connections over all listeners, and how many of them one address may have. A WebSocket
    /// counts until it closes.
    pub connections: (usize, usize),
    /// The same for the dashboard's own port: more connections that nobody else can use, and how
    /// many one address may have on that port.
    pub dashboard: (usize, usize),
    pub head: Duration,
    pub stall: Duration,
    /// How long a request may wait for a place at its app. The app is not being waited for yet.
    pub place: Duration,
    /// How long an app may take to send response headers, once it has the whole request.
    pub answer: Duration,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            connections: (2_000, 1_000),
            dashboard: (200, 100),
            head: Duration::from_secs(30),
            stall: Duration::from_secs(60),
            place: Duration::from_secs(5),
            answer: Duration::from_secs(120),
        }
    }
}

/// Which limits apply to a listener.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum Port {
    #[default]
    Apps,
    Dashboard,
}

/// Milliseconds since the first call, never 0.
pub(crate) fn now() -> u64 {
    static START: LazyLock<Instant> = LazyLock::new(Instant::now);
    START.elapsed().as_millis() as u64 + 1
}

/// What one connection is waiting for its client to do: when each wait began, or 0 for none.
#[derive(Default)]
struct Waiting {
    /// To send a request. Nothing is being served, so this connection can be dropped.
    head: AtomicU64,
    /// To send more of a request body.
    body: AtomicU64,
    /// To take more of a response.
    write: AtomicU64,
    /// Whether some of the request body may still be unread.
    uploading: AtomicBool,
    /// The visitor, unless this is a proxy on this machine that carries many.
    address: Option<IpAddr>,
    port: Port,
    /// Whether it has one of the dashboard's own connections.
    reserved: bool,
    /// The listener it came from, and whether that is shutting down.
    listener: u64,
    stop: AtomicBool,
    /// It has to make room for a new visitor. There is no way back from this.
    leave: AtomicBool,
    /// Rung when `stop` or `leave` is set.
    bell: Notify,
}

fn mark(since: &AtomicU64, waiting: bool) {
    match since.load(Relaxed) {
        0 if waiting => since.store(now(), Relaxed),
        began if began != 0 && !waiting => since.store(0, Relaxed),
        _ => {}
    }
}

impl Waiting {
    /// Since when this connection has been doing nothing, if it is.
    fn idle_since(&self) -> Option<u64> {
        // The end of a response may still be on its way out to a slow client.
        let since = self.head.load(SeqCst);
        (since != 0 && self.write.load(Relaxed) == 0).then_some(since)
    }

    /// When the client's time is up, if it is being waited for.
    fn deadline(&self, head: Duration, body: Duration, stall: Duration) -> Option<u64> {
        let stalled = |since: &AtomicU64, limit: Duration| Some(since.load(Relaxed)).filter(|s| *s != 0).map(|s| s + limit.as_millis() as u64);
        let idle = self.idle_since().map(|s| s + head.as_millis() as u64);
        [idle, stalled(&self.body, body), stalled(&self.write, stall)].into_iter().flatten().min()
    }

    /// Make this connection close, if it is idle. Should a request arrive this very moment, we see
    /// it here, or [`Serving::new`] sees that it came too late, or both, in which case the
    /// connection still closes. One of them always does because of the strict ordering.
    fn dismiss(&self) -> bool {
        self.leave.store(true, SeqCst);
        if self.idle_since().is_none() {
            self.leave.store(false, SeqCst);
            return false;
        }
        self.bell.notify_one();
        true
    }
}

/// A warning that is logged at most once a minute: whoever causes it could otherwise fill the log.
#[derive(Default)]
struct Warning(AtomicU64);

impl Warning {
    /// Whether to log it now.
    fn due(&self) -> bool {
        let (last, now) = (self.0.load(Relaxed), now());
        let due = last == 0 || now - last > 60_000;
        if due {
            self.0.store(now, Relaxed);
        }
        due
    }
}

/// A number of connections, and how many of them each visitor has.
struct Pool {
    slots: Arc<Semaphore>,
    shares: Arc<Shares>,
    most: usize,
}

impl Pool {
    fn new((slots, most): (usize, usize)) -> Self {
        Self { slots: Arc::new(Semaphore::new(slots)), shares: Arc::default(), most }
    }
}

pub(crate) struct Connections {
    pub(crate) limits: Limits,
    apps: Pool,
    dashboard: Pool,
    /// Connections still speaking HTTP (not upgraded), to pick an idle one from.
    open: Mutex<HashMap<u64, Arc<Waiting>>>,
    next: AtomicU64,
    full: Warning,
    out_of_files: Warning,
    one_address: Warning,
}

impl Connections {
    pub(crate) fn new(limits: Limits) -> Self {
        Self {
            apps: Pool::new(limits.connections),
            dashboard: Pool::new(limits.dashboard),
            limits,
            open: Mutex::default(),
            next: AtomicU64::new(0),
            full: Warning::default(),
            out_of_files: Warning::default(),
            one_address: Warning::default(),
        }
    }

    /// Free slots, and visitors who have any.
    #[cfg(test)]
    pub(crate) fn free(&self) -> (usize, usize) {
        (self.apps.slots.available_permits(), self.apps.shares.visitors())
    }

    /// Count a request that a reverse proxy on this machine passed on as one connection of the
    /// visitor it came from: that is what it takes up. `None` if they have too many already.
    pub(crate) fn visit(&self, ip: IpAddr) -> Option<Share> {
        self.apps.shares.take(ip, self.apps.most)
    }

    fn open(&self) -> std::sync::MutexGuard<'_, HashMap<u64, Arc<Waiting>>> {
        self.open.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Of the connections that `may` go, close the one that has been idle longest, but not one that
    /// has only just arrived: when all others are busy, no visitor would get as far as sending a
    /// request. Says whether there was one.
    // ponytail: looks at every connection (2,200 at most, and only at a limit); a queue ordered by
    // idle time if the limit ever grows much.
    fn evict(&self, may: impl Fn(&Waiting) -> bool) -> bool {
        let open = self.open();
        let before = now().saturating_sub(RETRY.as_millis() as u64);
        loop {
            let idle = open.values().filter(|w| !w.leave.load(Relaxed) && may(w)).filter_map(|w| Some((w.idle_since()?, w)));
            match idle.filter(|(since, _)| *since <= before).min_by_key(|(since, _)| *since) {
                None => return false,
                Some((_, longest)) if longest.dismiss() => return true,
                // It got a request this very moment, so it is not idle any more.
                Some(_) => {}
            }
        }
    }

    /// Ask every connection of a listener to finish its request and close.
    fn stop(&self, listener: u64) {
        for w in self.open().values().filter(|w| w.listener == listener) {
            w.stop.store(true, Relaxed);
            w.bell.notify_one();
        }
    }

    /// One more connection for this address. At its limit its own longest idle one makes room.
    fn share(&self, port: Port, address: IpAddr) -> Option<Share> {
        let pool = if port == Port::Dashboard { &self.dashboard } else { &self.apps };
        pool.shares.take(address, pool.most).or_else(|| {
            self.evict(|w| w.port == port && w.address == Some(address)).then(|| pool.shares.take(address, usize::MAX))?
        })
    }

    /// A slot, and whether it is one of the dashboard's own. Those are used last, so that they are
    /// there when all others are taken.
    async fn slot(&self, port: Port) -> (OwnedSemaphorePermit, bool) {
        let dashboard = port == Port::Dashboard;
        if let Ok(slot) = self.apps.slots.clone().try_acquire_owned() {
            return (slot, false);
        }
        if dashboard && let Ok(slot) = self.dashboard.slots.clone().try_acquire_owned() {
            return (slot, true);
        }
        let mut slot = pin!(self.apps.slots.clone().acquire_owned());
        let mut reserved = pin!(self.dashboard.slots.clone().acquire_owned());
        let began = now();
        // Again and again: none may have been idle just now.
        loop {
            self.evict(|w| dashboard || !w.reserved);
            tokio::select! {
                slot = &mut slot => return (slot.expect("never closed"), false),
                slot = &mut reserved, if dashboard => return (slot.expect("never closed"), true),
                _ = tokio::time::sleep(RETRY) => {}
            }
            if now() - began > 1_000 && self.full.due() {
                tracing::warn!("all {} connections are in use; new visitors have to wait", self.limits.connections.0);
            }
        }
    }

    /// The next visitor who can be served. `carries_others` tells a proxy on this machine from a
    /// visitor.
    async fn accept(&self, listener: &TcpListener, port: Port, carries_others: impl Fn(IpAddr) -> bool) -> Accepted {
        loop {
            match listener.accept().await {
                Ok((stream, peer)) => {
                    let address = (!carries_others(peer.ip())).then(|| visitor(peer.ip()));
                    let share = address.map(|address| self.share(port, address));
                    if matches!(share, Some(None)) {
                        if self.one_address.due() {
                            let most = if port == Port::Dashboard { self.dashboard.most } else { self.apps.most };
                            tracing::warn!("{} has {most} connections in use; more from there are refused", peer.ip());
                        }
                        continue;
                    }
                    let (slot, reserved) = self.slot(port).await;
                    return Accepted { stream, peer, address, reserved, _place: (slot, share.flatten()) };
                }
                // That client has already gone.
                Err(e) if matches!(e.kind(), ErrorKind::ConnectionAborted | ErrorKind::ConnectionReset | ErrorKind::ConnectionRefused) => {}
                // Most likely out of file descriptors. The visitor stays in the queue, so trying
                // again at once would spin.
                Err(e) => {
                    if self.out_of_files.due() {
                        tracing::warn!("cannot accept a connection, trying again: {e}");
                    }
                    self.evict(|_| true);
                    tokio::time::sleep(RETRY).await;
                }
            }
        }
    }
}

struct Accepted {
    stream: TcpStream,
    peer: SocketAddr,
    address: Option<IpAddr>,
    reserved: bool,
    _place: Place,
}

/// What a connection takes up for as long as it is open.
type Place = (OwnedSemaphorePermit, Option<Share>);

/// Lets a connection be picked for closing for as long as this exists.
struct Listed {
    proxy: Arc<Proxy>,
    id: u64,
}

impl Listed {
    fn new(proxy: &Arc<Proxy>, waiting: Arc<Waiting>) -> Self {
        let id = proxy.connections.next.fetch_add(1, Relaxed);
        proxy.connections.open().insert(id, waiting);
        Self { proxy: proxy.clone(), id }
    }
}

impl Drop for Listed {
    fn drop(&mut self) {
        self.proxy.connections.open().remove(&self.id);
    }
}

/// The client's socket. It owns the connection's place, so a WebSocket keeps it after the upgrade.
struct ClientIo {
    stream: TcpStream,
    waiting: Arc<Waiting>,
    _place: Place,
}

impl ClientIo {
    fn wrote(&self, result: Poll<io::Result<usize>>) -> Poll<io::Result<usize>> {
        let was_stuck = self.waiting.write.load(Relaxed) != 0;
        if was_stuck || result.is_pending() {
            mark(&self.waiting.write, result.is_pending());
            // The time to send the next request starts once the client has taken this response.
            if self.waiting.head.load(Relaxed) != 0 {
                self.waiting.head.store(now(), Relaxed);
            }
        }
        result
    }
}

impl AsyncRead for ClientIo {
    fn poll_read(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_read(cx, buf)
    }
}

impl AsyncWrite for ClientIo {
    fn poll_write(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<io::Result<usize>> {
        let result = Pin::new(&mut self.stream).poll_write(cx, buf);
        self.wrote(result)
    }

    fn poll_write_vectored(mut self: Pin<&mut Self>, cx: &mut Context<'_>, bufs: &[IoSlice<'_>]) -> Poll<io::Result<usize>> {
        let result = Pin::new(&mut self.stream).poll_write_vectored(cx, bufs);
        self.wrote(result)
    }

    fn is_write_vectored(&self) -> bool {
        self.stream.is_write_vectored()
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_shutdown(cx)
    }
}

/// A request body, noting when its reader is waiting for the client.
struct RequestBody {
    inner: Incoming,
    waiting: Arc<Waiting>,
    /// Count each wait by itself, not from the first one to the end of the body. Then a byte now and
    /// then keeps a request going for ever.
    piece_by_piece: Arc<AtomicBool>,
}

impl RequestBody {
    fn new(inner: Incoming, waiting: &Arc<Waiting>, piece_by_piece: Arc<AtomicBool>) -> Self {
        waiting.uploading.store(true, Relaxed);
        Self { inner, waiting: waiting.clone(), piece_by_piece }
    }
}

/// Comes with every request to the dashboard, as an extension.
#[derive(Clone)]
pub struct LongBody(Arc<AtomicBool>);

impl LongBody {
    /// Let this request's body take as long as it needs, as long as something of it arrives every
    /// [`Limits::head`]. Only for a sender who has signed in, and with a limit of its own on how long
    /// and how many: each holds one of the dashboard's places.
    pub fn allow(&self) {
        self.0.store(true, Relaxed);
    }
}

impl HttpBody for RequestBody {
    type Data = Bytes;
    type Error = hyper::Error;

    fn poll_frame(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Result<Frame<Bytes>, hyper::Error>>> {
        let polled = Pin::new(&mut self.inner).poll_frame(cx);
        let waiting = match &polled {
            Poll::Pending => true,
            Poll::Ready(Some(Ok(_))) => !self.piece_by_piece.load(Relaxed) && !self.inner.is_end_stream(),
            Poll::Ready(_) => false,
        };
        mark(&self.waiting.body, waiting);
        polled
    }

    fn is_end_stream(&self) -> bool {
        self.inner.is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        self.inner.size_hint()
    }
}

impl Drop for RequestBody {
    fn drop(&mut self) {
        mark(&self.waiting.body, false);
        self.waiting.uploading.store(false, Relaxed);
    }
}

/// From the start of a request until its response has been handed over completely.
struct Serving(Arc<Waiting>);

impl Serving {
    /// `None` if this connection has already been told to go (see [`Waiting::dismiss`]).
    fn new(waiting: &Arc<Waiting>) -> Option<Self> {
        waiting.head.store(0, SeqCst);
        (!waiting.leave.load(SeqCst)).then(|| Self(waiting.clone()))
    }
}

impl Drop for Serving {
    fn drop(&mut self) {
        mark(&self.0.head, true);
    }
}

struct ResponseBody {
    inner: Body,
    _serving: Serving,
}

impl HttpBody for ResponseBody {
    type Data = Bytes;
    type Error = axum::Error;

    fn poll_frame(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Result<Frame<Bytes>, axum::Error>>> {
        Pin::new(&mut self.inner).poll_frame(cx)
    }

    fn is_end_stream(&self) -> bool {
        self.inner.is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        self.inner.size_hint()
    }
}

impl Proxy {
    /// Serve `router` (the dashboard) under the same limits as the proxy.
    pub async fn serve_router(
        self: Arc<Self>,
        listener: TcpListener,
        router: Router,
        shutdown: impl Future<Output = ()> + Send + 'static,
    ) -> io::Result<()> {
        let service = TowerToHyperService::new(router);
        // Requests being worked on, including ones whose body is slow to arrive, and how many of
        // them each visitor has. Responses that are still streaming (logs) do not count.
        let working = Arc::new(Semaphore::new(MAX_IN_FLIGHT));
        let shares = Arc::<Shares>::default();
        self.serve_with(Port::Dashboard, listener.into(), shutdown, move |peer, mut req| {
            // Our own proxy passes the dashboard's hostname on to this port.
            let forwarded = peer.ip().to_canonical().is_loopback().then(|| forwarded_for(req.headers())).flatten();
            let share = shares.take(forwarded.unwrap_or(peer.ip()), MAX_IN_FLIGHT / 2);
            let place = working.clone().try_acquire_owned();
            req.extensions_mut().insert(ConnectInfo(peer));
            let response = service.call(req);
            async move {
                match (share, place) {
                    (Some(_share), Ok(_place)) => response.await.unwrap_or_else(|never: Infallible| match never {}),
                    (None, _) => too_many(),
                    (_, Err(_)) => busy("the dashboard is busy; try again in a moment"),
                }
            }
        })
        .await;
        Ok(())
    }

    /// Whether a connection from this address is a reverse proxy we believe (see
    /// [`Proxy::trust_local_forwarding`]), which speaks for many visitors. The dashboard believes
    /// any on this machine, because the proxy itself is one.
    fn carries_others(&self, port: Port, peer: IpAddr) -> bool {
        peer.to_canonical().is_loopback() && (port == Port::Dashboard || self.is_trusting_local_forwarding())
    }

    /// Accept connections until `shutdown` resolves, then wait for the open ones to finish their
    /// request and close. If this future is dropped instead, they do so without anyone waiting.
    pub(crate) async fn serve_with<H, F>(self: Arc<Self>, port: Port, listener: Arc<TcpListener>, shutdown: impl Future<Output = ()>, handler: H)
    where
        H: Fn(SocketAddr, Request) -> F + Clone + Send + Sync + 'static,
        F: Future<Output = Response> + Send + 'static,
    {
        // Notices clients that vanished without a word (a WebSocket can be silent for hours).
        // Accepted sockets inherit it.
        let keepalive = socket2::TcpKeepalive::new().with_time(Duration::from_secs(120)).with_interval(Duration::from_secs(30));
        if let Err(e) = socket2::SockRef::from(&*listener).set_tcp_keepalive(&keepalive) {
            tracing::warn!("turning on TCP keep-alive: {e}");
        }
        let id = self.connections.next.fetch_add(1, Relaxed);
        let (finished, unfinished) = watch::channel(());
        let closing = Closing(self.clone(), id);
        let mut shutdown = pin!(shutdown);
        loop {
            let Accepted { stream, peer, address, reserved, _place } = tokio::select! {
                _ = &mut shutdown => break,
                accepted = self.connections.accept(&listener, port, |ip| self.carries_others(port, ip)) => accepted,
            };
            // Listed here, not in its task, so that a shutdown cannot miss it.
            let waiting = Arc::new(Waiting { address, port, reserved, listener: id, ..Default::default() });
            mark(&waiting.head, true);
            let listed = Listed::new(&self, waiting.clone());
            let io = ClientIo { stream, waiting, _place };
            let connection = self.clone().serve_connection(io, listed, peer, handler.clone());
            let unfinished = unfinished.clone();
            tokio::spawn(async move {
                connection.await;
                drop(unfinished);
            });
        }
        drop(listener);
        drop((closing, unfinished));
        finished.closed().await;
    }

    async fn serve_connection<H, F>(self: Arc<Self>, io: ClientIo, listed: Listed, peer: SocketAddr, handler: H)
    where
        H: Fn(SocketAddr, Request) -> F + Send + Sync + 'static,
        F: Future<Output = Response> + Send + 'static,
    {
        let Limits { head, stall, .. } = self.connections.limits;
        // Woken at least this often, every wait is noticed the moment its time is up.
        let round = head.min(stall);
        let waiting = io.waiting.clone();
        let dashboard = waiting.port == Port::Dashboard;
        let body = if dashboard { head } else { stall };
        let head = if self.is_trusting_local_forwarding() && peer.ip().to_canonical().is_loopback() { LOCAL_PROXY_HEAD } else { head };

        let socket = io.stream.as_raw_fd();
        let service = service_fn(|mut req: hyper::Request<Incoming>| {
            let piece_by_piece = Arc::new(AtomicBool::new(!dashboard));
            if dashboard {
                req.extensions_mut().insert(LongBody(piece_by_piece.clone()));
            }
            let response = Serving::new(&waiting).map(|serving| {
                let body = |inner: Incoming| {
                    if inner.is_end_stream() { Body::empty() } else { Body::new(RequestBody::new(inner, &waiting, piece_by_piece)) }
                };
                (handler(peer, req.map(body)), serving)
            });
            async move {
                // An error closes the connection without an answer, as if the request had come a
                // moment later. Browsers then send it again on a new one.
                let (response, serving) = response.ok_or("this connection was closed to make room")?;
                Ok::<_, &str>(response.await.map(|inner| ResponseBody { inner, _serving: serving }))
            }
        });
        let mut connection = pin!(http1::Builder::new().max_buf_size(MAX_HEAD).serve_connection(TokioIo::new(io), service).with_upgrades());

        let mut timer = pin!(tokio::time::sleep(round));
        let mut stopping = false;
        loop {
            tokio::select! {
                // First, so that a request which has just arrived is seen before giving up on it.
                biased;
                result = &mut connection => {
                    if let Err(e) = result {
                        tracing::trace!("connection from {peer}: {e}");
                    }
                    break;
                }
                _ = waiting.bell.notified() => {
                    if waiting.stop.load(Relaxed) && !stopping {
                        stopping = true;
                        connection.as_mut().graceful_shutdown();
                    }
                    if waiting.leave.load(SeqCst) {
                        break;
                    }
                }
                _ = &mut timer => {
                    // hyper notices this by itself, unless the client sent something after its
                    // request. An app with nothing to say could then hold the connection for ever.
                    if !waiting.uploading.load(Relaxed) && hung_up(socket) {
                        break;
                    }
                    let now = now();
                    let left = match waiting.deadline(head, body, stall) {
                        Some(deadline) if deadline <= now => break,
                        Some(deadline) => Duration::from_millis(deadline - now).min(round),
                        None => round,
                    };
                    timer.as_mut().reset(tokio::time::Instant::now() + left);
                }
            }
        }
        drop(listed); // before its slot is free, so that nobody picks it for closing again
    }
}

/// Asks the connections of a listener to finish when that listener closes, however it does.
struct Closing(Arc<Proxy>, u64);

impl Drop for Closing {
    fn drop(&mut self) {
        self.0.connections.stop(self.1);
    }
}

/// Whether the other side has closed this socket, even if it sent something first that nobody has
/// read. `socket` has to be open.
fn hung_up(socket: RawFd) -> bool {
    #[cfg(target_os = "linux")]
    const CLOSED: libc::c_short = libc::POLLRDHUP;
    #[cfg(not(target_os = "linux"))]
    const CLOSED: libc::c_short = libc::POLLHUP;
    let mut poll = libc::pollfd { fd: socket, events: CLOSED, revents: 0 };
    // SAFETY: one valid pollfd, and no waiting.
    unsafe { libc::poll(&mut poll, 1, 0) == 1 && poll.revents & (CLOSED | libc::POLLHUP | libc::POLLERR) != 0 }
}

/// Allow this process to open as many sockets as the connection limit needs. systemd starts
/// services with a limit of 1,024 that they may raise themselves.
pub fn raise_open_files_limit() {
    let mut limit = libc::rlimit { rlim_cur: 0, rlim_max: 0 };
    // SAFETY: both calls only read or write the struct they are given.
    unsafe {
        if libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) != 0 {
            return;
        }
        let wanted = OPEN_FILES.min(limit.rlim_max);
        if limit.rlim_cur < wanted {
            limit.rlim_cur = wanted;
            libc::setrlimit(libc::RLIMIT_NOFILE, &limit);
        }
    }
    if limit.rlim_cur < OPEN_FILES {
        tracing::warn!("only {} files and sockets can be open at once; raise the limit (`LimitNOFILE` in a systemd unit, or `ulimit -n`) to serve many visitors", limit.rlim_cur);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_new_visitor_replaces_another_connection_but_never_a_busy_or_a_new_one() {
        let connections = Connections::new(Limits::default());
        let start = now();
        std::thread::sleep(RETRY * 2);
        let just_arrived = now();
        let waiting: Vec<_> = [start + 2, start, start + 1, 0, just_arrived].into_iter().map(|since| Arc::new(Waiting { head: AtomicU64::new(since), ..Default::default() })).collect();
        connections.open().extend((0..).zip(waiting.clone()));
        let leaving = || waiting.iter().map(|w| w.leave.load(Relaxed)).collect::<Vec<_>>();
        connections.evict(|_| true);
        assert_eq!(leaving(), [false, true, false, false, false], "the one idle longest");
        // That one is still on its way out. Picking it again would make this visitor wait.
        connections.evict(|_| true);
        assert_eq!(leaving(), [false, true, true, false, false]);
        connections.evict(|_| true);
        connections.evict(|_| true);
        assert_eq!(leaving(), [true, true, true, false, false], "one is being served, and one has only just arrived");
    }

    #[test]
    fn a_warning_is_not_repeated_and_does_not_hide_another() {
        let connections = Connections::new(Limits::default());
        assert!(connections.full.due() && !connections.full.due());
        assert!(connections.out_of_files.due() && connections.one_address.due(), "these have other causes");
    }

    #[test]
    fn a_connection_told_to_leave_serves_no_further_request() {
        let waiting = Arc::new(Waiting { head: AtomicU64::new(1), ..Default::default() });
        let serving = Serving::new(&waiting).unwrap();
        assert!(!waiting.dismiss(), "it is busy");
        drop(serving);
        assert!(waiting.dismiss());
        assert!(Serving::new(&waiting).is_none(), "otherwise a visitor could keep more than their share by being quick");
    }
}
