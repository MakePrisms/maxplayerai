//! One-shot NIP-FA login. Only the random challenge and callback URL reach
//! the browser; the handoff secret and adapter session stay in this process.
use super::{identity, runtime::Result};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use chrono::{DateTime, FixedOffset};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    io::{IsTerminal, Write},
    time::{Duration, SystemTime},
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    time::timeout,
};
use uuid::Uuid;

const BASE: &str = "https://app.builderlab.xyz/api/goose/v1";
const FAIL: &str = "Builderlab sign-in failed; no enrollment attempted";

fn callback(raw: &[u8], host: &str, path: &str) -> Option<String> {
    let mut headers = [httparse::EMPTY_HEADER; 64];
    let mut request = httparse::Request::new(&mut headers);
    if !request.parse(raw).ok()?.is_complete() || request.method != Some("GET") {
        return None;
    }
    let mut hosts = request
        .headers
        .iter()
        .filter(|h| h.name.eq_ignore_ascii_case("host"));
    if hosts.next()?.value != host.as_bytes() || hosts.next().is_some() {
        return None;
    }
    let (actual, q) = request.path?.split_once('?')?;
    if actual != path {
        return None;
    }
    let mut query = reqwest::Url::parse("http://127.0.0.1/").ok()?;
    query.set_query(Some(q));
    let mut pairs = query.query_pairs();
    let (name, code) = pairs.next()?;
    if name != "code"
        || code.is_empty()
        || code.len() > 4096
        || code.chars().any(char::is_control)
        || pairs.next().is_some()
    {
        return None;
    }
    Some(code.into_owned())
}

async fn accept(mut socket: TcpStream, host: &str, path: &str) -> Option<String> {
    let mut buf = [0u8; 16384];
    let mut end: usize = 0;
    loop {
        let n = socket.read(&mut buf[end..]).await.ok()?;
        if n == 0 {
            return None;
        }
        let start = end.saturating_sub(3);
        end += n;
        if buf[start..end].windows(4).any(|v| v == b"\r\n\r\n") {
            break;
        }
        if end == buf.len() {
            return None;
        }
    }
    let code = callback(&buf[..end], host, path);
    let (status, body) = if code.is_some() {
        (
            "200 OK",
            "Sign-in received. Return to the terminal to check enrollment.",
        )
    } else {
        ("400 Bad Request", "Invalid callback.")
    };
    let _=socket.write_all(format!("HTTP/1.1 {status}\r\nContent-Type: text/plain\r\nCache-Control: no-store\r\nReferrer-Policy: no-referrer\r\nConnection: close\r\n\r\n{body}").as_bytes()).await;
    code
}

fn expiry(data: &Value) -> Result<DateTime<FixedOffset>> {
    DateTime::parse_from_rfc3339(data["expires_at"].as_str().ok_or(FAIL)?).map_err(|_| FAIL)
}

fn checked(exchange: &Value, session: &Value) -> Result<()> {
    let expires = expiry(exchange)?;
    if expires != expiry(session)? || expires <= DateTime::<chrono::Utc>::from(SystemTime::now()) {
        return Err(FAIL);
    }
    Ok(())
}

// Browsers may open speculative connections before the real callback.
async fn wait_for_code(listener: &TcpListener, host: &str, path: &str) -> Result<String> {
    use futures_util::{StreamExt, stream::FuturesUnordered};
    let mut requests = FuturesUnordered::new();
    loop {
        tokio::select! {
            accepted=listener.accept(), if requests.len()<4=>{
                let (socket,_)=accepted.map_err(|_|FAIL)?;
                requests.push(timeout(Duration::from_secs(3),accept(socket,host,path)));
            }
            result=requests.next(), if !requests.is_empty()=>{
                if let Some(Ok(Some(code)))=result{return Ok(code)}
            }
        }
    }
}

