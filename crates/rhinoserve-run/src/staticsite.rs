//! Serving a directory of static files. Shared by the dev runner (in-process) and the hidden
//! `rhinoserve static-server` command that systemd runs as the project's own user.
//!
//! A release's files never change once it is built, so small responses are kept in memory
//! after the first read. That skips the file open, stat and blocking-pool hand-off that
//! otherwise cost several times what proxying a request does. The cache is strictly bounded
//! (entry count, file size, total bytes) and dies with the release's server.

use axum::Router;
use axum::body::{Body, Bytes};
use axum::extract::{Request, State};
use axum::http::{HeaderMap, Method, StatusCode, header};
use axum::middleware::Next;
use axum::response::Response;
use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, RwLock};
use tower_http::services::{ServeDir, ServeFile};

/// Only responses at most this big are cached.
const MAX_FILE: usize = 512 * 1024;
/// Cached bytes in total, per release.
const MAX_TOTAL: usize = 32 * 1024 * 1024;
const MAX_ENTRIES: usize = 2048;

struct Entry {
    headers: HeaderMap,
    body: Bytes,
}

pub struct StaticCache {
    map: RwLock<HashMap<String, Arc<Entry>>>,
    bytes: AtomicUsize,
    max_file: usize,
    max_total: usize,
    max_entries: usize,
}

impl Default for StaticCache {
    fn default() -> Self {
        Self::with_limits(MAX_FILE, MAX_TOTAL, MAX_ENTRIES)
    }
}

impl StaticCache {
    pub fn with_limits(max_file: usize, max_total: usize, max_entries: usize) -> Self {
        Self { map: RwLock::default(), bytes: AtomicUsize::new(0), max_file, max_total, max_entries }
    }

    pub fn cached_bytes(&self) -> usize {
        self.bytes.load(Ordering::Relaxed)
    }

