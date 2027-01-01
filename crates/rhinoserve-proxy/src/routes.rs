//! Per-route request counters: how many requests each endpoint of a project served, and how many
//! it did not.
//!
//! A request path is collapsed into a *pattern* so that `/orders/42` and `/orders/97` count
//! together as `GET /orders/:id`. Ids, UUIDs, hashes and long tokens become `:id`; at most
//! [`MAX_SEGMENTS`] segments are kept. The number of patterns a project can have is capped
//! ([`MAX_ROUTES`]); anything beyond that is counted under [`OTHER`], so a scanner probing random
//! paths cannot grow memory without bound.
//!
//! The request path stays allocation-free: the pattern is built in a stack buffer and looked up
//! in a map keyed by `&str`. Only the first request to a new pattern takes a write lock.

use crate::FxMap;
use crate::stats::{ProjectStats, Snapshot};
use std::sync::{Arc, RwLock};

/// Distinct patterns tracked per project, not counting [`OTHER`].
pub const MAX_ROUTES: usize = 64;
/// Where requests land once a project has [`MAX_ROUTES`] patterns.
pub const OTHER: &str = "(other)";
const MAX_SEGMENTS: usize = 8;
const KEY_BYTES: usize = 192;

const METHODS: [&str; 9] = ["GET", "POST", "PUT", "PATCH", "DELETE", "HEAD", "OPTIONS", "CONNECT", "TRACE"];

fn is_hex(s: &str) -> bool {
    s.bytes().all(|b| b.is_ascii_hexdigit())
}

fn is_uuid(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() == 36
        && b.iter().enumerate().all(|(i, c)| match i {
            8 | 13 | 18 | 23 => *c == b'-',
            _ => c.is_ascii_hexdigit(),
        })
}

/// Does this path segment look like data (an id) rather than part of the route's name?
fn is_dynamic(seg: &str) -> bool {
    if seg.is_empty() {
        return false;
    }
    let digits = seg.bytes().filter(u8::is_ascii_digit).count();
    let letters = seg.bytes().filter(u8::is_ascii_alphabetic).count();
    digits == seg.len()
        || is_uuid(seg)
        || (seg.len() >= 16 && is_hex(seg))
        || seg.len() > 32
        // Mixed letters and digits at some length: opaque ids such as `a1b2c3d4e5f6` or `x7Kq9...`.
        || (seg.len() >= 12 && digits > 0 && letters > 0)
}

/// A hash inside a file name (`main.4f3a2b1c.js`).
fn is_hash_part(part: &str) -> bool {
    part.len() >= 8 && is_hex(part) && part.bytes().any(|b| b.is_ascii_digit())
}

/// Fixed-size output buffer that silently stops accepting bytes when full.
struct Out<'a> {
    buf: &'a mut [u8],
    len: usize,
    full: bool,
}

impl Out<'_> {
    fn push(&mut self, s: &str) {
        // Keep 2 bytes in reserve for a closing "/*".
        if self.full || self.len + s.len() + 2 > self.buf.len() {
            self.full = true;
            return;
        }
        self.buf[self.len..self.len + s.len()].copy_from_slice(s.as_bytes());
        self.len += s.len();
    }
}

fn push_segment(out: &mut Out, seg: &str) {
    out.push("/");
    if seg.contains('.') {
        // A file name: keep the shape (`main.:id.js`) so assets with hashed names still group.
        for (i, part) in seg.split('.').enumerate() {
            if i > 0 {
                out.push(".");
            }
            out.push(if i > 0 && is_hash_part(part) || is_dynamic(part) { ":id" } else { part });
        }
    } else if is_dynamic(seg) {
        out.push(":id");
    } else {
        out.push(seg);
    }
}

