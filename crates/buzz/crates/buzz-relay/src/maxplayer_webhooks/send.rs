//! MAXPLAYER: the SSRF-safe webhook POST.
//!
//! Same posture as Buzz's workflow `call_webhook` (`buzz-workflow` executor): resolve the
//! host, refuse it if ANY address is non-global, pin the connection to the checked addresses,
//! no proxy, no redirects, a 10 s total timeout (DNS, connect, request and response read
//! together) and a capped response read. Errors never name a resolved address, so a
//! caller cannot use `webhook test` to map internal DNS. Only `https` is
//! accepted, except `http` to a loopback address when the relay is configured for local
//! tests (`MAXPLAYER_WEBHOOKS_ALLOW_HTTP_LOOPBACK`).
//!
//! A `claude-routine` request ([`Auth::RoutineToken`]) carries a bearer token, so its URL is
//! checked again on every send against [`validate_routine_url`]: the token only ever goes to
//! `https://api.anthropic.com/v1/claude_code/routines/<id>/fire` (or that path on a loopback
//! address under the test switch).

use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

/// Total time allowed for one delivery, DNS included.
pub const TIMEOUT: Duration = Duration::from_secs(10);
/// The response body is read (and discarded) up to this many bytes.
const MAX_RESPONSE_BYTES: usize = 64 * 1024;
/// Longest accepted URL.
pub const MAX_URL_LEN: usize = 2048;
/// The only host a `claude-routine` token is sent to.
pub const ROUTINE_HOST: &str = "api.anthropic.com";
/// `anthropic-version` sent with a routine fire; the endpoint accepts every version from
/// this one on and behaves the same in each.
pub const ANTHROPIC_VERSION: &str = "2023-06-01";
/// `anthropic-beta` of the experimental routine fire endpoint (accepted with or without).
pub const ANTHROPIC_BETA: &str = "experimental-cc-routine-2026-04-01";
/// Longest routine trigger id accepted in a fire URL.
const MAX_ROUTINE_ID_LEN: usize = 128;
/// Longest session id or URL passed through from a routine fire's answer.
const MAX_SESSION_FIELD_LEN: usize = 512;

/// How a request authenticates to its receiver.
#[derive(Clone, Copy)]
pub enum Auth<'a> {
    /// `generic`: the `X-Maxplayer-Signature` header value, plus the registration's extra
    /// header (`name`, opened value) when it has one (`super::custom_header`).
    Signature {
        /// The `X-Maxplayer-Signature` header value.
        signature: &'a str,
        /// The extra header: name and opened value.
        header: Option<(&'a str, &'a str)>,
    },
    /// `claude-routine`: the per-task bearer token, sent with the Anthropic headers, plus the
    /// registration's extra header when it has one.
    RoutineToken {
        /// The task's bearer token.
        token: &'a str,
        /// The extra header: name and opened value.
        header: Option<(&'a str, &'a str)>,
    },
}

impl<'a> Auth<'a> {
    /// A signed request without an extra header.
    pub fn signature(signature: &'a str) -> Self {
        Self::Signature {
            signature,
            header: None,
        }
    }

    /// A routine fire without an extra header.
    pub fn routine(token: &'a str) -> Self {
        Self::RoutineToken {
            token,
            header: None,
        }
    }

    /// The extra header and the preset whose rules it is checked against.
    fn extra_header(&self) -> (Option<(&'a str, &'a str)>, &'static str) {
        match *self {
            Self::Signature { header, .. } => (header, buzz_db::maxplayer_webhooks::PRESET_GENERIC),
            Self::RoutineToken { header, .. } => {
                (header, buzz_db::maxplayer_webhooks::PRESET_CLAUDE_ROUTINE)
            }
        }
    }
}