    pub fn len(&self) -> usize {
        self.map.read().unwrap_or_else(|e| e.into_inner()).len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    fn get(&self, path: &str) -> Option<Arc<Entry>> {
        self.map.read().unwrap_or_else(|e| e.into_inner()).get(path).cloned()
    }

    /// Keep `body` for `path` if there is room. Never evicts: a release's file set is fixed, so
    /// once the caps are reached the rest is simply served from disk.
    fn insert(&self, path: String, headers: HeaderMap, body: Bytes) {
        let mut map = self.map.write().unwrap_or_else(|e| e.into_inner());
        if map.len() >= self.max_entries
            || self.cached_bytes() + body.len() > self.max_total
            || map.contains_key(&path)
        {
            return;
        }
        self.bytes.fetch_add(body.len(), Ordering::Relaxed);
        map.insert(path, Arc::new(Entry { headers, body }));
    }
}

/// The cached answer, or a 304 if the client already has this exact version.
fn respond(req: &Request, entry: &Entry) -> Response {
    let last_modified = entry.headers.get(header::LAST_MODIFIED);
    if last_modified.is_some() && last_modified == req.headers().get(header::IF_MODIFIED_SINCE) {
        let mut not_modified = Response::new(Body::empty());
        *not_modified.status_mut() = StatusCode::NOT_MODIFIED;
        for name in [header::LAST_MODIFIED, header::CONTENT_TYPE, header::CACHE_CONTROL, header::ETAG] {
            if let Some(v) = entry.headers.get(&name) {
                not_modified.headers_mut().insert(name, v.clone());
            }
        }
        return not_modified;
    }
    let mut res = Response::new(Body::from(entry.body.clone()));
    *res.headers_mut() = entry.headers.clone();
    res
}

async fn cached(State(cache): State<Arc<StaticCache>>, req: Request, next: Next) -> Response {
    let plain_get = req.method() == Method::GET && !req.headers().contains_key(header::RANGE);
    if plain_get {
        if let Some(entry) = cache.get(req.uri().path()) {
            return respond(&req, &entry);
        }
    }
    let path = plain_get.then(|| req.uri().path().to_string());
    let res = next.run(req).await;
    let Some(path) = path.filter(|_| res.status() == StatusCode::OK) else {
        return res;
    };
    let (parts, body) = res.into_parts();
    let declared = parts.headers.get(header::CONTENT_LENGTH).and_then(|v| v.to_str().ok()?.parse::<usize>().ok());
    if declared.is_none_or(|n| n > cache.max_file) {
        return Response::from_parts(parts, body); // unknown or big: stream it from disk each time
    }
    match axum::body::to_bytes(body, cache.max_file).await {
        Ok(bytes) => {
            cache.insert(path, parts.headers.clone(), bytes.clone());
            Response::from_parts(parts, Body::from(bytes))
        }
        Err(_) => {
            let mut failed = Response::new(Body::empty());
            *failed.status_mut() = StatusCode::INTERNAL_SERVER_ERROR;
            failed
        }
    }
}

pub fn router(root: &Path, spa: bool) -> Router {
    router_with_cache(root, spa, Arc::new(StaticCache::default()))
}

/// Like [`router`], with a cache the caller can inspect (tests).
pub fn router_with_cache(root: &Path, spa: bool, cache: Arc<StaticCache>) -> Router {
    let files = if spa {
        // Unknown paths fall back to the app shell with a 200, as single-page apps expect.
        let index = ServeFile::new(root.join("index.html"));
        Router::new().fallback_service(ServeDir::new(root).fallback(index))
    } else {
        Router::new().fallback_service(ServeDir::new(root))
    };
    files.layer(axum::middleware::from_fn_with_state(cache, cached))
}

/// Serve `root` on `127.0.0.1:port` until the process is killed.
pub async fn serve(root: &Path, port: u16, spa: bool) -> std::io::Result<()> {
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", port)).await?;
    axum::serve(listener, router(root, spa)).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use tower::ServiceExt;

    async fn get(app: &Router, path: &str, extra: &[(&str, &str)]) -> (StatusCode, HeaderMap, Vec<u8>) {
        let mut req = Request::builder().uri(path);
        for (k, v) in extra {
            req = req.header(*k, *v);
        }
        let res = app.clone().oneshot(req.body(Body::empty()).unwrap()).await.unwrap();
        let (parts, body) = res.into_parts();
        (parts.status, parts.headers, axum::body::to_bytes(body, usize::MAX).await.unwrap().to_vec())
    }

    fn site() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("index.html"), "<h1>one</h1>").unwrap();
        std::fs::write(dir.path().join("app.js"), "console.log(1)").unwrap();
        std::fs::create_dir(dir.path().join("sub")).unwrap();
        std::fs::write(dir.path().join("sub/index.html"), "sub page").unwrap();
        dir
    }

    #[tokio::test]
    async fn files_are_served_correctly_and_kept_in_memory_after_the_first_read() {
        let dir = site();
        let cache = Arc::new(StaticCache::default());
        let app = router_with_cache(dir.path(), false, cache.clone());

        let (status, headers, body) = get(&app, "/app.js", &[]).await;
        assert_eq!((status, body.as_slice()), (StatusCode::OK, &b"console.log(1)"[..]));
        assert!(headers.contains_key(header::CONTENT_TYPE) && headers.contains_key(header::LAST_MODIFIED));
        assert_eq!(cache.len(), 1);

        // Change the file on disk: a cache hit still returns the original bytes, which proves it
        // was served from memory (a release's files are immutable, so this is by design).
        std::fs::write(dir.path().join("app.js"), "console.log(2)").unwrap();
        let (_, hit_headers, hit_body) = get(&app, "/app.js", &[]).await;
        assert_eq!(hit_body, b"console.log(1)");
        assert_eq!(hit_headers.get(header::CONTENT_TYPE), headers.get(header::CONTENT_TYPE), "same headers on a hit");
        assert_eq!(hit_headers.get(header::CONTENT_LENGTH), headers.get(header::CONTENT_LENGTH));

        // Index files for directories work and are cached under the path asked for.
        assert_eq!(get(&app, "/", &[]).await.2, b"<h1>one</h1>");
        assert_eq!(get(&app, "/sub/", &[]).await.2, b"sub page");
        assert!(cache.len() >= 3);
        assert_eq!(cache.cached_bytes(), "console.log(1)".len() + "<h1>one</h1>".len() + "sub page".len());
    }

    #[tokio::test]
    async fn only_successful_plain_gets_are_cached() {
        let dir = site();
        let cache = Arc::new(StaticCache::default());
        let app = router_with_cache(dir.path(), false, cache.clone());

        assert_eq!(get(&app, "/missing.txt", &[]).await.0, StatusCode::NOT_FOUND);
        assert!(cache.is_empty(), "404s are never cached");
        assert_eq!(get(&app, "/../../etc/passwd", &[]).await.0, StatusCode::NOT_FOUND, "traversal still goes through the file server's checks");
        assert!(cache.is_empty());

        let (status, _, body) = get(&app, "/app.js", &[("range", "bytes=0-6")]).await;
        assert_eq!((status, body.as_slice()), (StatusCode::PARTIAL_CONTENT, &b"console"[..]));
        assert!(cache.is_empty(), "range requests bypass the cache");

        // HEAD is passed through and must not poison the cache with an empty body.
        let head = app
            .clone()
            .oneshot(Request::builder().method("HEAD").uri("/app.js").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(head.status(), StatusCode::OK);
        assert!(cache.is_empty());
        assert_eq!(get(&app, "/app.js", &[]).await.2, b"console.log(1)", "a later GET still gets the real body");
    }

    #[tokio::test]
    async fn a_client_that_already_has_the_file_gets_a_304() {
        let dir = site();
        let app = router_with_cache(dir.path(), false, Arc::new(StaticCache::default()));
        let (_, headers, _) = get(&app, "/app.js", &[]).await;
        let modified = headers.get(header::LAST_MODIFIED).unwrap().to_str().unwrap().to_string();
        // Served from the cache now, and the conditional request is answered without a body.
        let (status, h, body) = get(&app, "/app.js", &[("if-modified-since", &modified)]).await;
        assert_eq!((status, body.len()), (StatusCode::NOT_MODIFIED, 0));
        assert!(h.contains_key(header::LAST_MODIFIED));
        let (status, _, body) = get(&app, "/app.js", &[("if-modified-since", "Thu, 01 Jan 1970 00:00:00 GMT")]).await;
        assert_eq!((status, body.as_slice()), (StatusCode::OK, &b"console.log(1)"[..]), "a stale copy gets the file");
    }

    #[tokio::test]
    async fn the_cache_is_bounded_in_entries_file_size_and_total_bytes() {
        let dir = tempfile::tempdir().unwrap();
        for i in 0..10 {
            std::fs::write(dir.path().join(format!("f{i}.txt")), format!("file number {i} ....")).unwrap();
        }
        std::fs::write(dir.path().join("big.bin"), vec![b'x'; 5000]).unwrap();

        // At most 3 entries.
        let cache = Arc::new(StaticCache::with_limits(1000, 1_000_000, 3));
        let app = router_with_cache(dir.path(), false, cache.clone());
        for i in 0..10 {
            assert_eq!(get(&app, &format!("/f{i}.txt"), &[]).await.0, StatusCode::OK, "uncached files are still served");
        }
        assert_eq!(cache.len(), 3);

        // Files over the per-file limit are streamed from disk, never held.
        assert_eq!(get(&app, "/big.bin", &[]).await.2.len(), 5000);
        assert!(cache.get("/big.bin").is_none());

        // A total-bytes budget: 20-byte files, 50-byte budget => two fit.
        let small = Arc::new(StaticCache::with_limits(1000, 50, 100));
        let app = router_with_cache(dir.path(), false, small.clone());
        for i in 0..6 {
            get(&app, &format!("/f{i}.txt"), &[]).await;
        }
        assert_eq!(small.len(), 2);
        assert!(small.cached_bytes() <= 50);
    }

    #[tokio::test]
    async fn single_page_apps_fall_back_to_the_shell_with_a_200() {
        let dir = site();
        let app = router_with_cache(dir.path(), true, Arc::new(StaticCache::default()));
        let (status, _, body) = get(&app, "/some/client/route", &[]).await;
        assert_eq!((status, body.as_slice()), (StatusCode::OK, &b"<h1>one</h1>"[..]));
        assert_eq!(get(&app, "/app.js", &[]).await.2, b"console.log(1)");
    }
}
