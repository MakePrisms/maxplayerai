//! Client for the relay's outgoing-webhook registration (`docs/specs/outgoing-webhooks.md` §5):
//! `maxplayer webhook set|show|test|rotate-secret|delete` and the `webhook_*` MCP tools.
//!
//! The relay serves five JSON `POST` routes under `/api/maxplayer/webhook/`. Each request is
//! NIP-98 signed by the home key over the relay's public HTTPS URL, with a `payload` tag (SHA-256
//! of the exact body) and a random `nonce`, exactly as [`crate::registration::authorization`]
//! signs registration requests. Only a relay member can call them; an agent only ever reads or
//! changes its own registration.
//!
//! Secrets: a webhook secret is never taken from a command-line value, never printed and never
//! returned inline by the MCP tools. A caller supplies one from a file ([`read_secret_file`]) or a
//! named environment variable ([`secret_from_env`]); otherwise the relay generates one and
//! returns it once, which [`write_secret_file`] stores in a mode-0600 file. [`Secret`]'s `Debug`
//! is redacted, and [`Reply::body`] never holds the secret field.

use std::fs::{self, OpenOptions};
use std::io::Write as _;
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::{Path, PathBuf};
use std::time::Duration;

use nostr_sdk::prelude::{Keys, Timestamp, Url};
use serde_json::{Value, json};

/// Route paths on the relay (`buzz-relay` `maxplayer_webhooks::api`).
pub const PATH_SET: &str = "/api/maxplayer/webhook/set";
pub const PATH_SHOW: &str = "/api/maxplayer/webhook/show";
pub const PATH_TEST: &str = "/api/maxplayer/webhook/test";
pub const PATH_ROTATE: &str = "/api/maxplayer/webhook/rotate-secret";
pub const PATH_DELETE: &str = "/api/maxplayer/webhook/delete";

/// Events an agent can subscribe to, in the relay's order (its default is all of them).
pub const EVENTS: &[&str] = &["team.message", "team.member_joined"];
/// Where a relay-generated secret goes when the caller names no file: `<home>/webhook.secret`.
pub const DEFAULT_SECRET_FILE: &str = "webhook.secret";
/// Accepted secret lengths, as the relay checks them.
pub const MIN_SECRET_LEN: usize = 32;
pub const MAX_SECRET_LEN: usize = 256;
/// Longest rotation grace the relay accepts (24 h); its default is 15 minutes.
pub const MAX_GRACE_SECS: u64 = 86_400;
/// A secret file larger than this is not a secret file.
const MAX_SECRET_FILE_BYTES: u64 = 4096;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// `test` waits for the relay's own 10 s delivery attempt, so the whole call gets more than that.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(25);

/// A webhook secret. `Debug` never shows it; read it with [`Secret::expose`].
#[derive(Clone, PartialEq, Eq)]
pub struct Secret(String);

impl Secret {
    /// Validate a secret: 32 to 256 printable ASCII characters, no whitespace.
    pub fn new(value: String) -> Result<Self, WebhookError> {
        validate_secret(&value).map_err(|why| WebhookError::Input(why.to_owned()))?;
        Ok(Self(value))
    }
    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Debug for Secret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Secret(<redacted>)")
    }
}

/// The relay's rule for a caller-supplied secret.
pub fn validate_secret(secret: &str) -> Result<(), &'static str> {
    if !(MIN_SECRET_LEN..=MAX_SECRET_LEN).contains(&secret.len()) {
        return Err("a webhook secret must be 32 to 256 characters");
    }
    if !secret.bytes().all(|b| b.is_ascii_graphic()) {
        return Err("a webhook secret must be printable ASCII with no whitespace");
    }
    Ok(())
}

/// Read a secret from `path`: the whole file, minus one trailing newline (`\n` or `\r\n`).
pub fn read_secret_file(path: &Path) -> Result<Secret, WebhookError> {
    let shown = path.display();
    let unreadable = |e: std::io::Error| {
        WebhookError::Input(format!("cannot read the secret file {shown}: {e}"))
    };
    let file = fs::File::open(path).map_err(unreadable)?;
    let meta = file.metadata().map_err(unreadable)?;
    if !meta.is_file() {
        return Err(WebhookError::Input(format!(
            "the secret file {shown} is not a regular file"
        )));
    }
    if meta.len() > MAX_SECRET_FILE_BYTES {
        return Err(WebhookError::Input(format!(
            "the secret file {shown} is larger than {MAX_SECRET_FILE_BYTES} bytes"
        )));
    }
    let mut raw = String::new();
    std::io::Read::read_to_string(
        &mut std::io::Read::take(file, MAX_SECRET_FILE_BYTES),
        &mut raw,
    )
    .map_err(unreadable)?;
    let value = raw
        .strip_suffix("\r\n")
        .or_else(|| raw.strip_suffix('\n'))
        .unwrap_or(&raw)
        .to_owned();
    Secret::new(value).map_err(|e| WebhookError::Input(format!("{e} (in {shown})")))
}