// Hand-written so a debug log can never print a token or a header value.
impl std::fmt::Debug for Auth<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Signature { header: None, .. } => f.write_str("Signature(..)"),
            Self::Signature {
                header: Some((name, _)),
                ..
            } => write!(f, "Signature(.., {name}: <redacted>)"),
            Self::RoutineToken { header: None, .. } => f.write_str("RoutineToken(<redacted>)"),
            Self::RoutineToken {
                header: Some((name, _)),
                ..
            } => write!(f, "RoutineToken(<redacted>, {name}: <redacted>)"),
        }
    }
}

/// The session a routine fire started, from a 2xx answer. Only these two fields of the
/// answer are kept.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct RoutineSession {
    /// `claude_code_session_id`.
    pub id: Option<String>,
    /// `claude_code_session_url` (https only).
    pub url: Option<String>,
}

/// What one POST produced.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SendResult {
    /// The HTTP status, when the receiver answered.
    pub status: Option<u16>,
    /// Seconds from a `Retry-After` header, when the answer carried one.
    pub retry_after: Option<u64>,
    /// A transport error (DNS, refused address, connect, timeout). Never includes the secret.
    pub error: Option<String>,
    /// Wall time of the attempt.
    pub latency_ms: u64,
    /// The request surely never reached the receiver: it failed before it was handed to
    /// the HTTP client (URL, DNS, refused address, client setup, or the deadline passing
    /// first) or while connecting. A timeout or a broken connection after that is not
    /// `not_sent`: the receiver may have acted on it.
    pub not_sent: bool,
    /// For [`Auth::RoutineToken`] with a 2xx answer: the session it started.
    pub routine_session: Option<RoutineSession>,
}

impl SendResult {
    /// For a routine fire: whether Anthropic may have started a session, and so counted the
    /// fire: a 2xx, a 5xx, or a request that left without an answer (a timeout or broken
    /// connection after sending). A 3xx or 4xx answer (`429` included), or a request that
    /// never left or was refused before sending, started none.
    pub fn may_have_started_session(&self) -> bool {
        match self.status {
            Some(status) => (200..300).contains(&status) || status >= 500,
            None => {
                !self.not_sent
                    && !self
                        .error
                        .as_deref()
                        .is_some_and(|e| e.starts_with("refused") || e.starts_with("url"))
            }
        }
    }

    fn error(error: impl Into<String>, started: Instant) -> Self {
        Self {
            status: None,
            retry_after: None,
            error: Some(error.into()),
            latency_ms: started.elapsed().as_millis() as u64,
            not_sent: false,
            routine_session: None,
        }
    }

    fn not_sent(error: impl Into<String>, started: Instant) -> Self {
        Self {
            not_sent: true,
            ..Self::error(error, started)
        }
    }
}

/// Check a URL at registration: https (or loopback http when allowed), a host, no
/// credentials, at most [`MAX_URL_LEN`] once normalized (percent-encoding and IDNA can
/// lengthen it, and the normalized form is what is stored). An IP-literal host must be
/// allowed by [`address_allowed`]. DNS names are checked again on every send.
pub fn validate_url(raw: &str, allow_http_loopback: bool) -> Result<url::Url, &'static str> {
    const TOO_LONG: &str = "url is longer than 2048 characters";
    if raw.len() > MAX_URL_LEN {
        return Err(TOO_LONG);
    }
    let url = url::Url::parse(raw).map_err(|_| "url is not a valid absolute URL")?;
    if url.as_str().len() > MAX_URL_LEN {
        return Err(TOO_LONG);
    }
    match url.scheme() {
        "https" => {}
        "http" if allow_http_loopback => {}
        _ => return Err("url must use https"),
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err("url must not contain credentials");
    }
    let host = url.host().ok_or("url has no host")?;
    let literal = match host {
        url::Host::Ipv4(ip) => Some(IpAddr::V4(ip)),
        url::Host::Ipv6(ip) => Some(IpAddr::V6(ip)),
        url::Host::Domain(_) => None,
    };
    if let Some(ip) = literal {
        if !address_allowed(ip, url.scheme(), allow_http_loopback) {
            return Err("url points at a private or reserved address");
        }
    } else if url.scheme() == "http" {
        // Loopback http is for tests only; it must name the loopback address.
        return Err("http is allowed only to a loopback IP address");
    }
    Ok(url)
}

