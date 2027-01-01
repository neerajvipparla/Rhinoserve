pub use crate::secrets::grouped;
use crate::secrets::{base32, base32_decode};
use anyhow::{Result, anyhow};
use argon2::password_hash::{PasswordHash, PasswordHasher, PasswordVerifier, SaltString};
use argon2::Argon2;
use hmac::{Hmac, Mac};
use rand::RngCore;
use rand::rngs::OsRng;
use ring::hmac as ring_hmac;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::net::{IpAddr, Ipv6Addr};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::Semaphore;

pub fn hash_password(password: &str) -> Result<String> {
    let salt = SaltString::generate(&mut OsRng);
    Argon2::default()
        .hash_password(password.as_bytes(), &salt)
        .map(|h| h.to_string())
        .map_err(|e| anyhow!("hashing password: {e}"))
}

pub fn verify_password(password: &str, hash: &str) -> bool {
    PasswordHash::new(hash)
        .map(|parsed| {
            Argon2::default()
                .verify_password(password.as_bytes(), &parsed)
                .is_ok()
        })
        .unwrap_or(false)
}

/// 32 random bytes as hex. Handed to the browser; only `sha256_hex` of it is stored.
pub fn new_token() -> String {
    let mut bytes = [0u8; 32];
    OsRng.fill_bytes(&mut bytes);
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

pub fn sha256_hex(input: &str) -> String {
    format!("{:x}", Sha256::digest(input.as_bytes()))
}

/// Whether two texts are the same, in a time that does not tell where they differ.
pub fn same(a: &str, b: &str) -> bool {
    a.len() == b.len() && a.bytes().zip(b.bytes()).fold(0, |diff, (a, b)| diff | (a ^ b)) == 0
}

pub(crate) fn hex_decode(s: &str) -> Option<Vec<u8>> {
    if !s.len().is_multiple_of(2) || !s.is_ascii() {
        return None;
    }
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).ok())
        .collect()
}

/// `sha256=<hex>` over `body`, the format of GitHub's `X-Hub-Signature-256`.
pub fn sign_webhook(secret: &str, body: &[u8]) -> String {
    let mut mac = Hmac::<Sha256>::new_from_slice(secret.as_bytes()).expect("HMAC takes any key length");
    mac.update(body);
    let tag: String = mac.finalize().into_bytes().iter().map(|b| format!("{b:02x}")).collect();
    format!("sha256={tag}")
}

/// Verify a `X-Hub-Signature-256` header against the exact request bytes, in constant time.
pub fn verify_webhook(secret: &str, body: &[u8], header: &str) -> bool {
    let Some(sig) = header.trim().strip_prefix("sha256=").and_then(hex_decode) else {
        return false;
    };
    let mut mac = Hmac::<Sha256>::new_from_slice(secret.as_bytes()).expect("HMAC takes any key length");
    mac.update(body);
    mac.verify_slice(&sig).is_ok()
}

// ---- checking passwords without running out of memory ----

/// Most password checks running or waiting at once.
const PLACES: usize = 9;
/// Of those, the most for one address, so a single client cannot take every place.
const PLACES_PER_ADDRESS: usize = 2;

/// A valid hash that no password is known for, with the same cost as real ones. Checking it makes
/// an unknown user name take as long as a wrong password.
const NOBODY: &str = "$argon2id$v=19$m=19456,t=2,p=1$cmhpbm9zZXJ2ZS1ub2JvZHk$Zk3uZ0o1mFJ3Wm6m0c8yq0m3o0m5yq8S3l4lqk1x2nY";

/// Hashing a password takes about 20 MB, by design. This does one at a time, lets a few wait, and
/// turns the rest away at once, so a burst of sign-ins costs neither memory nor a long queue.
#[derive(Clone)]
pub struct PasswordGate {
    turn: Arc<Semaphore>,
    /// The address each running or waiting check is for.
    places: Arc<Mutex<Vec<String>>>,
}

/// Too many password checks are running: try again in a few seconds.
#[derive(Debug, PartialEq, Eq)]
pub struct Busy;

struct Place(PasswordGate, String);