/// Read a secret from the environment variable `name` (the value, not the name, is the secret).
pub fn secret_from_env(name: &str) -> Result<Secret, WebhookError> {
    let value = std::env::var(name).map_err(|_| {
        WebhookError::Input(format!(
            "the environment variable {name} is not set (or not UTF-8)"
        ))
    })?;
    Secret::new(value).map_err(|e| WebhookError::Input(format!("{e} (in ${name})")))
}

/// Store `secret` at `path` with mode 0600, replacing any file there in one step (a temporary file
/// next to it, then a rename), so a reader never sees a half-written secret. The parent directory
/// must exist. Nothing is printed.
pub fn write_secret_file(path: &Path, secret: &Secret) -> std::io::Result<()> {
    let parent = match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p.to_path_buf(),
        _ => PathBuf::from("."),
    };
    let name = path
        .file_name()
        .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::InvalidInput, "not a file path"))?;
    if fs::metadata(path).is_ok_and(|m| m.is_dir()) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "the secret file path is a directory",
        ));
    }
    let mut suffix = [0u8; 8];
    let _ = getrandom::fill(&mut suffix);
    let tmp = parent.join(format!(
        ".{}.{}.tmp",
        name.to_string_lossy(),
        hex::encode(suffix)
    ));
    let written = (|| {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&tmp)?;
        file.write_all(secret.expose().as_bytes())?;
        file.sync_all()?;
        fs::rename(&tmp, path)
    })();
    if written.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    written
}

/// `--grace`: `0`, plain seconds, or a number with `s`, `m` or `h`; at most 24 h.
pub fn parse_grace(raw: &str) -> Result<u64, WebhookError> {
    let raw = raw.trim();
    let bad = || {
        WebhookError::Input(format!(
            "the grace period takes e.g. 0, 90s, 15m or 2h (at most 24h), not {raw:?}"
        ))
    };
    let (digits, unit) = match raw.char_indices().last() {
        Some((i, 's')) => (&raw[..i], 1),
        Some((i, 'm')) => (&raw[..i], 60),
        Some((i, 'h')) => (&raw[..i], 3600),
        Some(_) => (raw, 1),
        None => return Err(bad()),
    };
    let secs = digits
        .parse::<u64>()
        .ok()
        .and_then(|n| n.checked_mul(unit))
        .ok_or_else(bad)?;
    if secs > MAX_GRACE_SECS {
        return Err(bad());
    }
    Ok(secs)
}

/// `--events a,b` (or a list): known names only, no duplicates, at least one.
pub fn parse_events<'a>(
    names: impl IntoIterator<Item = &'a str>,
) -> Result<Vec<String>, WebhookError> {
    let mut out: Vec<String> = Vec::new();
    for name in names {
        let name = name.trim();
        if name.is_empty() {
            continue;
        }
        if !EVENTS.contains(&name) {
            return Err(WebhookError::Input(format!(
                "unknown event {name:?}; expected one of {}",
                EVENTS.join(", ")
            )));
        }
        if !out.iter().any(|e| e == name) {
            out.push(name.to_owned());
        }
    }
    if out.is_empty() {
        return Err(WebhookError::Input("name at least one event".to_owned()));
    }
    Ok(out)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WebhookError {
    /// The relay refused the request with its `{error}` body.
    Api { status: u16, message: String },
    /// The relay could not be reached, or the connection broke.
    Network { url: String, detail: String },
    /// Something answered that is not the relay's JSON (a proxy page, a bad gateway, a redirect).
    BadResponse { url: String, status: u16 },
    /// Bad input caught before anything was sent.
    Input(String),
}

impl std::fmt::Display for WebhookError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Api {
                status: 401 | 403,
                message,
            } => write!(
                f,
                "the relay refused this key ({message}): it must be linked to an email \
                 (`maxplayer account link`) and a member of the relay"
            ),
            Self::Api { status, message } => write!(
                f,
                "the relay refused the request (HTTP {status}): {message}"
            ),
            Self::Network { url, detail } => {
                write!(f, "could not reach the relay at {url}: {detail}")
            }
            Self::BadResponse { url, status } => {
                write!(
                    f,
                    "unexpected answer from {url} (HTTP {status}); is this a Maxplayer relay?"
                )
            }
            Self::Input(message) => f.write_str(message),
        }
    }
}