/// Check a `claude-routine` fire URL: [`validate_url`], then exactly
/// `https://api.anthropic.com/v1/claude_code/routines/<id>/fire` (default port, no query or
/// fragment; `<id>` is 1-128 of `A-Z a-z 0-9 _ -`). Under the test switch the same path on
/// `http` to a loopback IP is also accepted, so a local fake can stand in for Anthropic.
pub fn validate_routine_url(
    raw: &str,
    allow_http_loopback: bool,
) -> Result<url::Url, &'static str> {
    const WRONG: &str = "url for the claude-routine preset must be https://api.anthropic.com/v1/claude_code/routines/<trigger id>/fire (the Fire URL of the task's API trigger)";
    let url = validate_url(raw, allow_http_loopback)?;
    let host_ok = match (url.scheme(), url.host()) {
        ("https", Some(url::Host::Domain(host))) => host == ROUTINE_HOST && url.port().is_none(),
        // validate_url already allowed http only to a loopback IP under the switch.
        ("http", Some(url::Host::Ipv4(_) | url::Host::Ipv6(_))) => allow_http_loopback,
        _ => false,
    };
    if !host_ok || url.query().is_some() || url.fragment().is_some() {
        return Err(WRONG);
    }
    let segments: Vec<&str> = url.path_segments().map(|s| s.collect()).unwrap_or_default();
    let id_ok = |id: &str| {
        (1..=MAX_ROUTINE_ID_LEN).contains(&id.len())
            && id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    };
    match segments.as_slice() {
        ["v1", "claude_code", "routines", id, "fire"] if id_ok(id) => Ok(url),
        _ => Err(WRONG),
    }
}

/// A global unicast address; or, for `http` under the test switch, a loopback one.
pub fn address_allowed(ip: IpAddr, scheme: &str, allow_http_loopback: bool) -> bool {
    if scheme == "http" {
        return allow_http_loopback && ip.is_loopback();
    }
    !buzz_core::network::is_not_global_unicast(&ip)
}

/// POST `body` authenticated by `auth`. Never follows a redirect. The whole attempt,
/// DNS included, ends after [`TIMEOUT`].
pub async fn post(
    raw_url: &str,
    body: Vec<u8>,
    auth: Auth<'_>,
    allow_http_loopback: bool,
) -> SendResult {
    let started = Instant::now();
    let dispatched = AtomicBool::new(false);
    match tokio::time::timeout(
        TIMEOUT,
        post_inner(
            raw_url,
            body,
            auth,
            allow_http_loopback,
            started,
            &dispatched,
        ),
    )
    .await
    {
        Ok(result) => result,
        // Out of time before the request was handed to the client (a slow DNS answer):
        // nothing reached the receiver.
        Err(_) if !dispatched.load(Ordering::SeqCst) => {
            SendResult::not_sent("request timed out", started)
        }
        Err(_) => SendResult::error("request timed out", started),
    }
}

/// The session fields of a routine fire's 2xx answer, and nothing else: an id of
/// `A-Z a-z 0-9 _ -` and an https URL, each at most 512 characters.
pub fn routine_session(body: &[u8]) -> Option<RoutineSession> {
    let value: serde_json::Value = serde_json::from_slice(body).ok()?;
    let field = |key: &str| {
        value
            .get(key)
            .and_then(serde_json::Value::as_str)
            .filter(|s| !s.is_empty() && s.len() <= MAX_SESSION_FIELD_LEN)
    };
    let id = field("claude_code_session_id")
        .filter(|id| {
            id.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
        })
        .map(str::to_owned);
    let url = field("claude_code_session_url")
        .and_then(|u| url::Url::parse(u).ok())
        .filter(|u| u.scheme() == "https" && u.host_str().is_some())
        .map(|u| u.to_string())
        .filter(|u| u.len() <= MAX_SESSION_FIELD_LEN);
    (id.is_some() || url.is_some()).then_some(RoutineSession { id, url })
}