pub(super) async fn login() -> Result<String> {
    let mut tty = std::fs::OpenOptions::new()
        .write(true)
        .open("/dev/tty")
        .map_err(|_| "browser enrollment needs a private terminal")?;
    if !tty.is_terminal() {
        return Err(FAIL);
    }
    let listener = TcpListener::bind("127.0.0.1:0").await.map_err(|_| FAIL)?;
    let host = listener.local_addr().map_err(|_| FAIL)?.to_string();
    let path = format!("/callback/{}", Uuid::new_v4());
    let secret =
        URL_SAFE_NO_PAD.encode([*Uuid::new_v4().as_bytes(), *Uuid::new_v4().as_bytes()].concat());
    let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(secret.as_bytes()));
    let mut url = reqwest::Url::parse(&format!("{BASE}/login/start")).map_err(|_| FAIL)?;
    url.query_pairs_mut()
        .append_pair("return_to", &format!("http://{host}{path}"))
        .append_pair("handoff_challenge", &challenge)
        .append_pair("handoff_challenge_method", "S256");
    writeln!(
        tty,
        "Open privately within 5 minutes on this machine ({host}); do not share:\n{url}"
    )
    .map_err(|_| FAIL)?;
    let code = timeout(
        Duration::from_secs(300),
        wait_for_code(&listener, &host, &path),
    )
    .await
    .map_err(|_| "sign-in timed out; no enrollment attempted")??;
    drop(listener);
    let client = identity::client()?;
    let response = client
        .post(format!("{BASE}/login/exchange"))
        .header("Content-Type", "application/json")
        .body(json!({"code":code,"handoff_secret":secret}).to_string())
        .send()
        .await
        .map_err(|_| FAIL)?;
    let exchange = identity::read_response(response).await.map_err(|_| FAIL)?;
    let token = exchange["session_token"]
        .as_str()
        .filter(|s| !s.trim().is_empty() && s.len() <= 8192)
        .ok_or(FAIL)?;
    let response = client
        .get(format!("{BASE}/session"))
        .bearer_auth(token)
        .send()
        .await
        .map_err(|_| FAIL)?;
    let session = identity::read_response(response).await.map_err(|_| FAIL)?;
    checked(&exchange, &session)?;
    Ok(token.into())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_one_code_for_exact_loopback_callback() {
        let parse = |target: &str, host: &str| {
            callback(
                format!("GET {target} HTTP/1.1\r\nHost: {host}\r\n\r\n").as_bytes(),
                "127.0.0.1:8",
                "/nonce",
            )
        };
        assert_eq!(
            parse("/nonce?code=x%2By", "127.0.0.1:8").as_deref(),
            Some("x+y")
        );
        for target in [
            "/other?code=x",
            "/nonce?code=",
            "/nonce?code=x&code=y",
            "/nonce?error=x",
            "/nonce?code=x&error=y",
        ] {
            assert!(parse(target, "127.0.0.1:8").is_none())
        }
        assert!(parse("/nonce?code=x", "localhost:8").is_none());
        assert!(parse("/nonce?code=x", "127.0.0.1:8\r\nHost: a").is_none());
    }
    #[test]
    fn same_unexpired_instant() {
        let data = |v: &str| json!({"expires_at":v});
        let e = data("2099-01-01T00:00:00Z");
        assert!(checked(&e, &data("2099-01-01T01:00:00+01:00")).is_ok());
        assert!(checked(&e, &data("2099-01-01T00:00:01Z")).is_err());
        let old = data("2000-01-01T00:00:00Z");
        assert!(checked(&old, &old).is_err());
    }

    #[tokio::test]
    async fn callback_does_not_wait_for_stalled_or_oversized_requests() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let host = addr.to_string();
        let _stalled = TcpStream::connect(addr).await.unwrap();
        let mut large = TcpStream::connect(addr).await.unwrap();
        large.write_all(&[b'x'; 16384]).await.unwrap();
        let mut browser = TcpStream::connect(addr).await.unwrap();
        browser
            .write_all(format!("GET /nonce?code=x%2By HTTP/1.1\r\nHost: {host}\r\n\r\n").as_bytes())
            .await
            .unwrap();
        let code = timeout(
            Duration::from_secs(2),
            wait_for_code(&listener, &host, "/nonce"),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(code, "x+y");
        let mut reply = String::new();
        browser.read_to_string(&mut reply).await.unwrap();
        assert!(reply.starts_with("HTTP/1.1 200 OK"));
        assert!(!reply.contains("x+y"));
    }
}