/// `"METHOD /pattern"` for a request, built in `buf`. The path must not include a query string
/// (`Uri::path()` does not). Returns [`OTHER`] if nothing sensible fits.
pub fn route_key<'a>(method: &str, path: &str, buf: &'a mut [u8]) -> &'a str {
    let method = if METHODS.contains(&method) { method } else { "OTHER" };
    let mut out = Out { buf, len: 0, full: false };
    out.push(method);
    out.push(" ");
    let mut segments = path.split('/').filter(|s| !s.is_empty());
    let mut any = false;
    for (n, seg) in segments.by_ref().enumerate() {
        if n == MAX_SEGMENTS {
            out.push("/*");
            any = true;
            break;
        }
        push_segment(&mut out, seg);
        any = true;
    }
    if !any {
        out.push("/");
    }
    if out.full {
        // Too long to keep exactly: the part that fit, then a wildcard.
        let len = out.len;
        out.buf[len..len + 2].copy_from_slice(b"/*");
        out.len += 2;
    }
    let len = out.len;
    // Only ASCII is ever copied in whole segments, but guard anyway.
    std::str::from_utf8(&buf[..len]).unwrap_or(OTHER)
}

/// The counters of every route of one project.
pub struct RouteStats {
    map: RwLock<FxMap<Box<str>, Arc<ProjectStats>>>,
    other: Arc<ProjectStats>,
    max: usize,
}

impl Default for RouteStats {
    fn default() -> Self {
        Self::with_max(MAX_ROUTES)
    }
}

impl RouteStats {
    pub fn with_max(max: usize) -> Self {
        Self { map: RwLock::default(), other: Arc::default(), max }
    }

    /// The counters for this request's route, created on first use while there is room.
    pub fn get(&self, method: &str, path: &str) -> Arc<ProjectStats> {
        let mut buf = [0u8; KEY_BYTES];
        let key = route_key(method, path, &mut buf);
        {
            let map = self.map.read().unwrap_or_else(|e| e.into_inner());
            if let Some(found) = map.get(key) {
                return found.clone();
            }
            if map.len() >= self.max {
                return self.other.clone(); // full: no write lock for every unknown path
            }
        }
        let mut map = self.map.write().unwrap_or_else(|e| e.into_inner());
        if let Some(found) = map.get(key) {
            return found.clone();
        }
        if map.len() >= self.max {
            return self.other.clone();
        }
        let fresh: Arc<ProjectStats> = Arc::default();
        map.insert(key.into(), fresh.clone());
        fresh
    }