impl Drop for Place {
    fn drop(&mut self) {
        let mut places = self.0.places.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(i) = places.iter().position(|p| *p == self.1) {
            places.swap_remove(i);
        }
    }
}

impl Default for PasswordGate {
    fn default() -> Self {
        Self { turn: Arc::new(Semaphore::new(1)), places: Arc::default() }
    }
}

impl PasswordGate {
    /// `ip` is the client's address (`ClientIp`).
    async fn run<T: Send + 'static>(&self, ip: &str, work: impl FnOnce() -> T + Send + 'static) -> Result<T, Busy> {
        let place = {
            let address = address_key(ip);
            let mut places = self.places.lock().unwrap_or_else(|e| e.into_inner());
            if places.len() >= PLACES || places.iter().filter(|p| **p == address).count() >= PLACES_PER_ADDRESS {
                return Err(Busy);
            }
            places.push(address.clone());
            Place(self.clone(), address)
        };
        let turn = self.turn.clone().acquire_owned().await.map_err(|_| Busy)?;
        // Hashing is slow: keep it off the async workers. The turn goes with it, because the work
        // carries on when the client hangs up, and the next one must still wait for it.
        tokio::task::spawn_blocking(move || {
            let _held = (turn, place);
            work()
        })
        .await
        .map_err(|_| Busy)
    }

    /// Check a password. `hash` is `None` for an unknown user, which takes just as long.
    pub async fn verify(&self, ip: &str, password: String, hash: Option<String>) -> Result<bool, Busy> {
        self.run(ip, move || {
            let matches = verify_password(&password, hash.as_deref().unwrap_or(NOBODY));
            matches && hash.is_some()
        })
        .await
    }

    /// Hash a new password, for creating a user or changing a password.
    pub async fn hash(&self, ip: &str, password: String) -> Result<Result<String>, Busy> {
        self.run(ip, move || hash_password(&password)).await
    }
}

/// What to tell someone about a user name that will not do.
pub fn check_username(name: &str) -> Result<(), &'static str> {
    if name.is_empty() || name.len() > 64 || name.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err("the user name must be 1 to 64 characters long, without spaces");
    }
    Ok(())
}

/// What to tell someone about a new password that will not do.
pub fn check_new_password(password: &str) -> Result<(), &'static str> {
    match password.chars().count() {
        0..8 => Err("the password must be at least 8 characters"),
        1025.. => Err("the password must be at most 1024 characters"),
        _ => Ok(()),
    }
}

// ---- limiting guesses ----

/// The part of an address that stands for one client: all of an IPv4 address, and the first half of
/// an IPv6 one, because whoever has one address there has the whole /64.
pub fn address_key(ip: &str) -> String {
    match ip.parse::<IpAddr>().map(|ip| ip.to_canonical()) {
        Ok(IpAddr::V6(v6)) => format!("{}/64", Ipv6Addr::from_bits(v6.to_bits() & (!0 << 64))),
        Ok(v4) => v4.to_string(),
        Err(_) => "unknown".into(),
    }
}

/// How many attempts of a kind are allowed in a period that starts with the first one.
pub struct Limit {
    pub key: String,
    pub max: u32,
    pub period: Duration,
}

/// Counts attempts. An attempt is counted before it is checked, so that many at once cannot slip
/// through together, and given back if it turns out not to be a wrong guess.
#[derive(Default)]
pub struct Throttle(Mutex<HashMap<String, (u32, Instant)>>);

/// Entries kept. Only a flood from very many addresses gets there, and then the ones closest to
/// expiring are forgotten first.
const THROTTLE_ENTRIES: usize = 10_000;

impl Throttle {
    /// Count an attempt against every limit, or against none if one of them is used up: then the
    /// error says how long until it is not.
    pub fn attempt(&self, limits: &[Limit]) -> Result<(), Duration> {
        self.attempt_at(limits, Instant::now())
    }

