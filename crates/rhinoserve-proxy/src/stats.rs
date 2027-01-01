//! Request counters for the proxy: lock-free, allocation-free on the request path.
//!
//! Each project owns one [`ProjectStats`] made of atomics. Recording a request costs a handful of
//! relaxed atomic adds and no lock. A sampler reads a consistent-enough [`Snapshot`] on a timer
//! and works with the *difference* between two snapshots, which is how per-interval counts and
//! latency percentiles are derived.
//!
//! Latency goes in a log-linear histogram: four buckets per power of two over microseconds,
//! so any quantile is within about 25% of the truth (a plain power-of-two histogram would
//! jump from 128ms to 256ms). Quantiles report the bucket's upper bound, a conservative figure.

use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

/// 4 per octave up to 2^32 microseconds (about 71 minutes).
pub const BUCKETS: usize = 128;

/// Histogram bucket for a latency in microseconds. Values 0..4 get a bucket each; from there,
/// each power of two is split into four.
pub fn bucket(us: u64) -> usize {
    if us < 4 {
        return us as usize;
    }
    let e = 63 - us.leading_zeros() as usize; // floor(log2)
    let sub = ((us >> (e - 2)) & 3) as usize;
    ((e - 1) * 4 + sub).min(BUCKETS - 1)
}

/// The smallest latency that lands in `idx`.
pub fn bucket_lower(idx: usize) -> u64 {
    if idx < 4 {
        return idx as u64;
    }
    let (octave, sub) = (idx / 4, (idx % 4) as u64);
    (4 + sub) << (octave - 1)
}

/// The first latency that does *not* land in `idx`.
pub fn bucket_upper(idx: usize) -> u64 {
    if idx < 4 {
        return idx as u64 + 1;
    }
    bucket_lower(idx) + (1 << (idx / 4 - 1))
}

pub struct ProjectStats {
    requests: AtomicU64,
    s2xx: AtomicU64,
    s3xx: AtomicU64,
    s4xx: AtomicU64,
    s5xx: AtomicU64,
    /// 429s the rate limiter sent (also counted in `s4xx`).
    limited: AtomicU64,
    /// 502/504s the proxy itself made because the upstream failed (also counted in `s5xx`).
    upstream_errors: AtomicU64,
    bytes_out: AtomicU64,
    latency: [AtomicU64; BUCKETS],
}

impl Default for ProjectStats {
    fn default() -> Self {
        Self {
            requests: AtomicU64::new(0),
            s2xx: AtomicU64::new(0),
            s3xx: AtomicU64::new(0),
            s4xx: AtomicU64::new(0),
            s5xx: AtomicU64::new(0),
            limited: AtomicU64::new(0),
            upstream_errors: AtomicU64::new(0),
            bytes_out: AtomicU64::new(0),
            latency: std::array::from_fn(|_| AtomicU64::new(0)),
        }
    }
}

impl ProjectStats {
    /// One finished request: its status and how long until the response started.
    pub fn record(&self, status: u16, latency_us: u64) {
        self.requests.fetch_add(1, Relaxed);
        match status {
            200..=299 => self.s2xx.fetch_add(1, Relaxed),
            300..=399 => self.s3xx.fetch_add(1, Relaxed),
            400..=499 => self.s4xx.fetch_add(1, Relaxed),
            500..=599 => self.s5xx.fetch_add(1, Relaxed),
            _ => 0, // 1xx (the upgrade handshake is counted by its 101, which is not an error)
        };
        self.latency[bucket(latency_us)].fetch_add(1, Relaxed);
    }

    pub fn record_limited(&self) {
        self.limited.fetch_add(1, Relaxed);
    }

    pub fn record_upstream_error(&self) {
        self.upstream_errors.fetch_add(1, Relaxed);
    }

    pub fn add_bytes_out(&self, n: u64) {
        self.bytes_out.fetch_add(n, Relaxed);
    }

    pub fn snapshot(&self) -> Snapshot {
        Snapshot {
            requests: self.requests.load(Relaxed),
            s2xx: self.s2xx.load(Relaxed),
            s3xx: self.s3xx.load(Relaxed),
            s4xx: self.s4xx.load(Relaxed),
            s5xx: self.s5xx.load(Relaxed),
            limited: self.limited.load(Relaxed),
            upstream_errors: self.upstream_errors.load(Relaxed),
            bytes_out: self.bytes_out.load(Relaxed),
            latency: std::array::from_fn(|i| self.latency[i].load(Relaxed)),
        }
    }
}

/// Counters at one instant, or (after [`Snapshot::since`]) the change between two instants.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Snapshot {
    pub requests: u64,
    pub s2xx: u64,
    pub s3xx: u64,
    pub s4xx: u64,
    pub s5xx: u64,
    pub limited: u64,
    pub upstream_errors: u64,
    pub bytes_out: u64,
    pub latency: [u64; BUCKETS],
}

impl Default for Snapshot {
    fn default() -> Self {
        Self {
            requests: 0,
            s2xx: 0,
            s3xx: 0,
            s4xx: 0,
            s5xx: 0,
            limited: 0,
            upstream_errors: 0,
            bytes_out: 0,
            latency: [0; BUCKETS],
        }
    }
}

