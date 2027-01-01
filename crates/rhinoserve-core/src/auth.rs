use anyhow::{Result, anyhow};
use argon2::password_hash::{PasswordHash, PasswordHasher, PasswordVerifier, SaltString};
use argon2::Argon2;
use hmac::{Hmac, Mac};
use rand::RngCore;
use rand::rngs::OsRng;
use sha2::{Digest, Sha256};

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
}