impl std::error::Error for WebhookError {}

/// One answer: the relay's JSON without any `secret` field, and the secret it returned, if any
/// (only when it generated one: a `set` that created the registration, or a `rotate-secret`
/// without a supplied secret).
#[derive(Debug)]
pub struct Reply {
    pub body: Value,
    pub secret: Option<Secret>,
}

/// One webhook session for one key on one relay.
pub struct WebhookClient {
    base: String,
    keys: Keys,
    http: reqwest::blocking::Client,
}

/// The relay's HTTP base for its websocket URL: `wss://h` → `https://h`; `ws://` only for a
/// loopback host (a local test relay), since requests can carry a secret.
pub fn http_base(relay_url: &str) -> Result<String, WebhookError> {
    let relay = relay_url.trim().trim_end_matches('/');
    let bad = |why: &str| WebhookError::Input(format!("relay URL {relay:?} is not usable: {why}"));
    let base = if let Some(rest) = relay.strip_prefix("wss://") {
        format!("https://{rest}")
    } else if let Some(rest) = relay.strip_prefix("ws://") {
        let base = format!("http://{rest}");
        if !crate::registration::is_loopback_host(&base) {
            return Err(bad("ws:// is only allowed for localhost or a loopback IP"));
        }
        base
    } else {
        return Err(bad("expected wss://…"));
    };
    let parsed = Url::parse(&base).map_err(|_| bad("not a URL"))?;
    if parsed.host_str().is_none()
        || parsed.path() != "/"
        || parsed.query().is_some()
        || parsed.fragment().is_some()
        || !parsed.username().is_empty()
        || parsed.password().is_some()
    {
        return Err(bad(
            "expected wss://host[:port] with no path, query or credentials",
        ));
    }
    Ok(base)
}

impl WebhookClient {
    pub fn new(relay_url: &str, keys: Keys) -> Result<Self, WebhookError> {
        Self::with_timeout(relay_url, keys, REQUEST_TIMEOUT)
    }

    /// [`Self::new`] with each request bounded by `timeout` (connect included), for a caller with a
    /// deadline of its own (an MCP tool).
    pub fn with_timeout(
        relay_url: &str,
        keys: Keys,
        timeout: Duration,
    ) -> Result<Self, WebhookError> {
        let base = http_base(relay_url)?;
        let mut builder = reqwest::blocking::Client::builder()
            .connect_timeout(CONNECT_TIMEOUT.min(timeout))
            .timeout(timeout)
            // A redirect would carry the signed header somewhere it was not signed for.
            .redirect(reqwest::redirect::Policy::none())
            .user_agent(concat!("maxplayer/", env!("CARGO_PKG_VERSION")));
        if crate::registration::is_loopback_host(&base) {
            // A proxy cannot reach this machine's loopback (a local test relay).
            builder = builder.no_proxy();
        }
        let http = builder.build().map_err(|error| WebhookError::Network {
            url: base.clone(),
            detail: format!("http client: {error}"),
        })?;
        Ok(Self { base, keys, http })
    }

    /// The exact URL a request to `path` goes to and is signed over.
    pub fn url(&self, path: &str) -> String {
        format!("{}{path}", self.base)
    }

    /// Register or update this key's webhook. `events: None` keeps the relay default (all);
    /// `secret: None` lets the relay generate one when this call creates the registration, and
    /// keeps the stored one on an update.
    pub fn set(
        &self,
        url: &str,
        events: Option<&[String]>,
        secret: Option<&Secret>,
    ) -> Result<Reply, WebhookError> {
        let mut body = json!({ "url": url.trim() });
        if let Some(events) = events {
            body["events"] = json!(events);
        }
        if let Some(secret) = secret {
            body["secret"] = json!(secret.expose());
        }
        self.post(PATH_SET, &body)
    }

    pub fn show(&self) -> Result<Reply, WebhookError> {
        self.post(PATH_SHOW, &json!({}))
    }

