//! RFC 8291 single-record encryption and RFC 8292 VAPID. No raw provider
//! errors escape this module: reqwest errors can contain the capability URL.
use std::{net::SocketAddr, time::Duration};

use anyhow::{anyhow, ensure, Result};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD as B64, Engine};
use chrono::{DateTime, Utc};
use reqwest::{header, StatusCode, Url};
use ring::{
    aead, agreement, hkdf,
    rand::{SecureRandom, SystemRandom},
    signature::{EcdsaKeyPair, KeyPair, ECDSA_P256_SHA256_FIXED_SIGNING},
};
use serde_json::{json, Value};

use super::Subscription;

const TIMEOUT: Duration = Duration::from_secs(8);
const RECORD_SIZE: u32 = 4096;

pub(super) struct Transport {
    signing: EcdsaKeyPair,
    subject: String,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Outcome {
    Accepted,
    Gone,
    /// Minimum delay in seconds (zero when the provider supplied no hint).
    Retry(u64),
    Rejected,
}

impl Transport {
    pub(super) fn new(pkcs8: &[u8], subject: &str) -> Result<Self> {
        let contact = Url::parse(subject).map_err(|_| anyhow!("invalid VAPID contact"))?;
        ensure!(
            subject.len() <= 512
                && !subject.chars().any(char::is_whitespace)
                && contact.fragment().is_none()
                && match contact.scheme() {
                    "mailto" => contact
                        .path()
                        .split_once('@')
                        .is_some_and(|(name, domain)| !name.is_empty()
                            && !domain.is_empty()
                            && !domain.contains('@')),
                    "https" =>
                        contact.has_host()
                            && contact.username().is_empty()
                            && contact.password().is_none(),
                    _ => false,
                },
            "invalid VAPID contact"
        );
        let signing = EcdsaKeyPair::from_pkcs8(
            &ECDSA_P256_SHA256_FIXED_SIGNING,
            pkcs8,
            &SystemRandom::new(),
        )
        .map_err(|_| anyhow!("invalid VAPID signing key"))?;
        Ok(Self {
            signing,
            subject: subject.to_owned(),
        })
    }

    pub(super) fn public_key(&self) -> String {
        B64.encode(self.signing.public_key())
    }

