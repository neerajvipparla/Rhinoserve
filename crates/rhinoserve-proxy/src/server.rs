//! The accept loop behind every listener: the proxy, the fixed public ports and the dashboard.
//!
//! `axum::serve` waits for a client as long as the client likes, so anyone could hold connections
//! open until the server ran out of them. Here each connection knows what it is waiting for its
//! client to do, and for how long:
//!
//! * to send a whole request head, within [`Limits::head`] of connecting or of the last response
//!   (so that is also how long an idle keep-alive connection lasts);
//! * to send more of a request body, or to take more of a response, within [`Limits::stall`].
//!
//! Waiting for an *app* is not limited here; the proxy does that. All listeners share one limit on
//! open connections. At the limit, a new visitor takes the place of the connection that has been
//! idle longest; if every one is in use, visitors wait in the kernel's queue, which costs nothing.
//!
//! One timer per connection covers all of this. hyper's own header timeout would set up a new
//! timer for every request, and could not tell us which connections are idle.

use crate::{MAX_IN_FLIGHT, Proxy, busy};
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
use std::net::SocketAddr;
use std::pin::{Pin, pin};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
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
    /// Open connections over all listeners. A WebSocket counts until it closes.
    pub connections: usize,
    pub head: Duration,
    pub stall: Duration,
}

impl Default for Limits {
    fn default() -> Self {
        Self { connections: 2_000, head: Duration::from_secs(30), stall: Duration::from_secs(60) }
    }
}

/// Milliseconds since the first call, never 0.
fn now() -> u64 {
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
    /// The listener it came from, and whether that is shutting down.
    listener: u64,
    stop: AtomicBool,
    /// Asked to make room for a new visitor, and not to be asked again before it has answered.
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
        let since = self.head.load(Relaxed);
        (since != 0 && self.write.load(Relaxed) == 0).then_some(since)
    }

    /// When the client's time is up, if it is being waited for.
    fn deadline(&self, head: Duration, stall: Duration) -> Option<u64> {
        let stalled = |since: &AtomicU64| Some(since.load(Relaxed)).filter(|s| *s != 0).map(|s| s + stall.as_millis() as u64);
        let idle = self.idle_since().map(|s| s + head.as_millis() as u64);
        [idle, stalled(&self.body), stalled(&self.write)].into_iter().flatten().min()
    }
}

pub(crate) struct Connections {
    limits: Limits,
    slots: Arc<Semaphore>,
    /// Connections still speaking HTTP (not upgraded), to pick an idle one from.
    open: Mutex<HashMap<u64, Arc<Waiting>>>,
    next: AtomicU64,
    last_warning: AtomicU64,
}

impl Connections {
    pub(crate) fn new(limits: Limits) -> Self {
        Self {
            slots: Arc::new(Semaphore::new(limits.connections)),
            limits,
            open: Mutex::default(),
            next: AtomicU64::new(0),
            last_warning: AtomicU64::new(0),
        }
    }

    #[cfg(test)]
    pub(crate) fn free(&self) -> usize {
        self.slots.available_permits()
    }

    fn open(&self) -> std::sync::MutexGuard<'_, HashMap<u64, Arc<Waiting>>> {
        self.open.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Close the connection that has been idle longest, but not one that has only just arrived:
    /// when all others are busy, no visitor would get as far as sending a request.
    // ponytail: looks at every connection (2,000 at most, and only when full); a queue ordered by
    // idle time if the limit ever grows much.
    fn evict(&self) {
        let open = self.open();
        let before = now().saturating_sub(RETRY.as_millis() as u64);
        let idle = open.values().filter(|w| !w.leave.load(Relaxed)).filter_map(|w| Some((w.idle_since()?, w)));
        if let Some((_, longest)) = idle.filter(|(since, _)| *since <= before).min_by_key(|(since, _)| *since) {
            longest.leave.store(true, Relaxed);
            longest.bell.notify_one();
        }
    }

    /// Ask every connection of a listener to finish its request and close.
    fn stop(&self, listener: u64) {
        for w in self.open().values().filter(|w| w.listener == listener) {
            w.stop.store(true, Relaxed);
            w.bell.notify_one();
        }
    }

    /// At most once a minute: whoever causes these could otherwise fill the log.
    fn warn(&self, message: impl FnOnce() -> String) {
        let (last, now) = (self.last_warning.load(Relaxed), now());
        if last == 0 || now - last > 60_000 {
            self.last_warning.store(now, Relaxed);
            tracing::warn!("{}", message());
        }
    }

    async fn slot(&self) -> OwnedSemaphorePermit {
        if let Ok(slot) = self.slots.clone().try_acquire_owned() {
            return slot;
        }
        let mut slot = pin!(self.slots.clone().acquire_owned());
        let began = now();
        // Again and again, because the one picked may get a request just before it is told.
        loop {
            self.evict();
            tokio::select! {
                slot = &mut slot => return slot.expect("never closed"),
                _ = tokio::time::sleep(RETRY) => {}
            }
            if now() - began > 1_000 {
                self.warn(|| format!("all {} connections are in use; new visitors have to wait", self.limits.connections));
            }
        }
    }

