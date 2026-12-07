//! MAXPLAYER: the SSRF-safe webhook POST.
//!
//! Same posture as Buzz's workflow `call_webhook` (`buzz-workflow` executor): resolve the
//! host, refuse it if ANY address is non-global, pin the connection to the checked addresses,
//! no proxy, no redirects, a 10 s total timeout (DNS, connect, request and response read
//! together) and a capped response read. Errors never name a resolved address, so a
//! caller cannot use `webhook test` to map internal DNS. Only `https` is
//! accepted, except `http` to a loopback address when the relay is configured for local
//! tests (`MAXPLAYER_WEBHOOKS_ALLOW_HTTP_LOOPBACK`).

use std::net::{IpAddr, SocketAddr};
use std::time::{Duration, Instant};

/// Total time allowed for one delivery, DNS included.
pub const TIMEOUT: Duration = Duration::from_secs(10);
/// The response body is read (and discarded) up to this many bytes.
const MAX_RESPONSE_BYTES: usize = 64 * 1024;
/// Longest accepted URL.
pub const MAX_URL_LEN: usize = 2048;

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
}

impl SendResult {
    fn error(error: impl Into<String>, started: Instant) -> Self {
        Self {
            status: None,
            retry_after: None,
            error: Some(error.into()),
            latency_ms: started.elapsed().as_millis() as u64,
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

/// A global unicast address; or, for `http` under the test switch, a loopback one.
pub fn address_allowed(ip: IpAddr, scheme: &str, allow_http_loopback: bool) -> bool {
    if scheme == "http" {
        return allow_http_loopback && ip.is_loopback();
    }
    !buzz_core::network::is_not_global_unicast(&ip)
}

/// POST `body` with the signature header. Never follows a redirect. The whole attempt,
/// DNS included, ends after [`TIMEOUT`].
pub async fn post(
    raw_url: &str,
    body: Vec<u8>,
    signature: &str,
    allow_http_loopback: bool,
) -> SendResult {
    let started = Instant::now();
    match tokio::time::timeout(
        TIMEOUT,
        post_inner(raw_url, body, signature, allow_http_loopback, started),
    )
    .await
    {
        Ok(result) => result,
        Err(_) => SendResult::error("request timed out", started),
    }
}

async fn post_inner(
    raw_url: &str,
    body: Vec<u8>,
    signature: &str,
    allow_http_loopback: bool,
    started: Instant,
) -> SendResult {
    let url = match validate_url(raw_url, allow_http_loopback) {
        Ok(url) => url,
        Err(e) => return SendResult::error(e, started),
    };
    let Some(host) = url.host_str().map(str::to_owned) else {
        return SendResult::error("url has no host", started);
    };
    let port = url.port_or_known_default().unwrap_or(443);
    let lookup_host = host
        .trim_start_matches('[')
        .trim_end_matches(']')
        .to_owned();
    let addrs: Vec<SocketAddr> = match tokio::net::lookup_host((lookup_host.as_str(), port)).await {
        Ok(addrs) => addrs.collect(),
        Err(_) => return SendResult::error("DNS resolution failed", started),
    };
    if addrs.is_empty() {
        return SendResult::error("DNS resolution returned no addresses", started);
    }
    if addrs
        .iter()
        .any(|a| !address_allowed(a.ip(), url.scheme(), allow_http_loopback))
    {
        // Not which address: the answer would let a caller map internal names.
        return SendResult::error(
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
        Err(_) => return SendResult::error("HTTP client initialization failed", started),
    };
    let sent = client
        .post(url)
        .header(reqwest::header::CONTENT_TYPE, "application/json")
        .header(super::signing::SIGNATURE_HEADER, signature)
        .body(body)
        .send()
        .await;
    let mut response = match sent {
        Ok(response) => response,
        Err(e) if e.is_timeout() => return SendResult::error("request timed out", started),
        Err(e) if e.is_connect() => return SendResult::error("connection failed", started),
        Err(_) => return SendResult::error("request failed", started),
    };
    let status = response.status().as_u16();
    let retry_after = response
        .headers()
        .get(reqwest::header::RETRY_AFTER)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.trim().parse::<u64>().ok());
    let mut read = 0usize;
    while let Ok(Some(chunk)) = response.chunk().await {
        read += chunk.len();
        if read > MAX_RESPONSE_BYTES {
            break;
        }
    }
    SendResult {
        status: Some(status),
        retry_after,
        error: None,
        latency_ms: started.elapsed().as_millis() as u64,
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
        let r = post("https://localhost:9/x", b"{}".to_vec(), "t=1,v1=00", false).await;
        assert_eq!(r.status, None);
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
            "t=1,v1=00",
            true,
        )
        .await;
        let took = started.elapsed();
        held.abort();
        assert_eq!(r.status, None);
        assert_eq!(r.error.as_deref(), Some("request timed out"));
        assert!(took < TIMEOUT + Duration::from_secs(2), "{took:?}");
    }
}