    fn authorization(&self, endpoint: &Url) -> Result<header::HeaderValue> {
        let header = B64.encode(br#"{"typ":"JWT","alg":"ES256"}"#);
        let claims = B64.encode(serde_json::to_vec(&json!({
            "aud": endpoint.origin().ascii_serialization(),
            "exp": Utc::now().timestamp() + 12 * 3600,
            "sub": self.subject,
        }))?);
        let unsigned = format!("{header}.{claims}");
        // ES256 uses raw r || s, not ASN.1 DER.
        let sig = self
            .signing
            .sign(&SystemRandom::new(), unsigned.as_bytes())
            .map_err(|_| anyhow!("VAPID signing failed"))?;
        let mut value = header::HeaderValue::from_str(&format!(
            "vapid t={unsigned}.{}, k={}",
            B64.encode(sig),
            self.public_key()
        ))
        .map_err(|_| anyhow!("invalid VAPID authorization"))?;
        value.set_sensitive(true);
        Ok(value)
    }

    pub(super) async fn send(
        &self,
        sub: &Subscription,
        payload: &Value,
        ttl: u32,
    ) -> Result<Outcome> {
        let (endpoint, sender, ikm) = prepare(sub)?;
        let mut salt = [0; 16];
        SystemRandom::new().fill(&mut salt).map_err(crypto_error)?;
        let body = encrypt(&ikm, &salt, sender.as_ref(), serde_json::to_vec(payload)?)?;
        let authorization = self.authorization(&endpoint)?;
        // Include DNS resolution in the total budget, not just TLS and POST.
        tokio::time::timeout(TIMEOUT, post(endpoint, authorization, body, ttl))
            .await
            .unwrap_or(Ok(Outcome::Retry(0)))
    }
}

fn endpoint(raw: &str) -> Result<Url> {
    ensure!(raw.len() <= 2048, "oversized push endpoint");
    let url = Url::parse(raw).map_err(|_| anyhow!("invalid push endpoint"))?;
    // Browser-serialized capability URLs only. Reject aliases (including empty
    // userinfo, escaped hosts, dot segments) before hashing for uniqueness.
    ensure!(
        url.as_str() == raw
            && url.scheme() == "https"
            && url.port_or_known_default() == Some(443)
            && url.username().is_empty()
            && url.password().is_none()
            && url.fragment().is_none()
            && url.query().is_none()
            && !url.path().ends_with('/')
            && !url.path().contains("//")
            && !url.path().contains('%')
            && matches!(
                url.host_str(),
                Some(
                    "fcm.googleapis.com"
                        | "updates.push.services.mozilla.com"
                        | "web.push.apple.com"
                )
            ),
        "unsupported push endpoint"
    );
    Ok(url)
}

pub(super) fn validate(sub: &Subscription) -> Result<()> {
    prepare(sub).map(|_| ())
}

fn crypto_error(_: ring::error::Unspecified) -> anyhow::Error {
    anyhow!("Web Push encryption failed")
}

// ring validates the uncompressed receiver point during agreement. Use this
// same path at registration and dispatch, with a fresh key *distinct* from VAPID.
fn prepare(sub: &Subscription) -> Result<(Url, agreement::PublicKey, [u8; 32])> {
    let url = endpoint(&sub.endpoint)?;
    ensure!(
        sub.p256dh.len() == 87 && sub.auth.len() == 22,
        "invalid push key lengths"
    );
    let receiver = B64
        .decode(&sub.p256dh)
        .map_err(|_| anyhow!("invalid push public key"))?;
    let auth = B64
        .decode(&sub.auth)
        .map_err(|_| anyhow!("invalid push auth secret"))?;
    let ephemeral =
        agreement::EphemeralPrivateKey::generate(&agreement::ECDH_P256, &SystemRandom::new())
            .map_err(crypto_error)?;
    let sender = ephemeral.compute_public_key().map_err(crypto_error)?;
    let peer = agreement::UnparsedPublicKey::new(&agreement::ECDH_P256, &receiver);
    let ikm = agreement::agree_ephemeral(ephemeral, &peer, |shared| {
        input_key(&auth, shared, &receiver, sender.as_ref())
    })
    .map_err(|_| anyhow!("invalid push public key"))??;
    Ok((url, sender, ikm))
}

fn expand<const N: usize>(prk: &hkdf::Prk, info: &[&[u8]]) -> Result<[u8; N]> {
    struct Length(usize);
    impl hkdf::KeyType for Length {
        fn len(&self) -> usize {
            self.0
        }
    }
    let mut out = [0; N];
    prk.expand(info, Length(N))
        .map_err(crypto_error)?
        .fill(&mut out)
        .map_err(crypto_error)?;
    Ok(out)
}

fn input_key(auth: &[u8], shared: &[u8], receiver: &[u8], sender: &[u8]) -> Result<[u8; 32]> {
    let prk = hkdf::Salt::new(hkdf::HKDF_SHA256, auth).extract(shared);
    expand(&prk, &[b"WebPush: info\0", receiver, sender])
}

fn encrypt(
    ikm: &[u8; 32],
    salt: &[u8; 16],
    sender: &[u8],
    mut plaintext: Vec<u8>,
) -> Result<Vec<u8>> {
    // RFC 8291 §4: 4096 bytes less 86-byte header, delimiter and GCM tag.
    ensure!(plaintext.len() <= 3993, "oversized push payload");
    let prk = hkdf::Salt::new(hkdf::HKDF_SHA256, salt).extract(ikm);
    let cek = expand::<16>(&prk, &[b"Content-Encoding: aes128gcm\0"])?;
    let nonce = expand(&prk, &[b"Content-Encoding: nonce\0"])?;
    let key = aead::UnboundKey::new(&aead::AES_128_GCM, &cek).map_err(crypto_error)?;
    plaintext.push(2); // final (and only) record; sequence number zero
    aead::LessSafeKey::new(key)
        .seal_in_place_append_tag(
            aead::Nonce::assume_unique_for_key(nonce),
            aead::Aad::empty(),
            &mut plaintext,
        )
        .map_err(crypto_error)?;
    let mut body = Vec::with_capacity(86 + plaintext.len());
    body.extend_from_slice(salt);
    body.extend_from_slice(&RECORD_SIZE.to_be_bytes());
    body.push(65);
    body.extend_from_slice(sender);
    body.extend_from_slice(&plaintext);
    Ok(body)
}

fn public_destination(addr: &SocketAddr) -> bool {
    if let SocketAddr::V6(v6) = addr {
        // Only native global IPv6 unicast, not mapped or translated addresses.
        if v6.ip().segments()[0] & 0xe000 != 0x2000 || v6.scope_id() != 0 {
            return false;
        }
    }
    addr.port() == 443 && !buzz_core::network::is_not_global_unicast(&addr.ip())
}

// Only validated addresses reach the connector. New connections repeat
// validation; keep-alive reuses the original verified TLS connection.
struct PublicDns;
impl reqwest::dns::Resolve for PublicDns {
    fn resolve(&self, name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        Box::pin(async move {
            let addrs: Vec<_> = tokio::net::lookup_host((name.as_str(), 443))
                .await?
                .collect();
            if addrs.is_empty() || !addrs.iter().all(public_destination) {
                return Err(std::io::Error::other("unsafe push destination").into());
            }
            Ok(Box::new(addrs.into_iter()) as reqwest::dns::Addrs)
        })
    }
}

async fn post(
    url: Url,
    authorization: header::HeaderValue,
    body: Vec<u8>,
    ttl: u32,
) -> Result<Outcome> {
    static CLIENT: std::sync::OnceLock<reqwest::Client> = std::sync::OnceLock::new();
    if CLIENT.get().is_none() {
        let client = reqwest::Client::builder()
            .https_only(true)
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            .dns_resolver(std::sync::Arc::new(PublicDns))
            .timeout(TIMEOUT)
            .build()
            .map_err(|_| anyhow!("push client initialization failed"))?;
        let _ = CLIENT.set(client);
    }
    let client = CLIENT.get().expect("initialized above");
    let response = client
        .post(url)
        .headers(push_headers(authorization, ttl))
        .body(body)
        .send()
        .await;
    match response {
        Ok(r) => Ok(classify(r.status(), r.headers().get(header::RETRY_AFTER))),
        Err(_) => Ok(Outcome::Retry(0)),
    }
}

/// Every chat push ends in a visible notification (the worker falls back to a neutral one), so ask
/// for `Urgency: high` (RFC 8030 §5.3). Without it the provider uses `normal`, which FCM delivers as
/// a normal-priority message: an idle Android phone in Doze holds it until the next maintenance
/// window or until the user wakes the device, so the banner shows up only when the app is opened.
fn push_headers(authorization: header::HeaderValue, ttl: u32) -> header::HeaderMap {
    let mut headers = header::HeaderMap::with_capacity(5);
    headers.insert(header::AUTHORIZATION, authorization);
    headers.insert(
        header::CONTENT_ENCODING,
        header::HeaderValue::from_static("aes128gcm"),
    );
    headers.insert(
        header::CONTENT_TYPE,
        header::HeaderValue::from_static("application/octet-stream"),
    );
    headers.insert("ttl", header::HeaderValue::from(ttl));
    headers.insert("urgency", header::HeaderValue::from_static("high"));
    headers
}

fn classify(status: StatusCode, retry_after: Option<&header::HeaderValue>) -> Outcome {
    match status {
        s if s.is_success() => Outcome::Accepted,
        StatusCode::NOT_FOUND | StatusCode::GONE => Outcome::Gone,
        s if s.is_server_error() || s == StatusCode::TOO_MANY_REQUESTS => {
            let delay = retry_after.and_then(|v| v.to_str().ok()).and_then(|s| {
                s.parse::<u64>().ok().or_else(|| {
                    let at = DateTime::parse_from_rfc2822(s).ok()?;
                    (at.timestamp() - Utc::now().timestamp()).try_into().ok()
                })
            });
            // A day already outlasts every chat push. Bound arithmetic at
            // the queue boundary even if a provider returns u64::MAX.
            Outcome::Retry(delay.unwrap_or(0).min(86_400))
        }
        StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => {
            tracing::warn!("Web Push provider rejected authorization");
            Outcome::Rejected
        }
        _ => Outcome::Rejected,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ring::signature::{UnparsedPublicKey, ECDSA_P256_SHA256_FIXED};

    fn subscription() -> Subscription {
        Subscription {
            endpoint: "https://fcm.googleapis.com/fcm/send/sample:token".into(),
            p256dh: concat!(
                "BCVxsr7N_eNgVRqvHtD0zTZsEc6-VV-JvLexhqUzORcx",
                "aOzi6-AYWXvTBHm4bjyPjs7Vd8pZGH6SRpkNtoIAiw4"
            )
            .into(),
            auth: "BTBZMqHH6r4Tts7J_aSIgg".into(),
        }
    }

    #[test]
    fn rfc8291_section_5_wire_image() {
        // Appendix A gives the shared secret; ring deliberately does not
        // allow importing a deterministic ephemeral private key.
        let sub = subscription();
        let receiver = B64.decode(sub.p256dh).unwrap();
        let auth = B64.decode(sub.auth).unwrap();
        let sender = B64
            .decode(concat!(
                "BP4z9KsN6nGRTbVYI_c7VJSPQTBtkgcy27mlmlMoZIIg",
                "Dll6e3vCYLocInmYWAmS6TlzAC8wEqKK6PBru3jl7A8"
            ))
            .unwrap();
        let shared = B64
            .decode("kyrL1jIIOHEzg3sM2ZWRHDRB62YACZhhSlknJ672kSs")
            .unwrap();
        let salt = B64
            .decode("DGv6ra1nlYgDCS1FRnbzlw")
            .unwrap()
            .try_into()
            .unwrap();
        let ikm = input_key(&auth, &shared, &receiver, &sender).unwrap();
        let plaintext = b"When I grow up, I want to be a watermelon".to_vec();
        let body = encrypt(&ikm, &salt, &sender, plaintext).unwrap();
        assert_eq!(
            B64.encode(body),
            concat!(
                "DGv6ra1nlYgDCS1FRnbzlwAAEABBBP4z9KsN6nGRTbVYI_c7VJSPQTBtkgcy27ml",
                "mlMoZIIgDll6e3vCYLocInmYWAmS6TlzAC8wEqKK6PBru3jl7A_yl95bQpu6cVPT",
                "pK4Mqgkf1CXztLVBSt2Ks3oZwbuwXPXLWyouBWLVWGNWQexSgSxsj_Qulcy4a-fN"
            )
        );
        assert!(encrypt(&ikm, &salt, &sender, vec![0; 3994]).is_err());
    }

    #[test]
    fn validates_points_and_uses_fresh_sender_keys() {
        let mut sub = subscription();
        let (_, a, _) = prepare(&sub).unwrap();
        let (_, b, _) = prepare(&sub).unwrap();
        assert_ne!(a.as_ref(), b.as_ref());
        sub.auth = B64.encode([1; 15]);
        assert!(validate(&sub).is_err());
        sub.auth = B64.encode([1; 16]);
        sub.p256dh = B64.encode([4; 64]);
        assert!(validate(&sub).is_err());
        let mut off_curve = [0; 65];
        off_curve[0] = 4;
        sub.p256dh = B64.encode(off_curve);
        assert!(validate(&sub).is_err());
    }

    #[test]
    fn vapid_signs_origin_not_capability() {
        let key =
            EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, &SystemRandom::new())
                .unwrap();
        let contact = "mailto:push@example.org";
        assert!(Transport::new(&[], contact).is_err());
        assert!(Transport::new(key.as_ref(), "http://example.org").is_err());
        let transport = Transport::new(key.as_ref(), contact).unwrap();
        let url = endpoint(&subscription().endpoint).unwrap();
        let auth = transport.authorization(&url).unwrap();
        assert!(auth.is_sensitive());
        let (jwt, k) = auth
            .to_str()
            .unwrap()
            .strip_prefix("vapid t=")
            .unwrap()
            .split_once(", k=")
            .unwrap();
        assert_eq!(k, transport.public_key());
        let (unsigned, signature) = jwt.rsplit_once('.').unwrap();
        UnparsedPublicKey::new(&ECDSA_P256_SHA256_FIXED, B64.decode(k).unwrap())
            .verify(unsigned.as_bytes(), &B64.decode(signature).unwrap())
            .unwrap();
        let (header, claims) = unsigned.split_once('.').unwrap();
        let decode = |s: &str| serde_json::from_slice::<Value>(&B64.decode(s).unwrap()).unwrap();
        assert_eq!(decode(header), json!({"typ":"JWT","alg":"ES256"}));
        let claims = decode(claims);
        assert_eq!(claims["aud"], "https://fcm.googleapis.com");
        assert_eq!(claims["sub"], contact);
        let lifetime = claims["exp"].as_i64().unwrap() - Utc::now().timestamp();
        assert!((1..=86400).contains(&lifetime));
    }

    #[test]
    fn only_canonical_provider_urls() {
        for url in [
            "https://updates.push.services.mozilla.com/wpush/v2/x-y_Z",
            "https://web.push.apple.com/Qtoken",
            "https://fcm.googleapis.com/wp/abc:def",
        ] {
            endpoint(url).unwrap();
        }
        for url in [
            "http://web.push.apple.com/x",
            "https://web.push.apple.com:444/x",
            "https://web.push.apple.com.evil.test/x",
            "https://user:pass@web.push.apple.com/x",
            "https://@web.push.apple.com/x",
            "https://web.push.apple.com@localhost/x",
            "https://web.push.apple.com/x#fragment",
            "https://web.push.apple.com/x/../y",
            "https://web.push.apple.com//x",
            "https://web.push.apple.com/x/",
            "https://web.push.apple.com/%79",
            "https://web.push.apple.com/",
            "https://127.0.0.1/x",
            "https://[::1]/x",
            "https://fcm.googleapis.com./x",
        ] {
            assert!(endpoint(url).is_err(), "{url}");
        }
    }

    #[test]
    fn rejects_unsafe_dns_answers_including_transition_addresses() {
        for addr in [
            "127.0.0.1:443",
            "169.254.169.254:443",
            "10.1.2.3:443",
            "100.64.1.1:443",
            "192.0.2.1:443",
            "8.8.8.8:80",
            "[::1]:443",
            "[fc00::1]:443",
            "[fe80::1]:443",
            "[::ffff:127.0.0.1]:443",
            "[64:ff9b::a00:1]:443",
            "[2001:db8::1]:443",
            "[2002:7f00:1::]:443",
        ] {
            assert!(!public_destination(&addr.parse().unwrap()), "{addr}");
        }
        assert!(public_destination(&"8.8.8.8:443".parse().unwrap()));
        assert!(public_destination(
            &"[2606:4700:4700::1111]:443".parse().unwrap()
        ));
    }

    #[test]
    fn pushes_are_high_urgency() {
        let auth = header::HeaderValue::from_static("vapid t=x, k=y");
        let h = push_headers(auth.clone(), 600);
        assert_eq!(h.get("urgency").unwrap(), "high");
        assert_eq!(h.get("ttl").unwrap(), "600");
        assert_eq!(h.get(header::AUTHORIZATION).unwrap(), auth);
        assert_eq!(h.get(header::CONTENT_ENCODING).unwrap(), "aes128gcm");
        assert_eq!(
            h.get(header::CONTENT_TYPE).unwrap(),
            "application/octet-stream"
        );
        assert_eq!(h.len(), 5);
    }

    #[test]
    fn provider_status_and_retry_after() {
        let seconds = header::HeaderValue::from_static("90");
        for (code, expected) in [
            (201, Outcome::Accepted),
            (202, Outcome::Accepted),
            (307, Outcome::Rejected),
            (400, Outcome::Rejected),
            (401, Outcome::Rejected),
            (403, Outcome::Rejected),
            (404, Outcome::Gone),
            (410, Outcome::Gone),
            (429, Outcome::Retry(90)),
            (503, Outcome::Retry(90)),
        ] {
            assert_eq!(
                classify(StatusCode::from_u16(code).unwrap(), Some(&seconds)),
                expected
            );
        }
        assert_eq!(classify(StatusCode::BAD_GATEWAY, None), Outcome::Retry(0));
        let huge = header::HeaderValue::from_static("18446744073709551615");
        assert_eq!(
            classify(StatusCode::TOO_MANY_REQUESTS, Some(&huge)),
            Outcome::Retry(86_400)
        );
        let future = (Utc::now() + chrono::Duration::minutes(1))
            .format("%a, %d %b %Y %T GMT")
            .to_string();
        let date = header::HeaderValue::from_str(&future).unwrap();
        assert!(matches!(
            classify(StatusCode::SERVICE_UNAVAILABLE, Some(&date)),
            Outcome::Retry(55..=60)
        ));
    }
}