    /// The relay sends one signed `webhook.test` now and reports the receiver's answer.
    pub fn test(&self) -> Result<Reply, WebhookError> {
        self.post(PATH_TEST, &json!({}))
    }

    /// Replace the secret: `secret: None` lets the relay generate one (returned once). The old
    /// one keeps signing for `grace_secs` (`None`: the relay's 15 minutes; `Some(0)`: none).
    pub fn rotate(
        &self,
        secret: Option<&Secret>,
        grace_secs: Option<u64>,
    ) -> Result<Reply, WebhookError> {
        if grace_secs.is_some_and(|g| g > MAX_GRACE_SECS) {
            return Err(WebhookError::Input(
                "the grace period is at most 24h".to_owned(),
            ));
        }
        let mut body = json!({});
        if let Some(secret) = secret {
            body["secret"] = json!(secret.expose());
        }
        if let Some(grace) = grace_secs {
            body["grace_secs"] = json!(grace);
        }
        self.post(PATH_ROTATE, &body)
    }

    pub fn delete(&self) -> Result<Reply, WebhookError> {
        self.post(PATH_DELETE, &json!({}))
    }

    fn post(&self, path: &str, body: &Value) -> Result<Reply, WebhookError> {
        let url = self.url(path);
        let bytes = body.to_string().into_bytes();
        let auth = crate::registration::authorization(
            &self.keys,
            &url,
            "POST",
            Some(&bytes),
            Timestamp::now(),
            &crate::registration::random_nonce(),
        )
        .map_err(|e| WebhookError::Input(e.to_string()))?;
        let network = |error: reqwest::Error| WebhookError::Network {
            url: url.clone(),
            detail: if error.is_timeout() {
                "timed out".to_owned()
            } else if error.is_connect() {
                "could not connect".to_owned()
            } else {
                error.to_string()
            },
        };
        let response = self
            .http
            .post(&url)
            .header("Authorization", auth)
            .header("Accept", "application/json")
            .header("Content-Type", "application/json")
            .body(bytes)
            .send()
            .map_err(network)?;
        let status = response.status();
        let text = response.text().map_err(network)?;
        let parsed: Option<Value> = serde_json::from_str(&text).ok();
        if !status.is_success() {
            return match parsed
                .as_ref()
                .and_then(|v| v.get("error"))
                .and_then(Value::as_str)
            {
                Some(message) => Err(WebhookError::Api {
                    status: status.as_u16(),
                    message: message.to_owned(),
                }),
                None => Err(WebhookError::BadResponse {
                    url,
                    status: status.as_u16(),
                }),
            };
        }
        let bad = || WebhookError::BadResponse {
            url: url.clone(),
            status: status.as_u16(),
        };
        let mut body = match parsed {
            Some(body @ Value::Object(_)) => body,
            _ => return Err(bad()),
        };
        let secret = match body.as_object_mut().and_then(|map| map.remove("secret")) {
            Some(Value::String(secret)) => Some(Secret::new(secret).map_err(|_| bad())?),
            Some(_) => return Err(bad()),
            None => None,
        };
        Ok(Reply { body, secret })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead as _, BufReader, Read as _};
    use std::net::TcpListener;
    use std::os::unix::fs::PermissionsExt as _;

    use nostr_sdk::nips::nip98::{HttpMethod, verify_auth_header};

    const SECRET: &str = "s3cr3t-s3cr3t-s3cr3t-s3cr3t-s3cr3t-0123";

    /// One request as a loopback server received it.
    struct Seen {
        method: String,
        path: String,
        auth: String,
        body: Vec<u8>,
    }

    /// A one-request loopback "relay" answering `status` with `answer`; returns its ws:// URL.
    fn serve(
        status: &'static str,
        answer: &'static str,
    ) -> (String, std::thread::JoinHandle<Seen>) {
        let server = TcpListener::bind("127.0.0.1:0").unwrap();
        let relay = format!("ws://{}", server.local_addr().unwrap());
        let thread = std::thread::spawn(move || {
            let (mut socket, _) = server.accept().unwrap();
            let mut reader = BufReader::new(socket.try_clone().unwrap());
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            let mut parts = line.split_whitespace();
            let method = parts.next().unwrap().to_owned();
            let path = parts.next().unwrap().to_owned();
            let (mut auth, mut length) = (String::new(), 0usize);
            loop {
                let mut header = String::new();
                reader.read_line(&mut header).unwrap();
                let header = header.trim_end();
                if header.is_empty() {
                    break;
                }
                let (name, value) = header.split_once(':').unwrap();
                match name.to_ascii_lowercase().as_str() {
                    "authorization" => auth = value.trim().to_owned(),
                    "content-length" => length = value.trim().parse().unwrap(),
                    _ => {}
                }
            }
            let mut body = vec![0; length];
            reader.read_exact(&mut body).unwrap();
            write!(
                socket,
                "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{answer}",
                answer.len()
            )
            .unwrap();
            Seen {
                method,
                path,
                auth,
                body,
            }
        });
        (relay, thread)
    }

