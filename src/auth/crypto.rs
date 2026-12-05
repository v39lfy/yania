//! Minimal pure-Rust cryptographic primitives for Yania AuthN/AuthZ.
//!
//! Deliberately small and framework-free:
//! - SHA-256 (opaque token / SK / refresh / auth-code hashes)
//! - PKCE `S256`
//! - Base64URL helpers, CSPRNG, constant-time comparison
//!
//! There is deliberately **no** password hashing, HMAC/JWT signing or user-account crypto here:
//! Yania Desktop has exactly two principal kinds, `LocalOwner` (the OS user, trusted) and `Bot`
//! (opaque bearer credentials). Nothing in this file should be logged.

use std::time::{SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;

/// Fill `buf` with cryptographically secure random bytes from the OS CSPRNG.
pub fn random_bytes(buf: &mut [u8]) {
    getrandom::fill(buf).expect("OS CSPRNG is unavailable");
}

/// A fresh 32-byte random value.
pub fn random_32() -> [u8; 32] {
    let mut out = [0u8; 32];
    random_bytes(&mut out);
    out
}

/// Hex encoding used for database keys and signatures.
pub fn hex(bytes: &[u8]) -> String {
    const TABLE: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(TABLE[(b >> 4) as usize] as char);
        out.push(TABLE[(b & 0x0f) as usize] as char);
    }
    out
}

/// Decode a lowercase/uppercase hex string to bytes.
pub fn hex_decode(s: &str) -> Option<Vec<u8>> {
    if s.len() % 2 != 0 {
        return None;
    }
    let mut out = Vec::with_capacity(s.len() / 2);
    let bytes = s.as_bytes();
    for pair in bytes.chunks(2) {
        let hi = (pair[0] as char).to_digit(16)?;
        let lo = (pair[1] as char).to_digit(16)?;
        out.push((hi * 16 + lo) as u8);
    }
    Some(out)
}

/// Base64URL (no padding) encode.
pub fn b64url_encode(bytes: &[u8]) -> String {
    URL_SAFE_NO_PAD.encode(bytes)
}

/// Base64URL (no padding) decode.
pub fn b64url_decode(s: &str) -> Option<Vec<u8>> {
    URL_SAFE_NO_PAD.decode(s.as_bytes()).ok()
}

/// SHA-256 digest bytes.
pub fn sha256(bytes: &[u8]) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hasher.finalize().into()
}

/// Lowercase hex SHA-256 digest.
pub fn sha256_hex(bytes: &[u8]) -> String {
    hex(&sha256(bytes))
}

/// Constant-time byte comparison (length differences are not secret in our call sites).
pub fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    a.ct_eq(b).into()
}

/// Constant-time comparison of two hex strings.
pub fn ct_eq_hex(a: &str, b: &str) -> bool {
    match (hex_decode(a), hex_decode(b)) {
        (Some(x), Some(y)) => ct_eq(&x, &y),
        _ => false,
    }
}

/// PKCE `S256`: `BASE64URL(SHA256(ASCII(code_verifier)))`.
pub fn pkce_s256(verifier: &str) -> String {
    b64url_encode(&sha256(verifier.as_bytes()))
}

/// Generate a high-entropy PKCE verifier (43 characters, RFC 7636 minimum).
pub fn generate_pkce_verifier() -> String {
    let mut bytes = [0u8; 32];
    random_bytes(&mut bytes);
    b64url_encode(&bytes)
}

/// Generate an opaque token with a recognisable prefix and 256 bits of entropy.
pub fn generate_opaque_token(prefix: &str) -> String {
    let mut bytes = [0u8; 32];
    random_bytes(&mut bytes);
    format!("{prefix}{}", b64url_encode(&bytes))
}

/// Fixed alphabet for the human-recognisable 8-character SK prefix.
const BASE62: &[u8; 62] = b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz";

/// Create a static access key: `yania_sk_<8 base62>_<32-byte Base64URL>`.
pub fn generate_secret_key() -> String {
    let mut prefix_bytes = [0u8; 8];
    random_bytes(&mut prefix_bytes);
    let prefix: String = prefix_bytes
        .iter()
        .map(|b| BASE62[(*b as usize) % BASE62.len()] as char)
        .collect();
    let mut secret = [0u8; 32];
    random_bytes(&mut secret);
    format!("yania_sk_{prefix}_{}", b64url_encode(&secret))
}

/// The human-recognisable portion of a static key (never the secret itself).
pub fn sk_prefix(full_key: &str) -> String {
    let mut parts = full_key.splitn(4, '_');
    let _ = parts.next();
    let _ = parts.next();
    parts.next().unwrap_or("").to_string()
}

/// A fresh 16-byte hex nonce / identifier.
pub fn random_hex_16() -> String {
    let mut bytes = [0u8; 16];
    random_bytes(&mut bytes);
    hex(&bytes)
}

/// Current Unix time in seconds.
pub fn now_unix() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pkce_s256_matches_rfc7636_example() {
        // RFC 7636 Appendix B.
        let verifier = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk";
        let expected = "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM";
        assert_eq!(pkce_s256(verifier), expected);
    }

    #[test]
    fn sk_format_has_prefix_and_entropy() {
        let key = generate_secret_key();
        assert!(key.starts_with("yania_sk_"));
        let prefix = sk_prefix(&key);
        assert_eq!(prefix.len(), 8);
        assert!(prefix.chars().all(|c| c.is_ascii_alphanumeric()));
        // 32 random bytes -> 43 base64url chars (the b64url alphabet itself contains '_',
        // so split off only the structural prefix separators).
        let secret = key.splitn(4, '_').nth(3).unwrap();
        assert_eq!(secret.len(), 43);
    }

    #[test]
    fn constant_time_helpers_match() {
        assert!(ct_eq(b"abc", b"abc"));
        assert!(!ct_eq(b"abc", b"abd"));
        assert!(!ct_eq(b"abc", b"abcd"));
        assert!(ct_eq_hex(&hex(b"xyz"), &hex(b"xyz")));
        assert!(!ct_eq_hex("zz", "00"));
    }

    #[test]
    fn base64url_roundtrip_and_sha256() {
        let raw = b"yania \x00 desktop";
        assert_eq!(b64url_decode(&b64url_encode(raw)).unwrap(), raw);
        assert_eq!(sha256_hex(b"abc").len(), 64);
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert!(hex_decode("0f").is_some());
        assert!(hex_decode("f").is_none());
        assert!(hex_decode("zz").is_none());
    }
}