/// The extra header as request parts, when it passes the rules for `preset`. The value is
/// marked sensitive, so it stays out of any debug rendering of the request.
fn extra_header(
    name: &str,
    value: &str,
    preset: &str,
) -> Option<(reqwest::header::HeaderName, reqwest::header::HeaderValue)> {
    super::custom_header::validate_name(name, preset).ok()?;
    super::custom_header::validate_value(value).ok()?;
    let name = reqwest::header::HeaderName::from_bytes(name.as_bytes()).ok()?;
    let mut value = reqwest::header::HeaderValue::from_str(value).ok()?;
    value.set_sensitive(true);
    Some((name, value))
}

async fn post_inner(
    raw_url: &str,
    body: Vec<u8>,
    auth: Auth<'_>,
    allow_http_loopback: bool,
    started: Instant,
    dispatched: &AtomicBool,
) -> SendResult {
    let checked = match auth {
        Auth::Signature { .. } => validate_url(raw_url, allow_http_loopback),
        Auth::RoutineToken { .. } => validate_routine_url(raw_url, allow_http_loopback),
    };
    let url = match checked {
        Ok(url) => url,
        Err(e) => return SendResult::not_sent(e, started),
    };
    let Some(host) = url.host_str().map(str::to_owned) else {
        return SendResult::not_sent("url has no host", started);
    };
    let port = url.port_or_known_default().unwrap_or(443);
    let lookup_host = host
        .trim_start_matches('[')
        .trim_end_matches(']')
        .to_owned();
    let addrs: Vec<SocketAddr> = match tokio::net::lookup_host((lookup_host.as_str(), port)).await {
        Ok(addrs) => addrs.collect(),
        Err(_) => return SendResult::not_sent("DNS resolution failed", started),
    };
    if addrs.is_empty() {
        return SendResult::not_sent("DNS resolution returned no addresses", started);
    }
    if addrs
        .iter()
        .any(|a| !address_allowed(a.ip(), url.scheme(), allow_http_loopback))
    {
        // Not which address: the answer would let a caller map internal names.
        return SendResult::not_sent(
            "refused: host resolves to a private or reserved address",
            started,
        );
    }
    let client = match reqwest::Client::builder()
        .timeout(TIMEOUT)
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        // Every checked address, so a dual-stack receiver still works when the
        // first family is unreachable from this host.
        .resolve_to_addrs(&lookup_host, &addrs)
        .user_agent("maxplayer-webhooks/1")
        .build()
    {
        Ok(client) => client,
        Err(_) => return SendResult::not_sent("HTTP client initialization failed", started),
    };
    let request = client
        .post(url)
        .header(reqwest::header::CONTENT_TYPE, "application/json");
    let request = match auth {
        Auth::Signature { signature, .. } => {
            request.header(super::signing::SIGNATURE_HEADER, signature)
        }
        Auth::RoutineToken { token, .. } => {
            let Ok(mut bearer) = reqwest::header::HeaderValue::from_str(&format!("Bearer {token}"))
            else {
                return SendResult::not_sent("stored token is not a valid header value", started);
            };
            // Kept out of any debug rendering of the request.
            bearer.set_sensitive(true);
            request
                .header(reqwest::header::AUTHORIZATION, bearer)
                .header("anthropic-version", ANTHROPIC_VERSION)
                .header("anthropic-beta", ANTHROPIC_BETA)
        }
    };
    let request = match auth.extra_header() {
        (None, _) => request,
        (Some((name, value)), preset) => match extra_header(name, value, preset) {
            Some((name, value)) => request.header(name, value),
            // Checked at set and again here: a stored header that fails the rules is never
            // sent, and the request never goes out without it.
            None => {
                return SendResult::not_sent(
                    "stored header is not valid; set the webhook again",
                    started,
                )
            }
        },
    };
    dispatched.store(true, Ordering::SeqCst);
    let sent = request.body(body).send().await;
    let mut response = match sent {
        Ok(response) => response,
        Err(e) if e.is_timeout() => return SendResult::error("request timed out", started),
        // A connect error (TCP or TLS) means no request was written.
        Err(e) if e.is_connect() => return SendResult::not_sent("connection failed", started),
        Err(_) => return SendResult::error("request failed", started),
    };
    let status = response.status().as_u16();
    let retry_after = response
        .headers()
        .get(reqwest::header::RETRY_AFTER)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.trim().parse::<u64>().ok());
    // A routine fire's 2xx answer names the session it started; anything else is read
    // (up to the cap) and discarded.
    let keep = matches!(auth, Auth::RoutineToken { .. }) && (200..300).contains(&status);
    let mut kept: Vec<u8> = Vec::new();
    let mut read = 0usize;
    while let Ok(Some(chunk)) = response.chunk().await {
        read += chunk.len();
        if read > MAX_RESPONSE_BYTES {
            break;
        }
        if keep {
            kept.extend_from_slice(&chunk);
        }
    }
    let routine_session = (keep && read <= MAX_RESPONSE_BYTES)
        .then(|| routine_session(&kept))
        .flatten();
    SendResult {
        status: Some(status),
        retry_after,
        error: None,
        latency_ms: started.elapsed().as_millis() as u64,
        not_sent: false,
        routine_session,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn urls_must_be_https_without_credentials() {
        assert!(validate_url("https://example.com/hook", false).is_ok());
        assert_eq!(
            validate_url("http://example.com/hook", false).unwrap_err(),
            "url must use https"
        );
        assert_eq!(
            validate_url("ftp://example.com", false).unwrap_err(),
            "url must use https"
        );
        assert!(validate_url("https://user:pw@example.com/", false).is_err());
        assert!(validate_url("not a url", false).is_err());
        assert!(validate_url(&format!("https://example.com/{}", "a".repeat(2048)), false).is_err());
    }

    /// A URL under the limit as typed can pass it once normalized (a space becomes
    /// `%20`); it is refused here, not by the database. (Advisor M4.) Spaces sit
    /// between letters because the parser trims trailing ones.
    #[test]
    fn the_normalized_url_must_fit() {
        let raw = format!("https://example.com/?{}", " a".repeat(700));
        assert!(raw.len() <= MAX_URL_LEN);
        assert_eq!(
            validate_url(&raw, false).unwrap_err(),
            "url is longer than 2048 characters"
        );
        let fits = format!("https://example.com/?{}", " a".repeat(300));
        assert!(validate_url(&fits, false).unwrap().as_str().len() <= MAX_URL_LEN);
    }

    #[test]
    fn private_ip_literals_are_refused() {
        for url in [
            "https://127.0.0.1/",
            "https://10.0.0.1/",
            "https://169.254.169.254/latest/meta-data",
            "https://[::1]/",
            "https://192.168.1.1/",
            "https://100.64.0.1/",
        ] {
            assert!(validate_url(url, false).is_err(), "{url}");
        }
        assert!(validate_url("https://93.184.215.14/", false).is_ok());
    }

    #[test]
    fn loopback_http_only_under_the_test_switch() {
        assert!(validate_url("http://127.0.0.1:8080/x", false).is_err());
        assert!(validate_url("http://127.0.0.1:8080/x", true).is_ok());
        assert!(validate_url("http://10.0.0.1/x", true).is_err());
        assert!(validate_url("http://localhost:8080/x", true).is_err());
        // The switch never opens https to private space.
        assert!(validate_url("https://127.0.0.1/", true).is_err());
    }

    /// Refused, and the error does not say which address the name resolved to.
    /// (Advisor M3.)
    #[tokio::test]
    async fn send_refuses_a_name_resolving_to_loopback() {
        let r = post(
            "https://localhost:9/x",
            b"{}".to_vec(),
            Auth::signature("t=1,v1=00"),
            false,
        )
        .await;
        assert_eq!(r.status, None);
        assert!(r.not_sent, "refused before anything was sent");
        let error = r.error.unwrap();
        assert!(error.starts_with("refused"), "localhost must be refused");
        assert!(
            !error.contains("127.0.0.1") && !error.contains("::1"),
            "the resolved address must not leak: {error}"
        );
    }

    /// A receiver that never answers costs one [`TIMEOUT`], not more. (Advisor H2.)
    #[tokio::test]
    async fn a_hanging_receiver_costs_one_timeout() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        // Accept and hold connections without ever answering.
        let held = tokio::spawn(async move {
            let mut open = Vec::new();
            while let Ok((socket, _)) = listener.accept().await {
                open.push(socket);
            }
        });
        let started = Instant::now();
        let r = post(
            &format!("http://{addr}/x"),
            b"{}".to_vec(),
            Auth::signature("t=1,v1=00"),
            true,
        )
        .await;
        let took = started.elapsed();
        held.abort();
        assert_eq!(r.status, None);
        assert_eq!(r.error.as_deref(), Some("request timed out"));
        assert!(
            !r.not_sent,
            "a request that was written and timed out may have been acted on"
        );
        assert!(took < TIMEOUT + Duration::from_secs(2), "{took:?}");
    }

    const FIRE: &str =
        "https://api.anthropic.com/v1/claude_code/routines/trig_01ABCDEFGHJKLMNOPQRSTUVW/fire";

    /// The token only ever goes to Anthropic's fire path.
    #[test]
    fn routine_urls_are_only_the_anthropic_fire_path() {
        assert!(validate_routine_url(FIRE, false).is_ok());
        assert!(validate_routine_url(
            "HTTPS://API.Anthropic.com/v1/claude_code/routines/trig_1/fire",
            false
        )
        .is_ok());
        for bad in [
            "https://api.anthropic.com/v1/claude_code/routines/trig_1/fire/",
            "https://api.anthropic.com/v1/claude_code/routines/trig_1/fire?x=1",
            "https://api.anthropic.com/v1/claude_code/routines/trig_1/fire#f",
            "https://api.anthropic.com:8443/v1/claude_code/routines/trig_1/fire",
            "https://api.anthropic.com/v1/claude_code/routines//fire",
            "https://api.anthropic.com/v1/claude_code/routines/trig%2F1/fire",
            "https://api.anthropic.com/v1/claude_code/routines/a/b/fire",
            "https://api.anthropic.com/v1/messages",
            "https://api.anthropic.com.evil.example/v1/claude_code/routines/trig_1/fire",
            "https://evil.example/v1/claude_code/routines/trig_1/fire",
            "https://u:p@api.anthropic.com/v1/claude_code/routines/trig_1/fire",
            "http://api.anthropic.com/v1/claude_code/routines/trig_1/fire",
            "http://127.0.0.1:9/v1/claude_code/routines/trig_1/fire",
        ] {
            assert!(validate_routine_url(bad, false).is_err(), "{bad}");
        }
        let long = format!(
            "https://api.anthropic.com/v1/claude_code/routines/{}/fire",
            "a".repeat(129)
        );
        assert!(validate_routine_url(&long, false).is_err());
        // Loopback http with the same path only under the test switch.
        assert!(validate_routine_url(
            "http://127.0.0.1:9/v1/claude_code/routines/trig_1/fire",
            true
        )
        .is_ok());
        assert!(validate_routine_url("http://127.0.0.1:9/hook", true).is_err());
        assert!(
            validate_routine_url("http://10.0.0.1/v1/claude_code/routines/trig_1/fire", true)
                .is_err()
        );
    }

    #[test]
    fn only_the_session_id_and_https_url_pass_through() {
        let s = routine_session(
            br#"{"type":"routine_fire","claude_code_session_id":"session_01HJK","claude_code_session_url":"https://claude.ai/code/session_01HJK","extra":"x"}"#,
        )
        .unwrap();
        assert_eq!(s.id.as_deref(), Some("session_01HJK"));
        assert_eq!(
            s.url.as_deref(),
            Some("https://claude.ai/code/session_01HJK")
        );
        let s = routine_session(
            br#"{"claude_code_session_id":"bad id
","claude_code_session_url":"javascript:alert(1)"}"#,
        );
        assert_eq!(s, None);
        assert_eq!(routine_session(b"not json"), None);
        assert_eq!(routine_session(br#"{"type":"routine_fire"}"#), None);
    }

    #[test]
    fn auth_debug_never_prints_a_token() {
        let shown = format!("{:?}", Auth::routine("sk-ant-oat01-plaintext"));
        assert!(!shown.contains("plaintext"), "{shown}");
        assert!(shown.contains("<redacted>"));
        for auth in [
            Auth::Signature {
                signature: "t=1,v1=00",
                header: Some(("Authorization", "Bearer hdr-plaintext")),
            },
            Auth::RoutineToken {
                token: "sk-ant-oat01-plaintext",
                header: Some(("X-Trace", "hdr-plaintext")),
            },
        ] {
            let shown = format!("{auth:?}");
            assert!(!shown.contains("plaintext"), "{shown}");
            assert!(shown.contains("<redacted>"), "{shown}");
        }
    }

    /// The custom header goes out next to the signature (generic) or the token (routine).
    #[tokio::test]
    async fn the_custom_header_is_sent_with_either_preset() {
        let (base, server) = record_one("200 OK", "{}".to_owned()).await;
        let r = post(
            &format!("{base}/hook"),
            b"{}".to_vec(),
            Auth::Signature {
                signature: "t=1,v1=00",
                header: Some(("Authorization", "Bearer wake-key-1")),
            },
            true,
        )
        .await;
        let lower = server.await.unwrap().to_ascii_lowercase();
        assert_eq!(r.status, Some(200));
        assert!(
            lower.contains("authorization: bearer wake-key-1\r\n"),
            "{lower}"
        );
        assert!(
            lower.contains("x-maxplayer-signature: t=1,v1=00\r\n"),
            "{lower}"
        );

        let (base, server) = record_one("200 OK", "{}".to_owned()).await;
        let r = post(
            &format!("{base}/v1/claude_code/routines/trig_1/fire"),
            b"{}".to_vec(),
            Auth::RoutineToken {
                token: "sk-ant-oat01-test",
                header: Some(("X-Trace", "trace-7")),
            },
            true,
        )
        .await;
        let lower = server.await.unwrap().to_ascii_lowercase();
        assert_eq!(r.status, Some(200));
        assert!(lower.contains("x-trace: trace-7\r\n"), "{lower}");
        assert!(
            lower.contains("authorization: bearer sk-ant-oat01-test\r\n"),
            "{lower}"
        );
        assert_eq!(lower.matches("authorization:").count(), 1, "{lower}");
    }

    /// A stored header that fails the rules (for its preset) is never sent, and the request
    /// does not go out without it.
    #[tokio::test]
    async fn an_invalid_stored_header_stops_the_request() {
        for (path, auth) in [
            (
                "/hook",
                Auth::Signature {
                    signature: "t=1,v1=00",
                    header: Some(("X-Maxplayer-Signature", "t=1,v1=forged")),
                },
            ),
            (
                "/hook",
                Auth::Signature {
                    signature: "t=1,v1=00",
                    header: Some(("X-Key", "line\r\nX-Evil: 1")),
                },
            ),
            (
                "/v1/claude_code/routines/trig_1/fire",
                Auth::RoutineToken {
                    token: "sk-ant-oat01-test",
                    header: Some(("Authorization", "Bearer other")),
                },
            ),
        ] {
            let (base, server) = record_one("200 OK", "{}".to_owned()).await;
            let r = post(&format!("{base}{path}"), b"{}".to_vec(), auth, true).await;
            assert_eq!(r.status, None);
            assert_eq!(
                r.error.as_deref(),
                Some("stored header is not valid; set the webhook again")
            );
            assert!(!r.may_have_started_session());
            assert!(!server.is_finished(), "nothing reached the receiver");
            server.abort();
        }
    }

    /// A one-request http server that records what it got and answers `answer`.
    async fn record_one(
        status: &'static str,
        body: String,
    ) -> (String, tokio::task::JoinHandle<String>) {
        let answer = format!(
            "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let task = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut seen = Vec::new();
            let mut buf = [0u8; 4096];
            loop {
                let n = socket.read(&mut buf).await.unwrap();
                seen.extend_from_slice(&buf[..n]);
                let text = String::from_utf8_lossy(&seen).to_string();
                if let Some(end) = text.find("\r\n\r\n") {
                    let length = text[..end]
                        .lines()
                        .find_map(|l| {
                            l.to_ascii_lowercase()
                                .strip_prefix("content-length:")
                                .map(|v| v.trim().parse::<usize>().unwrap())
                        })
                        .unwrap_or(0);
                    if seen.len() >= end + 4 + length {
                        break;
                    }
                }
                if n == 0 {
                    break;
                }
            }
            socket.write_all(answer.as_bytes()).await.unwrap();
            String::from_utf8_lossy(&seen).to_string()
        });
        (format!("http://{addr}"), task)
    }

    #[tokio::test]
    async fn a_routine_fire_sends_the_anthropic_headers_and_no_signature() {
        let body = br#"{"session":"x"}"#;
        let answer = r#"{"type":"routine_fire","claude_code_session_id":"session_01ABC","claude_code_session_url":"https://claude.ai/code/session_01AB"}"#;
        let (base, server) = record_one("200 OK", answer.to_owned()).await;
        let url = format!("{base}/v1/claude_code/routines/trig_1/fire");
        let r = post(
            &url,
            body.to_vec(),
            Auth::routine("sk-ant-oat01-test"),
            true,
        )
        .await;
        let seen = server.await.unwrap();
        let lower = seen.to_ascii_lowercase();
        assert!(
            seen.starts_with("POST /v1/claude_code/routines/trig_1/fire HTTP/1.1"),
            "{seen}"
        );
        assert!(
            lower.contains("authorization: bearer sk-ant-oat01-test\r\n"),
            "{seen}"
        );
        assert!(
            lower.contains("anthropic-version: 2023-06-01\r\n"),
            "{seen}"
        );
        assert!(
            lower.contains("anthropic-beta: experimental-cc-routine-2026-04-01\r\n"),
            "{seen}"
        );
        assert!(
            lower.contains("content-type: application/json\r\n"),
            "{seen}"
        );
        assert!(!lower.contains("x-maxplayer-signature"), "{seen}");
        assert!(seen.ends_with(r#"{"session":"x"}"#), "{seen}");
        assert_eq!(r.status, Some(200));
        let session = r.routine_session.unwrap();
        assert_eq!(session.id.as_deref(), Some("session_01ABC"));
        assert_eq!(
            session.url.as_deref(),
            Some("https://claude.ai/code/session_01AB")
        );
    }

    #[tokio::test]
    async fn a_routine_token_never_goes_to_another_url_and_a_refused_connect_is_not_sent() {
        let r = post(
            "https://example.com/hook",
            b"{}".to_vec(),
            Auth::routine("t"),
            true,
        )
        .await;
        assert!(
            r.not_sent
                && r.error
                    .unwrap()
                    .starts_with("url for the claude-routine preset")
        );
        // A port nothing listens on: refused while connecting.
        let free = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = free.local_addr().unwrap().port();
        drop(free);
        let r = post(
            &format!("http://127.0.0.1:{port}/v1/claude_code/routines/trig_1/fire"),
            b"{}".to_vec(),
            Auth::routine("t"),
            true,
        )
        .await;
        assert_eq!(r.error.as_deref(), Some("connection failed"));
        assert!(r.not_sent);
    }
}