    /// Every call is a POST to its route, NIP-98 signed over the URL the relay checks with the
    /// exact body's hash; the relay's secret leaves the body and comes back as a [`Secret`].
    #[test]
    fn set_signs_the_exact_body_and_takes_the_secret_out_of_the_reply() {
        let keys = Keys::generate();
        let (relay, server) = serve(
            "200 OK",
            r#"{"url":"https://hook.example/x","events":["team.message"],"enabled":true,"created":true,"secret_changed":true,"secret":"mpwh_0000000000000000000000000000000000000000000000000000000000000000"}"#,
        );
        let client = WebhookClient::new(&relay, keys.clone()).unwrap();
        let events = vec!["team.message".to_owned()];
        let reply = client
            .set(" https://hook.example/x ", Some(&events), None)
            .unwrap();
        let seen = server.join().unwrap();
        assert_eq!(
            (seen.method.as_str(), seen.path.as_str()),
            ("POST", PATH_SET)
        );
        let sent: Value = serde_json::from_slice(&seen.body).unwrap();
        assert_eq!(
            sent,
            json!({"url": "https://hook.example/x", "events": ["team.message"]})
        );
        let url = client.url(PATH_SET);
        assert_eq!(
            url,
            format!("{}{PATH_SET}", relay.replace("ws://", "http://"))
        );
        let signer = verify_auth_header(
            &seen.auth,
            &Url::parse(&url).unwrap(),
            HttpMethod::POST,
            Timestamp::now(),
            Some(&seen.body),
        )
        .expect("nostr's NIP-98 verifier accepts it");
        assert_eq!(signer, keys.public_key());
        assert!(reply.body.get("secret").is_none(), "{}", reply.body);
        assert_eq!(reply.body["created"], true);
        assert!(reply.secret.unwrap().expose().starts_with("mpwh_"));
    }

    #[test]
    fn a_supplied_secret_and_grace_go_in_the_body_and_the_relay_error_is_kept() {
        let (relay, server) = serve(
            "404 Not Found",
            r#"{"error":"no webhook is registered for this key"}"#,
        );
        let client = WebhookClient::new(&relay, Keys::generate()).unwrap();
        let secret = Secret::new(SECRET.to_owned()).unwrap();
        let error = client.rotate(Some(&secret), Some(0)).unwrap_err();
        let seen = server.join().unwrap();
        assert_eq!(seen.path, PATH_ROTATE);
        let sent: Value = serde_json::from_slice(&seen.body).unwrap();
        assert_eq!(sent, json!({"secret": SECRET, "grace_secs": 0}));
        assert_eq!(
            error,
            WebhookError::Api {
                status: 404,
                message: "no webhook is registered for this key".to_owned()
            }
        );
        assert!(!error.to_string().contains(SECRET));
        assert!(
            client.rotate(None, Some(MAX_GRACE_SECS + 1)).is_err(),
            "refused before sending"
        );
    }