    fn attempt_at(&self, limits: &[Limit], now: Instant) -> Result<(), Duration> {
        let mut map = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let count = |e: Option<&(u32, Instant)>| e.filter(|(_, until)| *until > now).map_or(0, |(n, _)| *n);
        let wait = limits.iter().filter(|l| count(map.get(&l.key)) >= l.max).filter_map(|l| map.get(&l.key)).map(|(_, until)| *until - now).max();
        if let Some(wait) = wait {
            return Err(wait);
        }
        if map.len() + limits.len() > THROTTLE_ENTRIES {
            map.retain(|_, (_, until)| *until > now);
            // A tenth at a time, so that a flood does not sort the map on every request.
            if map.len() + limits.len() > THROTTLE_ENTRIES {
                let mut by_age: Vec<_> = map.iter().map(|(k, (_, until))| (*until, k.clone())).collect();
                by_age.sort_unstable();
                for (_, key) in by_age.into_iter().take(THROTTLE_ENTRIES / 10) {
                    map.remove(&key);
                }
            }
        }
        for l in limits {
            let entry = map.entry(l.key.clone()).or_insert((0, now + l.period));
            if entry.1 <= now {
                *entry = (0, now + l.period);
            }
            entry.0 += 1;
        }
        Ok(())
    }

    /// The attempt was not a wrong guess after all.
    pub fn give_back(&self, limits: &[Limit]) {
        let mut map = self.0.lock().unwrap_or_else(|e| e.into_inner());
        for l in limits {
            if let Some((n, _)) = map.get_mut(&l.key) {
                *n = n.saturating_sub(1);
            }
        }
    }

    /// Forget every attempt counted under this key: the right person got in.
    pub fn clear(&self, key: &str) {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).remove(key);
    }
}

// ---- two-factor sign-in: time-based codes (RFC 6238) and recovery codes ----

const TOTP_SECRET: usize = 20;
const TOTP_PERIOD: i64 = 30;
/// Recovery codes given out at once.
pub const RECOVERY_CODES: usize = 10;
const RECOVERY_CODE: usize = 10;

