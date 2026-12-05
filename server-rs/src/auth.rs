//! Passwords, share passwords and bearer tokens. The formats are the ones already on disk and in
//! clients' stored tokens, so none of this is a design choice: a Rust server must accept a
//! `STATE_DIR/password` and a token issued by the Go server, and the Go server must accept what this
//! one writes.

use base64::engine::general_purpose::{STANDARD_NO_PAD, URL_SAFE_NO_PAD};
use base64::Engine;
use hmac::{Hmac, Mac};
use rand::RngCore;
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;

use crate::config::{PASSWORD_ITERATIONS, TOKEN_LIFETIME_SECS};

type HmacSha256 = Hmac<Sha256>;

/// PBKDF2-HMAC-SHA256 with a single 32-byte block, exactly as the Go server derived it.
pub fn derive_password(password: &str, salt: &[u8], iterations: u32) -> [u8; 32] {
    let mut mac = HmacSha256::new_from_slice(password.as_bytes()).expect("hmac accepts any key");
    mac.update(salt);
    mac.update(&1u32.to_be_bytes());
    let mut block = mac.finalize().into_bytes();
    let mut result = block;
    for _ in 1..iterations {
        let mut mac = HmacSha256::new_from_slice(password.as_bytes()).expect("hmac accepts any key");
        mac.update(&block);
        block = mac.finalize().into_bytes();
        for (out, b) in result.iter_mut().zip(block.iter()) {
            *out ^= b;
        }
    }
    result.into()
}

/// The legacy form: hex of the plain SHA-256 of the password.
pub fn password_digest(password: &str) -> String {
    hex::encode(Sha256::digest(password.as_bytes()))
}

/// A new stored password: `pbkdf2-sha256$<iterations>$<salt>$<hash>`, both base64 raw standard.
pub fn password_hash(password: &str) -> String {
    let mut salt = [0u8; 16];
    rand::thread_rng().fill_bytes(&mut salt);
    let hash = derive_password(password, &salt, PASSWORD_ITERATIONS);
    format!(
        "pbkdf2-sha256${}${}${}",
        PASSWORD_ITERATIONS,
        STANDARD_NO_PAD.encode(salt),
        STANDARD_NO_PAD.encode(hash)
    )
}

/// Verify a stored digest against a submitted password. Accepts both the pbkdf2 form and the legacy
/// `hex(sha256(password))` form, because an old deployment may still hold the latter.
pub fn verify_password(stored: &str, password: &str) -> bool {
    let parts: Vec<&str> = stored.split('$').collect();
    if parts.len() == 4 && parts[0] == "pbkdf2-sha256" {
        let Ok(iterations) = parts[1].parse::<u32>() else {
            return false;
        };
        if iterations < 1 {
            return false;
        }
        let Ok(salt) = STANDARD_NO_PAD.decode(parts[2]) else {
            return false;
        };
        let Ok(expected) = STANDARD_NO_PAD.decode(parts[3]) else {
            return false;
        };
        let actual = derive_password(password, &salt, iterations);
        return actual.ct_eq(expected.as_slice()).into();
    }
    let digest = password_digest(password);
    digest.as_bytes().ct_eq(stored.as_bytes()).into()
}

/// A share's password hash, salted with the salt stored beside it.
pub fn share_password(password: &str, salt: &str) -> String {
    match URL_SAFE_NO_PAD.decode(salt) {
        Ok(salt) => format!(
            "pbkdf2-sha256${}",
            STANDARD_NO_PAD.encode(derive_password(password, &salt, PASSWORD_ITERATIONS))
        ),
        Err(_) => String::new(),
    }
}

/// True when `password` opens a share. The legacy form hashed `salt + "\x00" + password`.
pub fn valid_share_password(password: &str, salt: &str, stored_hash: &str) -> bool {
    if stored_hash.starts_with("pbkdf2-sha256$") {
        let actual = share_password(password, salt);
        return actual.as_bytes().ct_eq(stored_hash.as_bytes()).into();
    }
    let mut hasher = Sha256::new();
    hasher.update(salt.as_bytes());
    hasher.update([0u8]);
    hasher.update(password.as_bytes());
    let legacy = hex::encode(hasher.finalize());
    legacy.as_bytes().ct_eq(stored_hash.as_bytes()).into()
}

