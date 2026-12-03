//! MAXPLAYER: webhook secrets and the `X-Maxplayer-Signature` header.
//!
//! `v1 = hex(HMAC-SHA256(secret, "<t>.<raw body>"))`, sent as
//! `X-Maxplayer-Signature: t=<unix seconds>,v1=<hex>[,v1=<hex>]`. A second `v1`
//! appears only during a rotation grace window, signed with the previous secret.

use hmac::{Hmac, KeyInit, Mac};
use sha2::Sha256;
use subtle::ConstantTimeEq as _;

/// Header carrying the signature.
pub const SIGNATURE_HEADER: &str = "X-Maxplayer-Signature";
/// Prefix of a relay-generated secret.
pub const GENERATED_PREFIX: &str = "mpwh_";
/// Shortest caller-supplied secret.
pub const MIN_SECRET_LEN: usize = 32;
/// Longest caller-supplied secret.
pub const MAX_SECRET_LEN: usize = 256;
/// Receivers refuse a `t` older than this (the verifier below does too).
pub const TOLERANCE_SECS: i64 = 300;

/// `mpwh_<64 hex>` from 32 random bytes.
pub fn generate_secret() -> String {
    let bytes: [u8; 32] = rand::random();
    format!("{GENERATED_PREFIX}{}", hex::encode(bytes))
}

/// A caller-supplied secret: 32–256 printable ASCII characters, no whitespace.
pub fn validate_secret(secret: &str) -> Result<(), &'static str> {
    let len = secret.len();
    if !(MIN_SECRET_LEN..=MAX_SECRET_LEN).contains(&len) {
        return Err("secret must be 32 to 256 characters");
    }
    if !secret.bytes().all(|b| b.is_ascii_graphic()) {
        return Err("secret must be printable ASCII with no whitespace");
    }
    Ok(())
}

/// Hex HMAC-SHA256 of `<t>.<body>`.
pub fn sign(secret: &[u8], t: i64, body: &[u8]) -> String {
    let mut mac = Hmac::<Sha256>::new_from_slice(secret).expect("HMAC takes a key of any size");
    mac.update(t.to_string().as_bytes());
    mac.update(b".");
    mac.update(body);
    hex::encode(mac.finalize().into_bytes())
}

/// The header value: one `v1` per secret, current secret first.
pub fn signature_header(t: i64, body: &[u8], secrets: &[&[u8]]) -> String {
    let mut value = format!("t={t}");
    for secret in secrets {
        value.push_str(",v1=");
        value.push_str(&sign(secret, t, body));
    }
    value
}

/// Why a signature was refused.
#[derive(Debug, PartialEq, Eq)]
pub enum VerifyError {
    /// No `t`, more than one `t`, an unparsable `t`, or no `v1`.
    Malformed,
    /// `t` is more than [`TOLERANCE_SECS`] away from now.
    Stale,
    /// No `v1` matches.
    Mismatch,
}