impl Snapshot {
    /// What happened between `prev` and `self`. The counters only grow, so a smaller value (a
    /// freshly created counter set) is treated as a restart from zero.
    pub fn since(&self, prev: &Snapshot) -> Snapshot {
        let d = |now: u64, then: u64| now.saturating_sub(then);
        if self.requests < prev.requests {
            return self.clone();
        }
        Snapshot {
            requests: d(self.requests, prev.requests),
            s2xx: d(self.s2xx, prev.s2xx),
            s3xx: d(self.s3xx, prev.s3xx),
            s4xx: d(self.s4xx, prev.s4xx),
            s5xx: d(self.s5xx, prev.s5xx),
            limited: d(self.limited, prev.limited),
            upstream_errors: d(self.upstream_errors, prev.upstream_errors),
            bytes_out: d(self.bytes_out, prev.bytes_out),
            latency: std::array::from_fn(|i| d(self.latency[i], prev.latency[i])),
        }
    }

    /// The `q` quantile (0..=1) of latency in milliseconds, as the upper bound of its bucket.
    /// `None` if nothing was recorded.
    pub fn quantile_ms(&self, q: f64) -> Option<f64> {
        let total: u64 = self.latency.iter().sum();
        if total == 0 {
            return None;
        }
        let target = ((total as f64 * q).ceil() as u64).clamp(1, total);
        let mut seen = 0;
        for (i, n) in self.latency.iter().enumerate() {
            seen += n;
            if seen >= target {
                return Some(bucket_upper(i) as f64 / 1000.0);
            }
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn buckets_are_monotonic_and_contiguous() {
        // Every value lands in the bucket whose [lower, upper) range contains it.
        let mut last = 0;
        for us in (0..5000u64).chain([10_000, 99_999, 1_000_000, 123_456_789, u32::MAX as u64, u64::MAX / 2]) {
            let b = bucket(us);
            assert!(b >= last || us < 5000 && b + 1 >= last, "monotonic at {us}");
            last = last.max(b);
            if b < BUCKETS - 1 {
                assert!(bucket_lower(b) <= us && us < bucket_upper(b), "{us} not in bucket {b} [{}, {})", bucket_lower(b), bucket_upper(b));
            }
        }
        // Adjacent buckets tile the range with no gap or overlap.
        for i in 0..BUCKETS - 2 {
            assert_eq!(bucket_upper(i), bucket_lower(i + 1), "gap after bucket {i}");
        }
    }

    #[test]
    fn buckets_resolve_within_25_percent() {
        for us in [5u64, 17, 100, 333, 1_000, 5_432, 100_000, 7_654_321] {
            let b = bucket(us);
            let width = (bucket_upper(b) - bucket_lower(b)) as f64;
            assert!(width / bucket_lower(b) as f64 <= 0.26, "{us}: bucket [{}, {}) is too coarse", bucket_lower(b), bucket_upper(b));
        }
        // And the key point of using 4 per octave: 130ms and 250ms are told apart.
        assert_ne!(bucket(130_000), bucket(250_000));
        assert!(bucket_upper(bucket(130_000)) < 200_000, "not rounded up to the next power of two");
    }

    #[test]
    fn quantiles_come_from_the_histogram() {
        let s = ProjectStats::default();
        for _ in 0..90 {
            s.record(200, 1_000); // 1 ms
        }
        for _ in 0..10 {
            s.record(200, 200_000); // 200 ms
        }
        let snap = s.snapshot();
        let p50 = snap.quantile_ms(0.50).unwrap();
        let p95 = snap.quantile_ms(0.95).unwrap();
        assert!((1.0..=1.3).contains(&p50), "p50 {p50}");
        assert!((200.0..=260.0).contains(&p95), "p95 {p95}");
        assert!(snap.quantile_ms(1.0).unwrap() >= p95);
        assert_eq!(Snapshot::default().quantile_ms(0.5), None, "no data: no figure");
    }

    #[test]
    fn counters_classify_and_diff() {
        let s = ProjectStats::default();
        let first = s.snapshot();
        for status in [200, 204, 301, 404, 429, 500, 502, 503, 101] {
            s.record(status, 100);
        }
        s.record_limited();
        s.record_upstream_error();
        s.add_bytes_out(1234);
        let a = s.snapshot().since(&first);
        assert_eq!((a.requests, a.s2xx, a.s3xx, a.s4xx, a.s5xx), (9, 2, 1, 2, 3), "101 is a request but in no class");
        assert_eq!((a.limited, a.upstream_errors, a.bytes_out), (1, 1, 1234));

        let mid = s.snapshot();
        s.record(200, 50);
        let b = s.snapshot().since(&mid);
        assert_eq!((b.requests, b.s2xx, b.s4xx, b.bytes_out), (1, 1, 0, 0), "a second diff only sees what is new");
        // A counter set that went backwards (replaced) counts from zero rather than underflowing.
        assert_eq!(Snapshot::default().since(&s.snapshot()).requests, 0);
        assert_eq!(s.snapshot().since(&Snapshot { requests: 1_000_000, ..Default::default() }).requests, 10);
    }

    #[test]
    fn recording_is_safe_from_many_threads() {
        let s = std::sync::Arc::new(ProjectStats::default());
        let handles: Vec<_> = (0..8)
            .map(|_| {
                let s = s.clone();
                std::thread::spawn(move || {
                    for i in 0..10_000 {
                        s.record(if i % 10 == 0 { 500 } else { 200 }, i as u64);
                    }
                })
            })
            .collect();
        handles.into_iter().for_each(|h| h.join().unwrap());
        let snap = s.snapshot();
        assert_eq!(snap.requests, 80_000);
        assert_eq!((snap.s2xx, snap.s5xx), (72_000, 8_000));
        assert_eq!(snap.latency.iter().sum::<u64>(), 80_000, "every latency was recorded exactly once");
    }
}