/// A new shared secret, as hex.
pub fn new_totp_secret() -> String {
    let mut bytes = [0u8; TOTP_SECRET];
    OsRng.fill_bytes(&mut bytes);
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// The secret in the form authenticator apps take, if it is one.
pub fn totp_secret_text(secret_hex: &str) -> Option<String> {
    hex_decode(secret_hex).filter(|b| b.len() == TOTP_SECRET).map(|b| base32(&b))
}

/// The link an authenticator app opens, which is also what the QR code holds.
pub fn otpauth_url(secret_text: &str, username: &str, host: &str) -> String {
    let escape = |s: &str| -> String {
        s.bytes()
            .map(|b| match b {
                b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => (b as char).to_string(),
                _ => format!("%{b:02X}"),
            })
            .collect()
    };
    format!(
        "otpauth://totp/Rhino%20Serve:{}?secret={secret_text}&issuer=Rhino%20Serve&algorithm=SHA1&digits=6&period={TOTP_PERIOD}",
        escape(&format!("{username}@{host}"))
    )
}

/// The code an authenticator app shows during a 30-second step (the Unix time divided by 30).
pub fn totp_at(secret_hex: &str, step: i64) -> Option<String> {
    let secret = hex_decode(secret_hex).filter(|b| b.len() == TOTP_SECRET)?;
    // SHA-1 is what every authenticator app supports; HMAC does not need it to resist collisions.
    let key = ring_hmac::Key::new(ring_hmac::HMAC_SHA1_FOR_LEGACY_USE_ONLY, &secret);
    let tag = ring_hmac::sign(&key, &step.to_be_bytes());
    let tag = tag.as_ref();
    let at = usize::from(tag[tag.len() - 1] & 15);
    let number = u32::from_be_bytes([tag[at] & 0x7f, tag[at + 1], tag[at + 2], tag[at + 3]]);
    Some(format!("{:06}", number % 1_000_000))
}

/// The 30-second step a code is for, if it is right for `now` or the step before or after (clocks
/// drift, people type slowly). The caller must claim the step so that the code works only once.
pub fn check_totp(secret_hex: &str, code: &str, now: i64) -> Option<i64> {
    let code: String = code.chars().filter(|c| !c.is_whitespace() && *c != '-').collect();
    let step = now.div_euclid(TOTP_PERIOD);
    (step - 1..=step + 1).rfind(|s| totp_at(secret_hex, *s).as_deref() == Some(&code))
}

/// Codes to sign in with when the phone is gone, each good for one time. Only their hashes are
/// stored ([`recovery_code_hash`]).
pub fn new_recovery_codes() -> Vec<String> {
    (0..RECOVERY_CODES)
        .map(|_| {
            let mut bytes = [0u8; RECOVERY_CODE];
            OsRng.fill_bytes(&mut bytes);
            grouped(&base32(&bytes))
        })
        .collect()
}

/// `None` if the text does not have the form of a recovery code. Case, spaces and dashes do not
/// matter. 80 random bits need no slow hash.
pub fn recovery_code_hash(code: &str) -> Option<String> {
    let bytes = base32_decode(code).filter(|b| b.len() == RECOVERY_CODE)?;
    Some(sha256_hex(&base32(&bytes)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn password_roundtrip() {
        let h = hash_password("correct horse").unwrap();
        assert!(verify_password("correct horse", &h));
        assert!(!verify_password("wrong", &h));
        assert!(!verify_password("x", "not-a-hash"));
    }

    #[test]
    fn webhook_signatures_match_githubs_documented_vector() {
        // From GitHub's "Validating webhook deliveries" documentation.
        let (secret, body) = ("It's a Secret to Everybody", b"Hello, World!");
        let expected = "sha256=757107ea0eb2509fc211221cce984b8a37570b6d7586c22c46f4379c8b043e17";
        assert_eq!(sign_webhook(secret, body), expected);
        assert!(verify_webhook(secret, body, expected));
        assert!(verify_webhook(secret, body, &format!("  {expected} ")), "surrounding space is tolerated");
    }

    #[test]
    fn webhook_verification_rejects_everything_else() {
        let good = sign_webhook("s3cret", b"payload");
        assert!(!verify_webhook("other", b"payload", &good), "wrong secret");
        assert!(!verify_webhook("s3cret", b"payload!", &good), "different body");
        assert!(!verify_webhook("s3cret", b"payload", ""), "empty header");
        assert!(!verify_webhook("s3cret", b"payload", "sha256="), "empty signature");
        assert!(!verify_webhook("s3cret", b"payload", "sha256=zz"), "not hex");
        assert!(!verify_webhook("s3cret", b"payload", "sha256=abc"), "odd length");
        assert!(!verify_webhook("s3cret", b"payload", &good.replace("sha256=", "sha1=")), "wrong scheme");
        assert!(!verify_webhook("s3cret", b"payload", &good[..good.len() - 2]), "truncated");
    }

    #[test]
    fn tokens_are_unique_and_hashable() {
        let (a, b) = (new_token(), new_token());
        assert_eq!(a.len(), 64);
        assert_ne!(a, b);
        assert_eq!(sha256_hex("abc").len(), 64);
        assert_eq!(
            sha256_hex("abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    fn limit(key: &str, max: u32) -> Limit {
        Limit { key: key.into(), max, period: Duration::from_secs(300) }
    }

    #[test]
    fn an_unknown_user_costs_the_same_hash_as_a_real_one() {
        let cost = |h: &str| {
            let h = PasswordHash::new(h).unwrap();
            (h.algorithm.to_string(), h.version, h.params.to_string(), h.hash.unwrap().len())
        };
        assert_eq!(cost(NOBODY), cost(&hash_password("x").unwrap()));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn password_work_runs_one_at_a_time_and_a_full_queue_answers_at_once() {
        use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
        static RUNNING: AtomicUsize = AtomicUsize::new(0);
        static MOST: AtomicUsize = AtomicUsize::new(0);
        let gate = PasswordGate::default();
        let tasks: Vec<_> = (0..100)
            .map(|i| {
                let gate = gate.clone();
                tokio::spawn(async move {
                    gate.run(&format!("10.0.0.{i}"), || {
                        MOST.fetch_max(RUNNING.fetch_add(1, SeqCst) + 1, SeqCst);
                        std::thread::sleep(Duration::from_millis(40));
                        RUNNING.fetch_sub(1, SeqCst);
                    })
                    .await
                })
            })
            .collect();
        let mut done = 0;
        for t in tasks {
            done += usize::from(t.await.unwrap().is_ok());
        }
        assert_eq!(MOST.load(SeqCst), 1);
        assert!((PLACES..50).contains(&done), "{done} were let in");
        assert_eq!(gate.run("10.0.0.1", || 7).await, Ok(7), "and it is free again afterwards");
        assert!(gate.places.lock().unwrap().is_empty());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn one_address_cannot_take_every_place_and_hanging_up_does_not_let_two_run() {
        let gate = PasswordGate::default();
        let (release, wait) = std::sync::mpsc::channel::<()>();
        let (g, h) = (gate.clone(), gate.clone());
        let first = tokio::spawn(async move { g.run("10.0.0.1", move || wait.recv().unwrap()).await });
        while gate.turn.available_permits() > 0 {
            tokio::task::yield_now().await;
        }
        let second = tokio::spawn(async move { h.run("::ffff:10.0.0.1", || ()).await });
        while gate.places.lock().unwrap().len() < 2 {
            tokio::task::yield_now().await;
        }
        assert_eq!(gate.run("10.0.0.1", || ()).await, Err(Busy), "a third from the same address");

        // The client of the running check goes away: its work is not over, so nothing else starts.
        first.abort();
        let _ = first.await;
        second.abort();
        let _ = second.await;
        assert_eq!(gate.turn.available_permits(), 0);
        assert_eq!(gate.places.lock().unwrap().len(), 1, "a waiting one leaves the queue");
        let other = tokio::spawn({ let gate = gate.clone(); async move { gate.run("10.0.0.2", || 1).await } });
        release.send(()).unwrap();
        assert_eq!(other.await.unwrap(), Ok(1), "someone else gets their turn");
    }

    #[tokio::test]
    async fn the_gate_checks_and_hashes_passwords() {
        let gate = PasswordGate::default();
        let hash = gate.hash("::1", "correct horse".into()).await.unwrap().unwrap();
        assert_eq!(gate.verify("::1", "correct horse".into(), Some(hash.clone())).await, Ok(true));
        assert_eq!(gate.verify("::1", "wrong".into(), Some(hash)).await, Ok(false));
        assert_eq!(gate.verify("::1", "anything".into(), None).await, Ok(false));
        assert!(check_new_password("short").is_err() && check_new_password("long enough").is_ok() && check_new_password(&"a".repeat(1025)).is_err());
    }

    #[test]
    fn an_ipv6_network_counts_as_one_address() {
        assert_eq!(address_key("2001:db8:1:2:aaaa::1"), address_key("2001:db8:1:2:bbbb::2"));
        assert_ne!(address_key("2001:db8:1:2::1"), address_key("2001:db8:1:3::1"));
        assert_eq!(address_key("::ffff:192.0.2.7"), "192.0.2.7", "an IPv4 address in disguise");
        assert_ne!(address_key("192.0.2.7"), address_key("192.0.2.8"));
        assert_eq!(address_key(""), "unknown");
    }

    #[test]
    fn attempts_are_limited_for_a_period_and_every_limit_counts() {
        let (t, now) = (Throttle::default(), Instant::now());
        for _ in 0..5 {
            assert!(t.attempt_at(&[limit("admin from a", 5), limit("a", 8)], now).is_ok());
        }
        let wait = t.attempt_at(&[limit("admin from a", 5), limit("a", 8)], now + Duration::from_secs(60)).unwrap_err();
        assert_eq!(wait, Duration::from_secs(240));
        // A refused attempt counts nowhere; other names from that address still have three.
        for _ in 0..3 {
            assert!(t.attempt_at(&[limit("bob from a", 5), limit("a", 8)], now).is_ok());
        }
        assert!(t.attempt_at(&[limit("bob from a", 5), limit("a", 8)], now).is_err(), "the address is used up");
        assert!(t.attempt_at(&[limit("admin from b", 5), limit("b", 8)], now).is_ok(), "another address is not affected");
        assert!(t.attempt_at(&[limit("admin from a", 5), limit("a", 8)], now + Duration::from_secs(301)).is_ok(), "it ends");
    }

    #[test]
    fn attempts_can_be_given_back_or_forgotten() {
        let t = Throttle::default();
        for _ in 0..20 {
            assert!(t.attempt(&[limit("k", 2)]).is_ok());
            t.give_back(&[limit("k", 2)]);
        }
        t.attempt(&[limit("k", 2)]).unwrap();
        t.attempt(&[limit("k", 2)]).unwrap();
        assert!(t.attempt(&[limit("k", 2)]).is_err());
        t.clear("k");
        assert!(t.attempt(&[limit("k", 2)]).is_ok());
        t.give_back(&[limit("never seen", 1)]);
    }

    #[test]
    fn a_flood_of_addresses_does_not_grow_the_map_without_end() {
        let (t, now) = (Throttle::default(), Instant::now());
        for i in 0..THROTTLE_ENTRIES + 500 {
            t.attempt_at(&[limit(&format!("k{i}"), 5)], now + Duration::from_millis(i as u64)).unwrap();
        }
        let map = t.0.lock().unwrap();
        assert!(map.len() <= THROTTLE_ENTRIES, "{}", map.len());
        assert!(map.contains_key(&format!("k{}", THROTTLE_ENTRIES + 499)) && !map.contains_key("k0"), "the oldest go first");
    }

    /// RFC 6238's secret, `12345678901234567890`.
    const RFC_SECRET: &str = "3132333435363738393031323334353637383930";

    #[test]
    fn codes_match_the_rfcs_test_vectors() {
        // The RFC lists eight digits; six-digit codes are their last six.
        for (time, code) in [(59, "287082"), (1_111_111_109, "081804"), (1_111_111_111, "050471"), (1_234_567_890, "005924"), (2_000_000_000, "279037"), (20_000_000_000, "353130")] {
            assert_eq!(check_totp(RFC_SECRET, code, time), Some(time / 30), "{time}");
        }
        assert_eq!(check_totp(RFC_SECRET, " 287 082 ", 59), Some(1), "spaces do not matter");
    }

    #[test]
    fn a_code_is_good_for_one_step_either_side_and_no_further() {
        for (now, good) in [(0, true), (29, true), (30, true), (59, true), (60, true), (89, true), (90, false), (119, false)] {
            assert_eq!(check_totp(RFC_SECRET, "287082", now).is_some(), good, "{now}");
        }
        for bad in ["", "287083", "28708", "2870820", "abcdef", "28708２"] {
            assert_eq!(check_totp(RFC_SECRET, bad, 59), None, "{bad}");
        }
        assert_eq!(check_totp("", "287082", 59), None, "no secret, no code");
        assert_eq!(check_totp("zz", "287082", 59), None);
    }

    #[test]
    fn the_setup_link_says_who_and_where() {
        let secret = new_totp_secret();
        assert_ne!(secret, new_totp_secret());
        let text = totp_secret_text(&secret).unwrap();
        assert_eq!(text.len(), 32);
        assert!(totp_secret_text("abcd").is_none() && totp_secret_text("zz").is_none());
        assert_eq!(
            otpauth_url("ABC", "ad min&x", "box.example.com"),
            "otpauth://totp/Rhino%20Serve:ad%20min%26x%40box.example.com?secret=ABC&issuer=Rhino%20Serve&algorithm=SHA1&digits=6&period=30"
        );
    }

    #[test]
    fn recovery_codes_are_distinct_and_forgiving_to_type() {
        let codes = new_recovery_codes();
        assert_eq!(codes.len(), 10);
        let hashes: std::collections::HashSet<_> = codes.iter().map(|c| recovery_code_hash(c).unwrap()).collect();
        assert_eq!(hashes.len(), 10);
        assert_eq!(codes[0].len(), 19, "{}", codes[0]);
        assert_eq!(recovery_code_hash(&codes[0].to_lowercase().replace('-', " ")), recovery_code_hash(&codes[0]));
        for bad in ["", "123456", "ABCD-EFGH", "!!!!-!!!!-!!!!-!!!!"] {
            assert!(recovery_code_hash(bad).is_none(), "{bad}");
        }
    }
}