/// The receiver's check, as documented for integrators: `t` within
/// [`TOLERANCE_SECS`] of `now`, and any `v1` equal (in constant time) to the
/// HMAC under `secret`.
pub fn verify(secret: &[u8], header: &str, body: &[u8], now: i64) -> Result<(), VerifyError> {
    let mut t = None;
    let mut sigs = Vec::new();
    for part in header.split(',') {
        match part.trim().split_once('=') {
            Some(("t", v)) => {
                if t.is_some() {
                    return Err(VerifyError::Malformed);
                }
                t = Some(v.parse::<i64>().map_err(|_| VerifyError::Malformed)?);
            }
            Some(("v1", v)) => sigs.push(v),
            _ => {}
        }
    }
    let t = t.ok_or(VerifyError::Malformed)?;
    if sigs.is_empty() {
        return Err(VerifyError::Malformed);
    }
    // abs_diff: no overflow for any i64 `t`.
    if now.abs_diff(t) > TOLERANCE_SECS.unsigned_abs() {
        return Err(VerifyError::Stale);
    }
    let want = sign(secret, t, body);
    if sigs
        .iter()
        .any(|sig| bool::from(sig.as_bytes().ct_eq(want.as_bytes())))
    {
        Ok(())
    } else {
        Err(VerifyError::Mismatch)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Fixed vector, computed independently with
    // `printf '%s' '1796228400.{"id":"evt_X"}' | openssl dgst -sha256 -hmac 'whsec-test-secret-0123456789abcdef'`.
    const VECTOR_SECRET: &str = "whsec-test-secret-0123456789abcdef";
    const VECTOR_BODY: &str = r#"{"id":"evt_X"}"#;

    #[test]
    fn header_has_one_v1_per_secret_current_first() {
        let header = signature_header(1_796_228_400, b"{}", &[b"new-secret", b"old-secret"]);
        let parts: Vec<_> = header.split(',').collect();
        assert_eq!(parts[0], "t=1796228400");
        assert_eq!(parts.len(), 3);
        assert_eq!(
            parts[1],
            format!("v1={}", sign(b"new-secret", 1_796_228_400, b"{}"))
        );
        assert_eq!(
            parts[2],
            format!("v1={}", sign(b"old-secret", 1_796_228_400, b"{}"))
        );
    }

    #[test]
    fn signature_covers_timestamp_and_raw_body() {
        let a = sign(
            VECTOR_SECRET.as_bytes(),
            1_796_228_400,
            VECTOR_BODY.as_bytes(),
        );
        assert_eq!(
            a,
            "a56a828ad78ba7782b82cc7b746d19676fe8325173a8fc6d0a2564c4c9c07353"
        );
        assert_ne!(
            a,
            sign(
                VECTOR_SECRET.as_bytes(),
                1_796_228_401,
                VECTOR_BODY.as_bytes()
            )
        );
        assert_ne!(
            a,
            sign(
                VECTOR_SECRET.as_bytes(),
                1_796_228_400,
                br#"{"id":"evt_Y"}"#
            )
        );
    }

    #[test]
    fn verify_accepts_either_secret_during_rotation_and_rejects_stale() {
        let body = b"{\"event\":\"webhook.test\"}";
        let header = signature_header(1000, body, &[b"new-secret", b"old-secret"]);
        assert_eq!(verify(b"new-secret", &header, body, 1000), Ok(()));
        assert_eq!(verify(b"old-secret", &header, body, 1299), Ok(()));
        assert_eq!(
            verify(b"other", &header, body, 1000),
            Err(VerifyError::Mismatch)
        );
        assert_eq!(
            verify(b"new-secret", &header, body, 1301),
            Err(VerifyError::Stale)
        );
        assert_eq!(
            verify(b"new-secret", &header, b"tampered", 1000),
            Err(VerifyError::Mismatch)
        );
        assert_eq!(
            verify(b"new-secret", "v1=00", body, 1000),
            Err(VerifyError::Malformed)
        );
    }

    /// Extreme or repeated `t` values are refused, never overflow. (Advisor L2.)
    #[test]
    fn verify_refuses_extreme_and_repeated_timestamps() {
        let body = b"{}";
        for t in [i64::MIN, i64::MAX] {
            let header = format!("t={t},v1={}", sign(b"k", t, body));
            assert_eq!(verify(b"k", &header, body, 1000), Err(VerifyError::Stale));
            assert_eq!(
                verify(b"k", &header, body, i64::MIN),
                if t == i64::MIN {
                    Ok(())
                } else {
                    Err(VerifyError::Stale)
                }
            );
        }
        let good = signature_header(1000, body, &[b"k"]);
        assert_eq!(
            verify(b"k", &format!("t=1,{good}"), body, 1000),
            Err(VerifyError::Malformed),
            "a second t is refused, not silently overriding the first"
        );
    }

    #[test]
    fn generated_secrets_are_prefixed_hex_and_valid() {
        let s = generate_secret();
        assert!(s.starts_with(GENERATED_PREFIX));
        assert_eq!(s.len(), GENERATED_PREFIX.len() + 64);
        assert!(s[GENERATED_PREFIX.len()..]
            .bytes()
            .all(|b| b.is_ascii_hexdigit()));
        assert_eq!(validate_secret(&s), Ok(()));
        assert_ne!(s, generate_secret());
    }

    #[test]
    fn custom_secret_rules() {
        assert!(validate_secret(&"a".repeat(31)).is_err());
        assert!(validate_secret(&"a".repeat(32)).is_ok());
        assert!(validate_secret(&"a".repeat(256)).is_ok());
        assert!(validate_secret(&"a".repeat(257)).is_err());
        assert!(validate_secret(&format!("{} b", "a".repeat(40))).is_err());
        assert!(validate_secret(&format!("{}\n", "a".repeat(40))).is_err());
        assert!(validate_secret(&format!("{}é", "a".repeat(40))).is_err());
    }
}