/// A bearer token for `secret`: `base64url("nodrive").exp.base64url(hmac_sha256(secret, head.body))`.
pub fn issue_token(secret: &str, now_unix: i64) -> String {
    let exp = now_unix + TOKEN_LIFETIME_SECS;
    let head = URL_SAFE_NO_PAD.encode(b"nodrive");
    let body = exp.to_string();
    let mut mac = HmacSha256::new_from_slice(secret.as_bytes()).expect("hmac accepts any key");
    mac.update(format!("{head}.{body}").as_bytes());
    let sig = mac.finalize().into_bytes();
    format!("{head}.{body}.{}", URL_SAFE_NO_PAD.encode(sig))
}

pub fn valid_token(secret: &str, token: &str, now_unix: i64) -> bool {
    let parts: Vec<&str> = token.split('.').collect();
    if parts.len() != 3 {
        return false;
    }
    let Ok(exp) = parts[1].parse::<i64>() else {
        return false;
    };
    if now_unix > exp {
        return false;
    }
    let mut mac = HmacSha256::new_from_slice(secret.as_bytes()).expect("hmac accepts any key");
    mac.update(format!("{}.{}", parts[0], parts[1]).as_bytes());
    let expected = mac.finalize().into_bytes();
    let Ok(sig) = URL_SAFE_NO_PAD.decode(parts[2]) else {
        return false;
    };
    sig.ct_eq(expected.as_slice()).into()
}

/// A fresh random secret for `state.json`, in the same base64url form the Go server wrote.
pub fn new_secret() -> String {
    let mut b = [0u8; 32];
    rand::thread_rng().fill_bytes(&mut b);
    URL_SAFE_NO_PAD.encode(b)
}

/// 32 hex characters, used for upload sessions, block sessions and comment ids.
pub fn new_session_id() -> String {
    let mut b = [0u8; 16];
    rand::thread_rng().fill_bytes(&mut b);
    hex::encode(b)
}

pub fn valid_session_id(id: &str) -> bool {
    id.len() == 32 && id.bytes().all(|c| c.is_ascii_hexdigit())
}

/// A share token: 32 random bytes, base64url.
pub fn new_share_token() -> String {
    let mut b = [0u8; 32];
    rand::thread_rng().fill_bytes(&mut b);
    URL_SAFE_NO_PAD.encode(b)
}

/// The token that goes in a share URL: 8 random bytes, 11 base64url characters (64 bits).
///
/// The link is pasted into chat windows and printed on posters, so length matters. 64 bits is well
/// past guessing range for a link that also carries an expiry and, usually, a download cap.
pub fn new_share_link_token() -> String {
    let mut b = [0u8; 8];
    rand::thread_rng().fill_bytes(&mut b);
    URL_SAFE_NO_PAD.encode(b)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pbkdf2_matches_the_documented_vector() {
        // RFC 6070-style vector for PBKDF2-HMAC-SHA256, iteration count 1.
        let out = derive_password("password", b"salt", 1);
        assert_eq!(
            hex::encode(out),
            "120fb6cffcf8b32c43e7225256c4f837a86548c92ccc35480805987cb70be17b"
        );
        let out = derive_password("password", b"salt", 2);
        assert_eq!(
            hex::encode(out),
            "ae4d0c95af6b46d32d0adff928f06dd02a303f8ef3c251dfd6e2d85a95474c43"
        );
    }

    #[test]
    fn a_new_password_verifies_and_the_legacy_digest_still_does() {
        let stored = password_hash("s3cret");
        assert!(stored.starts_with("pbkdf2-sha256$100000$"));
        assert!(verify_password(&stored, "s3cret"));
        assert!(!verify_password(&stored, "wrong"));

        let legacy = password_digest("s3cret");
        assert!(verify_password(&legacy, "s3cret"));
        assert!(!verify_password(&legacy, "wrong"));
    }

    #[test]
    fn a_share_password_verifies_in_both_formats() {
        let salt = URL_SAFE_NO_PAD.encode([7u8; 16]);
        let hash = share_password("open sesame", &salt);
        assert!(hash.starts_with("pbkdf2-sha256$"));
        assert!(valid_share_password("open sesame", &salt, &hash));
        assert!(!valid_share_password("nope", &salt, &hash));

        let mut hasher = Sha256::new();
        hasher.update(format!("{salt}\u{0}open sesame").as_bytes());
        let legacy = hex::encode(hasher.finalize());
        assert!(valid_share_password("open sesame", &salt, &legacy));
    }

    #[test]
    fn a_token_round_trips_and_expires() {
        let token = issue_token("secret", 1_000);
        assert!(valid_token("secret", &token, 1_000));
        assert!(!valid_token("secret", &token, 1_000 + TOKEN_LIFETIME_SECS + 1));
        assert!(!valid_token("other", &token, 1_000));
        assert!(!valid_token("secret", "garbage", 1_000));
    }
}