    async fn accept(&self, listener: &TcpListener) -> (TcpStream, SocketAddr, OwnedSemaphorePermit) {
        loop {
            match listener.accept().await {
                Ok((stream, peer)) => return (stream, peer, self.slot().await),
                // That client has already gone.
                Err(e) if matches!(e.kind(), ErrorKind::ConnectionAborted | ErrorKind::ConnectionReset | ErrorKind::ConnectionRefused) => {}
                // Most likely out of file descriptors. The visitor stays in the queue, so trying
                // again at once would spin.
                Err(e) => {
                    self.warn(|| format!("cannot accept a connection, trying again: {e}"));
                    self.evict();
                    tokio::time::sleep(RETRY).await;
                }
            }
        }
    }
}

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

/// The client's socket. It owns the connection's slot, so a WebSocket keeps it after the upgrade.
struct ClientIo {
    stream: TcpStream,
    waiting: Arc<Waiting>,
    _slot: OwnedSemaphorePermit,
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
}

impl HttpBody for RequestBody {
    type Data = Bytes;
    type Error = hyper::Error;

    fn poll_frame(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Result<Frame<Bytes>, hyper::Error>>> {
        let polled = Pin::new(&mut self.inner).poll_frame(cx);
        mark(&self.waiting.body, polled.is_pending());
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
    }
}

/// From the start of a request until its response has been handed over completely.
struct Serving(Arc<Waiting>);

impl Serving {
    fn new(waiting: &Arc<Waiting>) -> Self {
        mark(&waiting.head, false);
        Self(waiting.clone())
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
        // Requests being worked on, including ones whose body is slow to arrive. Responses that
        // are still streaming (logs) do not count.
        let working = Arc::new(Semaphore::new(MAX_IN_FLIGHT));
        self.serve_with(listener.into(), shutdown, move |peer, mut req| {
            let place = working.clone().try_acquire_owned();
            req.extensions_mut().insert(ConnectInfo(peer));
            let response = service.call(req);
            async move {
                match place {
                    Ok(_place) => response.await.unwrap_or_else(|never: Infallible| match never {}),
                    Err(_) => busy("the dashboard is busy; try again in a moment"),
                }
            }
        })
        .await;
        Ok(())
    }

    /// Accept connections until `shutdown` resolves, then let the open ones finish their request.
    /// If this future is dropped instead, the listener closes and open connections carry on.
    pub(crate) async fn serve_with<H, F>(self: Arc<Self>, listener: Arc<TcpListener>, shutdown: impl Future<Output = ()>, handler: H)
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
        let mut shutdown = pin!(shutdown);
        loop {
            let (stream, peer, slot) = tokio::select! {
                _ = &mut shutdown => break,
                accepted = self.connections.accept(&listener) => accepted,
            };
            // Listed here, not in its task, so that a shutdown cannot miss it.
            let waiting = Arc::new(Waiting { listener: id, ..Default::default() });
            mark(&waiting.head, true);
            let listed = Listed::new(&self, waiting.clone());
            let io = ClientIo { stream, waiting, _slot: slot };
            let connection = self.clone().serve_connection(io, listed, peer, handler.clone());
            let unfinished = unfinished.clone();
            tokio::spawn(async move {
                connection.await;
                drop(unfinished);
            });
        }
        drop(listener);
        self.connections.stop(id);
        drop(unfinished);
        finished.closed().await;
    }

    async fn serve_connection<H, F>(self: Arc<Self>, io: ClientIo, listed: Listed, peer: SocketAddr, handler: H)
    where
        H: Fn(SocketAddr, Request) -> F + Send + Sync + 'static,
        F: Future<Output = Response> + Send + 'static,
    {
        let Limits { head, stall, .. } = self.connections.limits;
        let local_proxy = self.is_trusting_local_forwarding() && peer.ip().to_canonical().is_loopback();
        let head = if local_proxy { LOCAL_PROXY_HEAD } else { head };

        let waiting = io.waiting.clone();
        let service = service_fn(|req: hyper::Request<Incoming>| {
            let serving = Serving::new(&waiting);
            let response = handler(
                peer,
                req.map(|inner| {
                    if inner.is_end_stream() { Body::empty() } else { Body::new(RequestBody { inner, waiting: waiting.clone() }) }
                }),
            );
            async move { Ok::<_, Infallible>(response.await.map(|inner| ResponseBody { inner, _serving: serving })) }
        });
        let mut connection = pin!(http1::Builder::new().max_buf_size(MAX_HEAD).serve_connection(TokioIo::new(io), service).with_upgrades());

        // Woken at least this often, every wait is noticed the moment its time is up.
        let round = head.min(stall);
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
                    // Unless it has just got a request: then another one has to go.
                    if waiting.leave.swap(false, Relaxed) && waiting.idle_since().is_some() {
                        break;
                    }
                }
                _ = &mut timer => {
                    let now = now();
                    let left = match waiting.deadline(head, stall) {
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
        connections.evict();
        assert_eq!(leaving(), [false, true, false, false, false], "the one idle longest");
        // That one is still on its way out. Picking it again would make this visitor wait.
        connections.evict();
        assert_eq!(leaving(), [false, true, true, false, false]);
        connections.evict();
        connections.evict();
        assert_eq!(leaving(), [true, true, true, false, false], "one is being served, and one has only just arrived");
    }
}