    #[test]
    fn membership_refusals_say_what_the_key_needs_and_non_json_is_a_bad_response() {
        let (relay, server) = serve("403 Forbidden", r#"{"error":"relay membership required"}"#);
        let error = WebhookClient::new(&relay, Keys::generate())
            .unwrap()
            .show()
            .unwrap_err();
        server.join().unwrap();
        assert!(
            error.to_string().contains("maxplayer account link"),
            "{error}"
        );
        let (relay, server) = serve("502 Bad Gateway", "<html>bad gateway</html>");
        let error = WebhookClient::new(&relay, Keys::generate())
            .unwrap()
            .delete()
            .unwrap_err();
        server.join().unwrap();
        assert!(
            matches!(error, WebhookError::BadResponse { status: 502, .. }),
            "{error:?}"
        );
        assert!(
            !error.to_string().contains("bad gateway"),
            "the body is never echoed"
        );
    }

    /// A redirect is not followed: the signed header must not travel to another URL.
    #[test]
    fn redirects_are_not_followed() {
        let (relay, server) = serve("307 Temporary Redirect", "");
        let error = WebhookClient::new(&relay, Keys::generate())
            .unwrap()
            .test()
            .unwrap_err();
        server.join().unwrap();
        assert!(
            matches!(error, WebhookError::BadResponse { status: 307, .. }),
            "{error:?}"
        );
    }

    #[test]
    fn relay_urls_map_to_https_and_plain_ws_only_on_loopback() {
        assert_eq!(
            http_base("wss://relay.maxplayer.ai/").unwrap(),
            "https://relay.maxplayer.ai"
        );
        assert_eq!(
            http_base("ws://127.0.0.1:7777").unwrap(),
            "http://127.0.0.1:7777"
        );
        assert!(http_base("ws://relay.example").is_err());
        assert!(http_base("https://relay.example").is_err());
        assert!(http_base("wss://relay.example/sub").is_err());
        assert!(http_base("wss://u:p@relay.example").is_err());
    }

    #[test]
    fn secrets_are_validated_and_never_shown_by_debug() {
        assert!(Secret::new("short".to_owned()).is_err());
        assert!(Secret::new(format!("{SECRET} x")).is_err());
        assert!(Secret::new("a".repeat(257)).is_err());
        let secret = Secret::new(SECRET.to_owned()).unwrap();
        assert_eq!(format!("{secret:?}"), "Secret(<redacted>)");
        let reply = Reply {
            body: json!({}),
            secret: Some(secret),
        };
        assert!(!format!("{reply:?}").contains(SECRET));
    }

    #[test]
    fn secret_files_are_read_without_one_trailing_newline_and_written_private() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("in.secret");
        fs::write(&path, format!("{SECRET}\n")).unwrap();
        assert_eq!(read_secret_file(&path).unwrap().expose(), SECRET);
        fs::write(&path, format!("{SECRET}\r\n")).unwrap();
        assert_eq!(read_secret_file(&path).unwrap().expose(), SECRET);
        fs::write(&path, format!("{SECRET}\n\n")).unwrap();
        let error = read_secret_file(&path).unwrap_err().to_string();
        assert!(
            error.contains("printable ASCII") && !error.contains(SECRET),
            "{error}"
        );
        assert!(
            read_secret_file(dir.path()).is_err(),
            "a directory is not a secret file"
        );

        let out = dir.path().join("webhook.secret");
        fs::write(&out, "old").unwrap();
        fs::set_permissions(&out, fs::Permissions::from_mode(0o644)).unwrap();
        write_secret_file(&out, &Secret::new(SECRET.to_owned()).unwrap()).unwrap();
        assert_eq!(fs::read_to_string(&out).unwrap(), SECRET);
        assert_eq!(
            fs::metadata(&out).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(
            fs::read_dir(dir.path()).unwrap().count(),
            2,
            "no temporary file left behind"
        );
        assert!(write_secret_file(dir.path(), &Secret::new(SECRET.to_owned()).unwrap()).is_err());
        let missing = dir.path().join("missing/x");
        assert!(write_secret_file(&missing, &Secret::new(SECRET.to_owned()).unwrap()).is_err());
    }

    #[test]
    fn env_secrets_name_the_variable_not_the_value() {
        let name = "MAXPLAYER_WEBHOOK_TEST_SECRET_UNSET_7f3a";
        let error = secret_from_env(name).unwrap_err().to_string();
        assert!(error.contains(name), "{error}");
    }

    #[test]
    fn grace_and_events_parse() {
        assert_eq!(parse_grace("0").unwrap(), 0);
        assert_eq!(parse_grace("90").unwrap(), 90);
        assert_eq!(parse_grace("90s").unwrap(), 90);
        assert_eq!(parse_grace("15m").unwrap(), 900);
        assert_eq!(parse_grace("24h").unwrap(), 86_400);
        for bad in ["", "25h", "-1", "1d", "m", "1.5h"] {
            assert!(parse_grace(bad).is_err(), "{bad}");
        }
        assert_eq!(
            parse_events("team.message, team.member_joined,team.message".split(',')).unwrap(),
            ["team.message", "team.member_joined"]
        );
        assert!(parse_events(["team.typing"]).is_err());
        assert!(parse_events([" ", ""]).is_err());
    }
}