    pub fn len(&self) -> usize {
        self.map.read().unwrap_or_else(|e| e.into_inner()).len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Current counters of every route that has seen traffic, with the overflow bucket last.
    pub fn snapshots(&self) -> Vec<(String, Snapshot)> {
        let map = self.map.read().unwrap_or_else(|e| e.into_inner());
        let mut all: Vec<(String, Snapshot)> = map.iter().map(|(k, v)| (k.to_string(), v.snapshot())).collect();
        all.sort_by(|a, b| a.0.cmp(&b.0));
        let other = self.other.snapshot();
        if other.requests > 0 {
            all.push((OTHER.to_string(), other));
        }
        all
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(method: &str, path: &str) -> String {
        let mut buf = [0u8; KEY_BYTES];
        route_key(method, path, &mut buf).to_string()
    }

    #[test]
    fn ids_collapse_and_names_stay() {
        assert_eq!(key("GET", "/orders/42"), "GET /orders/:id");
        assert_eq!(key("GET", "/orders/42/items/7"), "GET /orders/:id/items/:id");
        assert_eq!(key("POST", "/orders"), "POST /orders");
        assert_eq!(key("GET", "/"), "GET /");
        assert_eq!(key("GET", ""), "GET /");
        assert_eq!(key("GET", "/v2/users"), "GET /v2/users", "short mixed words are names");
        assert_eq!(key("GET", "/health"), "GET /health");
    }

    #[test]
    fn uuids_hashes_and_tokens_are_ids() {
        assert_eq!(key("GET", "/u/123e4567-e89b-12d3-a456-426614174000"), "GET /u/:id");
        assert_eq!(key("GET", "/blob/9f86d081884c7d659a2feaa0c55ad015"), "GET /blob/:id");
        assert_eq!(key("GET", "/s/a1b2c3d4e5f6g7"), "GET /s/:id");
        assert_eq!(key("GET", &format!("/x/{}", "a".repeat(40))), "GET /x/:id");
    }

    #[test]
    fn trailing_slash_and_repeated_slashes_do_not_split_a_route() {
        assert_eq!(key("GET", "/orders/"), key("GET", "/orders"));
        assert_eq!(key("GET", "//orders//42"), "GET /orders/:id");
    }

    #[test]
    fn hashed_asset_names_collapse() {
        assert_eq!(key("GET", "/assets/main.4f3a2b1c.js"), "GET /assets/main.:id.js");
        assert_eq!(key("GET", "/assets/app.js"), "GET /assets/app.js");
        assert_eq!(key("GET", "/img/12345.png"), "GET /img/:id.png");
    }

    #[test]
    fn unusual_methods_share_one_bucket() {
        assert_eq!(key("PURGE", "/a"), "OTHER /a");
        assert_eq!(key("BREW", "/a"), "OTHER /a");
        assert_eq!(key("DELETE", "/a"), "DELETE /a");
    }

    #[test]
    fn depth_and_length_are_bounded() {
        let deep = "/a/b/c/d/e/f/g/h/i/j/k";
        assert_eq!(key("GET", deep), "GET /a/b/c/d/e/f/g/h/*");
        let word = format!("/{}", "w".repeat(30)); // long, but still a name rather than an id
        let k = key("GET", &word.repeat(7));
        assert!(k.len() <= KEY_BYTES && k.ends_with("/*"), "{k}");
        // Never panics on odd input.
        for p in ["/%", "/\u{e9}", "/..", "/./x", "/a b"] {
            let _ = key("GET", p);
        }
    }

    #[test]
    fn same_pattern_shares_counters_and_the_number_of_routes_is_capped() {
        let rs = RouteStats::with_max(3);
        let a = rs.get("GET", "/orders/1");
        let b = rs.get("GET", "/orders/2");
        assert!(Arc::ptr_eq(&a, &b), "one pattern, one counter");
        a.record(200, 1000);
        b.record(500, 2000);
        rs.get("GET", "/a").record(200, 10);
        rs.get("GET", "/b").record(200, 10);
        assert_eq!(rs.len(), 3);
        // Full: new patterns go to the overflow bucket, existing ones keep counting.
        rs.get("GET", "/scan/one").record(404, 5);
        rs.get("GET", "/scan/two").record(404, 5);
        rs.get("GET", "/orders/3").record(200, 1);
        assert_eq!(rs.len(), 3, "memory does not grow past the cap");
        let snaps = rs.snapshots();
        let find = |k: &str| snaps.iter().find(|(n, _)| n == k).map(|(_, s)| s.clone());
        let orders = find("GET /orders/:id").unwrap();
        assert_eq!((orders.requests, orders.s2xx, orders.s5xx), (3, 2, 1));
        let other = find(OTHER).unwrap();
        assert_eq!((other.requests, other.s4xx), (2, 2));
        assert_eq!(snaps.last().unwrap().0, OTHER, "the overflow bucket is listed last");
    }

    #[test]
    fn many_threads_agree_on_the_counts() {
        let rs = Arc::new(RouteStats::with_max(8));
        let handles: Vec<_> = (0..8)
            .map(|t| {
                let rs = rs.clone();
                std::thread::spawn(move || {
                    for i in 0..5000 {
                        rs.get("GET", &format!("/items/{}", i + t)).record(200, 100);
                        rs.get("POST", "/login").record(401, 100);
                    }
                })
            })
            .collect();
        for h in handles {
            h.join().unwrap();
        }
        let snaps = rs.snapshots();
        let total: u64 = snaps.iter().map(|(_, s)| s.requests).sum();
        assert_eq!(total, 8 * 5000 * 2);
        let items = snaps.iter().find(|(n, _)| n == "GET /items/:id").unwrap();
        assert_eq!(items.1.requests, 8 * 5000);
        assert_eq!(rs.len(), 2);
    }
}
