//! Client for the relay's outgoing-webhook registration (`docs/specs/outgoing-webhooks.md` §5):
//! `maxplayer webhook set|show|list|test|rotate-secret|delete` and the `webhook_*` MCP tools.
//!
//! A key can have up to five named webhooks, each optionally limited to some teams
//! (`docs/specs/webhooks-named-and-team-filter.md`). `name` and `teams` go in a body only when the
//! caller chose them, so a request without them is the v1 body and acts on the `default` webhook;
//! an older relay's refusal of the new fields is turned into a plain sentence ([`explain_old_relay`]).
//!
//! The relay serves six JSON `POST` routes under `/api/maxplayer/webhook/`. Each request is
//! NIP-98 signed by the home key over the relay's public HTTPS URL, with a `payload` tag (SHA-256
//! of the exact body) and a random `nonce`, exactly as [`crate::registration::authorization`]
//! signs registration requests. Only a relay member can call them; an agent only ever reads or
//! changes its own registration.
//!
//! Presets: `generic` (the default, the v1 signed ping) or `claude-routine`, which has the relay
//! fire a Claude Code cloud scheduled task's API trigger with that task's bearer token
//! (`docs/specs/webhook-presets.md`). A [`Token`] is handled like a secret: read from a file
//! ([`read_token_file`]) or a named variable ([`token_from_env`]), never printed, never returned.
//! The preset and token fields are sent only when the caller chose them, so a `generic` request
//! is byte-for-byte the v1 body and keeps working against relays that refuse unknown fields.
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
pub const PATH_LIST: &str = "/api/maxplayer/webhook/list";

/// The webhook a request without a name acts on (the v1 registration).
pub const DEFAULT_NAME: &str = "default";
/// `--team '*'` / `--events '*'`: every team / every event.
pub const WILDCARD: &str = "*";
/// Webhooks per key, as the relay limits them.
pub const MAX_WEBHOOKS: usize = 5;
/// Teams one webhook can be limited to, as the relay limits them.
pub const MAX_TEAMS: usize = 50;

/// Events an agent can subscribe to, in the relay's order. A registration that names none gets
/// the team events; the `job.*` events (for the jobs this key posted) are opt-in.
pub const EVENTS: &[&str] = &[
    "team.message",
    "team.member_joined",
    "job.delivered",
    "job.failed",
    "job.settled",
];
/// Where a relay-generated secret goes when the caller names no file: `<home>/webhook.secret`
/// for `default`, `<home>/webhook-<name>.secret` for a named webhook ([`secret_file_name`]).
pub const DEFAULT_SECRET_FILE: &str = "webhook.secret";

/// The relay's rule for a webhook name: 1-32 of `a-z`, `0-9`, `_`, `-`, starting with a letter or
/// digit.
pub fn validate_name(name: &str) -> Result<(), WebhookError> {
    let ok = (1..=32).contains(&name.len())
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-')
        && name
            .bytes()
            .next()
            .is_some_and(|b| b.is_ascii_lowercase() || b.is_ascii_digit());
    if ok {
        Ok(())
    } else {
        Err(WebhookError::Input(format!(
            "webhook name {name:?}: use 1-32 characters of a-z, 0-9, _ and -, starting with a \
             letter or digit"
        )))
    }
}

/// The file a relay-generated secret for webhook `name` goes in, inside the home.
pub fn secret_file_name(name: &str) -> String {
    if name == DEFAULT_NAME {
        DEFAULT_SECRET_FILE.to_owned()
    } else {
        format!("webhook-{name}.secret")
    }
}

/// Whether `file_name` is one a relay-generated secret may be stored under in the home:
/// `webhook.secret` or `webhook-<valid name>.secret`.
pub fn is_secret_file_name(file_name: &str) -> bool {
    file_name == DEFAULT_SECRET_FILE
        || file_name
            .strip_prefix("webhook-")
            .and_then(|rest| rest.strip_suffix(".secret"))
            .is_some_and(|name| name != DEFAULT_NAME && validate_name(name).is_ok())
}

/// A `set`'s team filter when one is given (none keeps the stored filter).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Teams {
    /// Every team the key is in, including ones joined later (`["*"]`).
    All,
    /// Only these teams (channel ids).
    Only(Vec<String>),
}

impl Teams {
    fn wire(&self) -> Value {
        match self {
            Self::All => json!([WILDCARD]),
            Self::Only(ids) => json!(ids),
        }
    }
}

/// What a `set` sends. A field left `None` is not sent: on an update the relay keeps the stored
/// value, on a create it takes its default (`url` is required to create).
#[derive(Debug, Default, Clone, Copy)]
pub struct SetArgs<'a> {
    pub name: Option<&'a str>,
    pub url: Option<&'a str>,
    pub events: Option<&'a [String]>,
    pub teams: Option<&'a Teams>,
    pub secret: Option<&'a Secret>,
    pub preset: Option<&'a str>,
    pub token: Option<&'a Token>,
    /// The extra request header; `Keep` sends no header fields.
    pub header: HeaderChange<'a>,
}

/// Turn an older relay's refusal of a newer request into a sentence saying what it lacks.
/// Anything else is returned as it is.
pub fn explain_old_relay(error: WebhookError) -> WebhookError {
    let WebhookError::Api { status: 400, message } = &error else {
        return error;
    };
    let unsupported = if message.contains("missing field `url`") {
        "this relay needs --url on every set; partial updates need a newer relay"
    } else if message.contains("unknown field `name`") || message.contains("unknown field `teams`")
    {
        "this relay does not support named or team-filtered webhooks yet"
    } else if message.contains("unknown event \"*\"") {
        "this relay does not support --events '*'; name the events (--events \
         team.message,team.member_joined)"
    } else if message.contains("unknown event \"job.") {
        "this relay does not support job events on webhooks yet"
    } else {
        return error;
    };
    WebhookError::Unsupported(unsupported.to_owned())
}
/// Accepted secret lengths, as the relay checks them.
pub const MIN_SECRET_LEN: usize = 32;
pub const MAX_SECRET_LEN: usize = 256;
/// Longest rotation grace the relay accepts (24 h); its default is 15 minutes.
pub const MAX_GRACE_SECS: u64 = 86_400;
/// A secret file larger than this is not a secret file.
const MAX_SECRET_FILE_BYTES: u64 = 4096;
/// Every relay answer is a small JSON object; anything longer is not the relay.
const MAX_RESPONSE_BYTES: u64 = 64 * 1024;
/// The variable `--secret-env` is meant for. It is reserved in the home's `MAXPLAYER_*` config
/// layer, so exporting it does not make every `maxplayer` command refuse an unknown config field.
pub const SECRET_ENV: &str = "MAXPLAYER_WEBHOOK_SECRET";
/// The variable `--token-env` is meant for, reserved like [`SECRET_ENV`].
pub const TOKEN_ENV: &str = "MAXPLAYER_WEBHOOK_TOKEN";
/// The variable `--header-env` is meant for, reserved like [`SECRET_ENV`].
pub const HEADER_ENV: &str = "MAXPLAYER_WEBHOOK_HEADER";
/// Longest custom header name and value, as the relay checks them.
pub const MAX_HEADER_NAME_LEN: usize = 64;
pub const MAX_HEADER_VALUE_LEN: usize = 4096;
/// The v1 preset: a signed ping to any https URL.
pub const PRESET_GENERIC: &str = "generic";
/// Fire a Claude Code cloud scheduled task's API trigger.
pub const PRESET_CLAUDE_ROUTINE: &str = "claude-routine";
/// Every preset, in help order.
pub const PRESETS: &[&str] = &[PRESET_GENERIC, PRESET_CLAUDE_ROUTINE];
/// Accepted token lengths and prefix, as the relay checks them.
pub const MIN_TOKEN_LEN: usize = 16;
pub const MAX_TOKEN_LEN: usize = 1024;
pub const TOKEN_PREFIX: &str = "sk-ant-";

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

/// A `claude-routine` bearer token (the task's API trigger token). `Debug` never shows it; read it
/// with [`Token::expose`].
#[derive(Clone, PartialEq, Eq)]
pub struct Token(String);

impl Token {
    /// Validate a token: 16 to 1024 printable ASCII characters, no whitespace, `sk-ant-…`.
    pub fn new(value: String) -> Result<Self, WebhookError> {
        validate_token(&value).map_err(|why| WebhookError::Input(why.to_owned()))?;
        Ok(Self(value))
    }
    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Debug for Token {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Token(<redacted>)")
    }
}

/// A webhook's extra request header (`docs/specs/webhook-custom-header.md`), sent by the relay
/// with every delivery. The name is not secret; the value is a credential: `Debug` never shows
/// it, and errors never contain it. Read it with [`Header::value`].
#[derive(Clone, PartialEq, Eq)]
pub struct Header {
    name: String,
    value: String,
}

impl Header {
    /// Parse one `Name: value` line (curl style): the name is what comes before the first `:`,
    /// the value the rest with surrounding spaces and tabs trimmed. Checks the shape the relay
    /// accepts; which names are reserved is the relay's call (it depends on the preset).
    pub fn parse(line: &str) -> Result<Self, WebhookError> {
        let bad = |why: &str| WebhookError::Input(why.to_owned());
        let Some((name, value)) = line.split_once(':') else {
            return Err(bad(
                "a custom header is one line `Name: value` (no `:` found)",
            ));
        };
        let name = name.trim_matches([' ', '\t']);
        let tchar = |b: u8| b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&b);
        if name.is_empty() || name.len() > MAX_HEADER_NAME_LEN || !name.bytes().all(tchar) {
            return Err(bad(
                "a custom header name is 1-64 characters of an HTTP header name (letters, digits \
                 and !#$%&'*+-.^_`|~), before the `:`",
            ));
        }
        let value = value.trim_matches([' ', '\t']);
        if value.is_empty()
            || value.len() > MAX_HEADER_VALUE_LEN
            || !value
                .bytes()
                .all(|b| b == b'\t' || (0x20..0x7f).contains(&b))
        {
            return Err(bad(
                "a custom header value is 1-4096 printable ASCII characters on one line, after \
                 the `:`",
            ));
        }
        Ok(Self {
            name: name.to_owned(),
            value: value.to_owned(),
        })
    }
    pub fn name(&self) -> &str {
        &self.name
    }
    pub fn value(&self) -> &str {
        &self.value
    }
}

impl std::fmt::Debug for Header {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Header({}: <redacted>)", self.name)
    }
}

/// What a `set` does to the stored custom header.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum HeaderChange<'a> {
    /// Send no header fields: the relay keeps the stored header (v1 body).
    #[default]
    Keep,
    /// Store this header.
    Set(&'a Header),
    /// Drop the stored header.
    Clear,
}

/// Read a custom header line from `path`, with the same file rules as [`read_secret_file`].
pub fn read_header_file(path: &Path) -> Result<Header, WebhookError> {
    let raw = read_credential_file(path, "header")?;
    Header::parse(&raw).map_err(|e| WebhookError::Input(format!("{e} (in {})", path.display())))
}

/// Read a custom header line from the environment variable `name`.
pub fn header_from_env(name: &str) -> Result<Header, WebhookError> {
    let value = std::env::var(name).map_err(|_| {
        WebhookError::Input(format!(
            "the environment variable {name} is not set (or not UTF-8)"
        ))
    })?;
    Header::parse(&value).map_err(|e| WebhookError::Input(format!("{e} (in ${name})")))
}

/// The relay's rule for a `claude-routine` token. The error never contains the token.
pub fn validate_token(token: &str) -> Result<(), &'static str> {
    if !(MIN_TOKEN_LEN..=MAX_TOKEN_LEN).contains(&token.len())
        || !token.bytes().all(|b| b.is_ascii_graphic())
    {
        return Err(
            "a claude-routine token must be 16 to 1024 printable characters with no spaces",
        );
    }
    if !token.starts_with(TOKEN_PREFIX) {
        return Err(
            "a claude-routine token is the task's API trigger token, which starts with sk-ant-",
        );
    }
    Ok(())
}

/// Read a token from `path`, with the same file rules as [`read_secret_file`].
pub fn read_token_file(path: &Path) -> Result<Token, WebhookError> {
    let raw = read_credential_file(path, "token")?;
    Token::new(raw).map_err(|e| WebhookError::Input(format!("{e} (in {})", path.display())))
}

/// Read a token from the environment variable `name`.
pub fn token_from_env(name: &str) -> Result<Token, WebhookError> {
    let value = std::env::var(name).map_err(|_| {
        WebhookError::Input(format!(
            "the environment variable {name} is not set (or not UTF-8)"
        ))
    })?;
    Token::new(value).map_err(|e| WebhookError::Input(format!("{e} (in ${name})")))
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
    let value = read_credential_file(path, "secret")?;
    Secret::new(value).map_err(|e| WebhookError::Input(format!("{e} (in {})", path.display())))
}

/// The whole of a small regular file, minus one trailing newline. `what` names it in errors.
fn read_credential_file(path: &Path, what: &str) -> Result<String, WebhookError> {
    let shown = path.display();
    let unreadable = |e: std::io::Error| {
        WebhookError::Input(format!("cannot read the {what} file {shown}: {e}"))
    };
    // Non-blocking open: a FIFO or a terminal would otherwise block `open` until a writer
    // appears, hanging the CLI or an MCP blocking thread before the regular-file check below.
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_NOCTTY)
        .open(path)
        .map_err(unreadable)?;
    let meta = file.metadata().map_err(unreadable)?;
    if !meta.is_file() {
        return Err(WebhookError::Input(format!(
            "the {what} file {shown} is not a regular file"
        )));
    }
    if meta.len() > MAX_SECRET_FILE_BYTES {
        return Err(WebhookError::Input(format!(
            "the {what} file {shown} is larger than {MAX_SECRET_FILE_BYTES} bytes"
        )));
    }
    let mut raw = String::new();
    std::io::Read::read_to_string(
        &mut std::io::Read::take(file, MAX_SECRET_FILE_BYTES),
        &mut raw,
    )
    .map_err(unreadable)?;
    Ok(raw
        .strip_suffix("\r\n")
        .or_else(|| raw.strip_suffix('\n'))
        .unwrap_or(&raw)
        .to_owned())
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

/// The directory a secret file goes in and its file name; `None` for a path with no file name
/// (empty, `/`, ending in `..`).
fn split_secret_path(path: &Path) -> Option<(PathBuf, &std::ffi::OsStr)> {
    let name = path.file_name()?;
    let parent = match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p.to_path_buf(),
        _ => PathBuf::from("."),
    };
    Some((parent, name))
}

/// A new, empty mode-0600 temporary file next to `name` in `parent`.
fn create_temp(parent: &Path, name: &std::ffi::OsStr) -> std::io::Result<(fs::File, PathBuf)> {
    let mut suffix = [0u8; 8];
    getrandom::fill(&mut suffix)
        .map_err(|e| std::io::Error::other(format!("no randomness for a file name: {e}")))?;
    let tmp = parent.join(format!(
        ".{}.{}.tmp",
        name.to_string_lossy(),
        hex::encode(suffix)
    ));
    let file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&tmp)?;
    Ok((file, tmp))
}

fn not_a_file_path() -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::InvalidInput, "not a file path")
}

/// Check, before the relay is asked, that [`write_secret_file`] can store a secret at `path`: a
/// relay-generated secret is shown once, so a write that fails afterwards loses it. Refuses a path
/// with no file name, a directory, a special file, an existing file that does not hold a webhook
/// secret (it would be replaced), and a directory this process cannot create files in (probed by
/// creating and removing a temporary file there). The error names no secret.
pub fn check_secret_target(path: &Path) -> Result<(), String> {
    let (parent, _) = split_secret_path(path).ok_or_else(|| "is not a file path".to_owned())?;
    if path.is_dir() {
        return Err("is a directory".to_owned());
    }
    match fs::symlink_metadata(path) {
        // A symlink is replaced, never written through; its target is left alone.
        Ok(meta) if meta.file_type().is_symlink() => {}
        Ok(meta) if !meta.is_file() => return Err("is not a regular file".to_owned()),
        Ok(_) if read_secret_file(path).is_err() => {
            return Err(
                "already exists and does not hold a webhook secret, so it is not replaced; \
                 move it away or choose another path"
                    .to_owned(),
            );
        }
        _ => {}
    }
    if !parent.is_dir() {
        return Err(format!("the directory {} does not exist", parent.display()));
    }
    let name = path
        .file_name()
        .ok_or_else(|| "is not a file path".to_owned())?;
    let (file, tmp) = create_temp(&parent, name)
        .map_err(|e| format!("cannot create a file in {}: {e}", parent.display()))?;
    drop(file);
    let _ = fs::remove_file(&tmp);
    Ok(())
}

/// Store `secret` at `path` with mode 0600, replacing any file there in one step (a temporary file
/// next to it, then a rename, then a sync of the directory), so a reader never sees a half-written
/// secret and a crash does not undo the rename. The parent directory must exist. Nothing is printed.
pub fn write_secret_file(path: &Path, secret: &Secret) -> std::io::Result<()> {
    let (parent, name) = split_secret_path(path).ok_or_else(not_a_file_path)?;
    if fs::metadata(path).is_ok_and(|m| m.is_dir()) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "the secret file path is a directory",
        ));
    }
    let (mut file, tmp) = create_temp(&parent, name)?;
    let written = (|| {
        file.write_all(secret.expose().as_bytes())?;
        file.sync_all()?;
        fs::rename(&tmp, path)
    })();
    if written.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    written?;
    fs::File::open(&parent)?.sync_all()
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

/// `--events a,b` (or a list): known names only, no duplicates, at least one. `*` alone is every
/// event and is sent as `["*"]` for the relay to expand; `*` with a name is refused.
pub fn parse_events<'a>(
    names: impl IntoIterator<Item = &'a str>,
) -> Result<Vec<String>, WebhookError> {
    let names: Vec<&str> = names
        .into_iter()
        .map(str::trim)
        .filter(|n| !n.is_empty())
        .collect();
    if names.contains(&WILDCARD) {
        return if names.iter().all(|n| *n == WILDCARD) {
            Ok(vec![WILDCARD.to_owned()])
        } else {
            Err(WebhookError::Input(
                "--events '*' means every event and cannot be combined with event names"
                    .to_owned(),
            ))
        };
    }
    let mut out: Vec<String> = Vec::new();
    for name in names {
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
    /// The relay is older than the request: it refused a field or value it does not know.
    /// Nothing was written.
    Unsupported(String),
}

impl std::fmt::Display for WebhookError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            // Only a membership refusal gets the link hint: a ban, a NIP-98 signature or clock
            // failure (401) or an owner mismatch is not fixed by linking.
            Self::Api { status, message } => f.write_str(&crate::relay_refusal::with_hint(
                format!("the relay refused the request (HTTP {status}): {message}"),
            )),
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
            Self::Unsupported(message) => f.write_str(message),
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
///
/// The host is normalised the way the relay names itself when it checks the signed URL
/// (lowercase, no trailing dot), so `WSS://Relay.Example.` signs for `https://relay.example`.
pub fn http_base(relay_url: &str) -> Result<String, WebhookError> {
    let relay = relay_url.trim().trim_end_matches('/');
    let bad = |why: &str| WebhookError::Input(format!("relay URL {relay:?} is not usable: {why}"));
    let scheme_end = relay.find("://").unwrap_or(0);
    let (scheme, rest) = match relay[..scheme_end].to_ascii_lowercase().as_str() {
        "wss" => ("https", &relay[scheme_end + 3..]),
        "ws" => ("http", &relay[scheme_end + 3..]),
        _ => return Err(bad("expected wss://…")),
    };
    let parsed = Url::parse(&format!("{scheme}://{rest}")).map_err(|_| bad("not a URL"))?;
    let host = parsed.host_str().unwrap_or_default().trim_end_matches('.');
    if host.is_empty()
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
    let base = match parsed.port() {
        Some(port) => format!("{scheme}://{host}:{port}"),
        None => format!("{scheme}://{host}"),
    };
    if scheme == "http" && !crate::registration::is_loopback_host(&base) {
        return Err(bad("ws:// is only allowed for localhost or a loopback IP"));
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

    /// Register or update this key's webhook. `events: None` sends no events: a new
    /// registration gets the relay's default (all; `team.message` for `claude-routine`) and an
    /// update keeps the stored events (a relay from before the presets resets them to all);
    /// `secret: None` lets the relay generate one when this call creates the registration, and
    /// keeps the stored one on an update.
    pub fn set(
        &self,
        url: &str,
        events: Option<&[String]>,
        secret: Option<&Secret>,
    ) -> Result<Reply, WebhookError> {
        self.set_with_preset(url, events, secret, None, None)
    }

    /// [`Self::set`] with a preset. `preset` and `token` go in the body only when given, so
    /// `(None, None)` sends exactly the v1 body. `preset: None` keeps the stored preset on a new
    /// relay; `token: None` keeps a stored `claude-routine` token.
    pub fn set_with_preset(
        &self,
        url: &str,
        events: Option<&[String]>,
        secret: Option<&Secret>,
        preset: Option<&str>,
        token: Option<&Token>,
    ) -> Result<Reply, WebhookError> {
        self.set_named(&SetArgs {
            url: Some(url),
            events,
            secret,
            preset,
            token,
            ..SetArgs::default()
        })
    }

    /// [`Self::set_with_preset`] with the custom header. [`HeaderChange::Keep`] sends no header
    /// fields, so the body is the same as without this; `Set` sends `header_name` and
    /// `header_value`, `Clear` sends `clear_header: true`.
    pub fn set_with_header(
        &self,
        url: &str,
        events: Option<&[String]>,
        secret: Option<&Secret>,
        preset: Option<&str>,
        token: Option<&Token>,
        header: HeaderChange<'_>,
    ) -> Result<Reply, WebhookError> {
        self.set_named(&SetArgs {
            url: Some(url),
            events,
            secret,
            preset,
            token,
            header,
            ..SetArgs::default()
        })
    }

    /// Create the webhook `args.name` (`default` when `None`) or change the fields given. Only the
    /// fields set in `args` are sent, so with just `url` (and maybe events, secret, preset, token)
    /// this is the v1 body.
    pub fn set_named(&self, args: &SetArgs<'_>) -> Result<Reply, WebhookError> {
        let mut body = json!({});
        if let Some(name) = args.name {
            validate_name(name)?;
            body["name"] = json!(name);
        }
        if let Some(url) = args.url {
            body["url"] = json!(url.trim());
        }
        if let Some(teams) = args.teams {
            if let Teams::Only(ids) = teams {
                if ids.is_empty() || ids.len() > MAX_TEAMS {
                    return Err(WebhookError::Input(format!(
                        "a webhook is limited to 1 to {MAX_TEAMS} teams, or '*' for every team"
                    )));
                }
            }
            body["teams"] = teams.wire();
        }
        if let Some(events) = args.events {
            body["events"] = json!(events);
        }
        if let Some(secret) = args.secret {
            body["secret"] = json!(secret.expose());
        }
        if let Some(preset) = args.preset {
            body["preset"] = json!(preset);
        }
        if let Some(token) = args.token {
            body["token"] = json!(token.expose());
        }
        match args.header {
            HeaderChange::Keep => {}
            HeaderChange::Set(header) => {
                body["header_name"] = json!(header.name());
                body["header_value"] = json!(header.value());
            }
            HeaderChange::Clear => body["clear_header"] = json!(true),
        }
        self.post(PATH_SET, &body).map_err(explain_old_relay)
    }

    pub fn show(&self) -> Result<Reply, WebhookError> {
        self.show_named(None)
    }

    /// One webhook (`default` when `None`; then also the names of the key's others).
    pub fn show_named(&self, name: Option<&str>) -> Result<Reply, WebhookError> {
        self.post_named(PATH_SHOW, name, json!({}))
    }

    /// Every webhook of this key: `{"webhooks": [...]}`. A relay without the `list` route (any
    /// 404) is asked for `show` instead, and the answer gets `"single": true`: such a relay has at
    /// most the `default` webhook.
    pub fn list(&self) -> Result<Reply, WebhookError> {
        match self.post(PATH_LIST, &json!({})) {
            Err(WebhookError::Api { status: 404, .. })
            | Err(WebhookError::BadResponse { status: 404, .. }) => {
                let shown = self.show()?;
                let webhooks = if shown.body["registered"] == true {
                    vec![shown.body]
                } else {
                    Vec::new()
                };
                Ok(Reply {
                    body: json!({ "webhooks": webhooks, "single": true }),
                    secret: None,
                })
            }
            other => other,
        }
    }

    /// The relay sends one signed `webhook.test` now and reports the receiver's answer.
    pub fn test(&self) -> Result<Reply, WebhookError> {
        self.test_named(None)
    }

    /// [`Self::test`] for webhook `name` (`default` when `None`).
    pub fn test_named(&self, name: Option<&str>) -> Result<Reply, WebhookError> {
        self.post_named(PATH_TEST, name, json!({}))
    }

    /// Replace the secret: `secret: None` lets the relay generate one (returned once). The old
    /// one keeps signing for `grace_secs` (`None`: the relay's 15 minutes; `Some(0)`: none).
    pub fn rotate(
        &self,
        secret: Option<&Secret>,
        grace_secs: Option<u64>,
    ) -> Result<Reply, WebhookError> {
        self.rotate_named(None, secret, grace_secs)
    }

    /// [`Self::rotate`] for webhook `name` (`default` when `None`).
    pub fn rotate_named(
        &self,
        name: Option<&str>,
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
        self.post_named(PATH_ROTATE, name, body)
    }

    /// Remove the `default` webhook (a named one only with [`Self::delete_named`]).
    pub fn delete(&self) -> Result<Reply, WebhookError> {
        self.delete_named(None)
    }

    /// Remove webhook `name` (`default` when `None`) and its queued pings.
    pub fn delete_named(&self, name: Option<&str>) -> Result<Reply, WebhookError> {
        self.post_named(PATH_DELETE, name, json!({}))
    }

    /// `body` with `name` added when one is given.
    fn post_named(
        &self,
        path: &str,
        name: Option<&str>,
        mut body: Value,
    ) -> Result<Reply, WebhookError> {
        if let Some(name) = name {
            validate_name(name)?;
            body["name"] = json!(name);
        }
        self.post(path, &body).map_err(explain_old_relay)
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
        // Bounded: a proxy or a wrong --relay must not stream an unbounded body into memory.
        let mut raw = Vec::new();
        std::io::Read::read_to_end(
            &mut std::io::Read::take(response, MAX_RESPONSE_BYTES + 1),
            &mut raw,
        )
        .map_err(|error| WebhookError::Network {
            url: url.clone(),
            detail: if error.kind() == std::io::ErrorKind::TimedOut {
                "timed out".to_owned()
            } else {
                error.to_string()
            },
        })?;
        if raw.len() as u64 > MAX_RESPONSE_BYTES {
            return Err(WebhookError::BadResponse {
                url,
                status: status.as_u16(),
            });
        }
        let parsed: Option<Value> = serde_json::from_slice(&raw).ok();
        if !status.is_success() {
            // The relay's API refusals are `{error}` or `{error, message}` (membership: a code
            // plus a sentence); the sentence is the readable one.
            let field = |key: &str| {
                parsed
                    .as_ref()
                    .and_then(|v| v.get(key))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
            };
            return match field("message").or_else(|| field("error")) {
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
        // The relay never returns a token; should anything claim to, it is dropped unread.
        if let Some(map) = body.as_object_mut() {
            map.remove("token");
        }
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
        serve_with(status, "", answer.to_owned())
    }

    /// [`serve`] with extra response header lines (each ending in `\r\n`) and any body.
    fn serve_with(
        status: &'static str,
        headers: &'static str,
        answer: String,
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
                "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n{headers}Connection: close\r\n\r\n",
                answer.len()
            )
            .unwrap();
            // The client may stop reading early (an oversized body); that is not a server failure.
            let _ = socket.write_all(answer.as_bytes());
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

    /// A membership refusal points at `maxplayer account link` and shows the relay's sentence; a
    /// ban or a NIP-98 failure is reported as it is, without the link hint.
    #[test]
    fn membership_refusals_say_what_the_key_needs_and_non_json_is_a_bad_response() {
        let refused = |status: &'static str, answer: &'static str| {
            let (relay, server) = serve(status, answer);
            let error = WebhookClient::new(&relay, Keys::generate())
                .unwrap()
                .show()
                .unwrap_err();
            server.join().unwrap();
            error.to_string()
        };
        let error = refused(
            "403 Forbidden",
            r#"{"error":"relay_membership_required","message":"You must be a relay member to access this relay"}"#,
        );
        assert!(
            error.contains("maxplayer account link")
                && error.contains("You must be a relay member"),
            "{error}"
        );
        let error = refused("403 Forbidden", r#"{"error":"relay membership required"}"#);
        assert!(error.contains("maxplayer account link"), "{error}");
        let error = refused(
            "403 Forbidden",
            r#"{"error":"blocked: you are banned from this community"}"#,
        );
        assert!(
            error.contains("HTTP 403")
                && error.contains("banned")
                && !error.contains("account link"),
            "{error}"
        );
        let error = refused(
            "401 Unauthorized",
            r#"{"error":"invalid NIP-98 event: timestamp out of range"}"#,
        );
        assert!(
            error.contains("HTTP 401") && !error.contains("account link"),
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

    /// A redirect is not followed: the signed header must not travel to another URL. The redirect
    /// names a second listener, which must never be contacted.
    #[test]
    fn redirects_are_not_followed() {
        let elsewhere = TcpListener::bind("127.0.0.1:0").unwrap();
        let location: &'static str = Box::leak(
            format!(
                "Location: http://{}/stolen\r\n",
                elsewhere.local_addr().unwrap()
            )
            .into_boxed_str(),
        );
        let (relay, server) = serve_with("307 Temporary Redirect", location, String::new());
        let result = WebhookClient::with_timeout(&relay, Keys::generate(), Duration::from_secs(3))
            .unwrap()
            .test();
        server.join().unwrap();
        elsewhere.set_nonblocking(true).unwrap();
        assert!(
            elsewhere.accept().is_err(),
            "the redirect target was contacted"
        );
        assert!(
            matches!(result, Err(WebhookError::BadResponse { status: 307, .. })),
            "{result:?}"
        );
    }

    /// The body is read up to a bound: anything longer is not the relay.
    #[test]
    fn an_oversized_answer_is_a_bad_response() {
        let huge = format!(
            "{{\"pad\":\"{}\"}}",
            "x".repeat(MAX_RESPONSE_BYTES as usize)
        );
        let (relay, server) = serve_with("200 OK", "", huge);
        let error = WebhookClient::new(&relay, Keys::generate())
            .unwrap()
            .show()
            .unwrap_err();
        server.join().unwrap();
        assert!(
            matches!(error, WebhookError::BadResponse { status: 200, .. }),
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
        assert_eq!(
            http_base("WSS://Relay.Maxplayer.AI./").unwrap(),
            "https://relay.maxplayer.ai",
            "named as the relay checks the signed URL"
        );
        assert_eq!(
            http_base("wss://relay.example:8443").unwrap(),
            "https://relay.example:8443"
        );
        assert!(http_base("relay.example").is_err());
        assert!(http_base("wss://.").is_err());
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

    /// A FIFO is refused at once instead of blocking `open` until a writer appears.
    #[test]
    fn a_fifo_is_not_a_secret_file_and_does_not_block() {
        let dir = tempfile::tempdir().unwrap();
        let fifo = dir.path().join("pipe");
        let c_path = std::ffi::CString::new(fifo.as_os_str().as_encoded_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(c_path.as_ptr(), 0o600) }, 0);
        let (done, wait) = std::sync::mpsc::channel();
        let reader = fifo.clone();
        std::thread::spawn(move || {
            let _ = done.send(read_secret_file(&reader).map(|_| ()));
        });
        let result = wait
            .recv_timeout(Duration::from_secs(5))
            .expect("read_secret_file blocked on a FIFO");
        let error = result.unwrap_err().to_string();
        assert!(error.contains("not a regular file"), "{error}");
        assert!(check_secret_target(&fifo).is_err());
    }

    /// Everything a write could trip on after the relay has generated a secret is refused first.
    #[test]
    fn secret_targets_are_checked_before_the_relay_is_asked() {
        let dir = tempfile::tempdir().unwrap();
        let fresh = dir.path().join("webhook.secret");
        assert_eq!(check_secret_target(&fresh), Ok(()));
        assert_eq!(
            fs::read_dir(dir.path()).unwrap().count(),
            0,
            "the probe leaves nothing behind"
        );
        for (path, expected) in [
            (PathBuf::new(), "not a file path"),
            (PathBuf::from("/"), "not a file path"),
            (dir.path().join(".."), "not a file path"),
            (dir.path().to_path_buf(), "is a directory"),
            (dir.path().join("no/such"), "does not exist"),
        ] {
            let error = check_secret_target(&path).unwrap_err();
            assert!(error.contains(expected), "{}: {error}", path.display());
        }
        // An existing secret may be replaced; any other file may not.
        fs::write(&fresh, format!("{SECRET}\n")).unwrap();
        assert_eq!(check_secret_target(&fresh), Ok(()));
        let config = dir.path().join("config.toml");
        fs::write(&config, "relay_url = \"wss://relay.example\"\n").unwrap();
        let error = check_secret_target(&config).unwrap_err();
        assert!(error.contains("not replaced"), "{error}");
        // A directory this process cannot create files in (root can, so it is not asserted there).
        let locked = dir.path().join("locked");
        fs::create_dir(&locked).unwrap();
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o500)).unwrap();
        if unsafe { libc::geteuid() } != 0 {
            let error = check_secret_target(&locked.join("webhook.secret")).unwrap_err();
            assert!(error.contains("cannot create a file"), "{error}");
        }
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o700)).unwrap();
    }

    const TOKEN: &str = "sk-ant-oat01-tokentokentoken-0123";

    /// A generic set sends exactly the v1 body; the preset fields appear only when chosen.
    #[test]
    fn preset_fields_are_sent_only_when_chosen() {
        let (relay, server) = serve(
            "200 OK",
            r#"{"url":"https://hook.example/x","events":["team.message"],"created":false}"#,
        );
        WebhookClient::new(&relay, Keys::generate())
            .unwrap()
            .set_with_preset("https://hook.example/x", None, None, None, None)
            .unwrap();
        let sent: Value = serde_json::from_slice(&server.join().unwrap().body).unwrap();
        assert_eq!(sent, json!({"url": "https://hook.example/x"}));

        let fire = "https://api.anthropic.com/v1/claude_code/routines/trig_1/fire";
        let (relay, server) = serve(
            "200 OK",
            r#"{"url":"x","preset":"claude-routine","token_set":true,"token":"sk-ant-echoed-by-a-bad-relay"}"#,
        );
        let token = Token::new(TOKEN.to_owned()).unwrap();
        let reply = WebhookClient::new(&relay, Keys::generate())
            .unwrap()
            .set_with_preset(fire, None, None, Some(PRESET_CLAUDE_ROUTINE), Some(&token))
            .unwrap();
        let sent: Value = serde_json::from_slice(&server.join().unwrap().body).unwrap();
        assert_eq!(
            sent,
            json!({"url": fire, "preset": "claude-routine", "token": TOKEN})
        );
        assert!(reply.body.get("token").is_none(), "{}", reply.body);
        assert!(!format!("{reply:?}").contains("sk-ant"));
    }

    #[test]
    fn header_fields_are_sent_only_when_asked() {
        let header = Header::parse("Authorization: Bearer key-123").unwrap();
        for (change, wanted) in [
            (HeaderChange::Keep, json!({"url": "https://hook.example/x"})),
            (
                HeaderChange::Set(&header),
                json!({"url": "https://hook.example/x", "header_name": "Authorization",
                    "header_value": "Bearer key-123"}),
            ),
            (
                HeaderChange::Clear,
                json!({"url": "https://hook.example/x", "clear_header": true}),
            ),
        ] {
            let (relay, server) = serve(
                "200 OK",
                r#"{"url":"https://hook.example/x","header_name":"Authorization"}"#,
            );
            WebhookClient::new(&relay, Keys::generate())
                .unwrap()
                .set_with_header("https://hook.example/x", None, None, None, None, change)
                .unwrap();
            let sent: Value = serde_json::from_slice(&server.join().unwrap().body).unwrap();
            assert_eq!(sent, wanted);
        }
    }

    #[test]
    fn header_lines_parse_like_curl_and_never_show_the_value() {
        let h = Header::parse("Authorization:   Bearer abc def\t").unwrap();
        assert_eq!((h.name(), h.value()), ("Authorization", "Bearer abc def"));
        let h = Header::parse("X-Api-Key:k:with:colons").unwrap();
        assert_eq!((h.name(), h.value()), ("X-Api-Key", "k:with:colons"));
        assert_eq!(
            format!("{:?}", Header::parse("X-Key: s3cret-value").unwrap()),
            "Header(X-Key: <redacted>)"
        );
        for bad in [
            "no colon s3cret-value",
            ": s3cret-value",
            "Bad Name: s3cret-value",
            "X-Key:",
            "X-Key:   ",
            "X-Key: s3cret-value\nX-Evil: 1",
            "X-Key: s3cret-val\u{e9}ue",
        ] {
            let error = Header::parse(bad).unwrap_err().to_string();
            assert!(!error.contains("s3cret"), "{error}");
        }
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hook.header");
        fs::write(&path, "Authorization: Bearer from-file\n").unwrap();
        let h = read_header_file(&path).unwrap();
        assert_eq!((h.name(), h.value()), ("Authorization", "Bearer from-file"));
        fs::write(&path, "Authorization Bearer s3cret-value\n").unwrap();
        let error = read_header_file(&path).unwrap_err().to_string();
        assert!(
            error.contains("hook.header") && !error.contains("s3cret"),
            "{error}"
        );
        let error = header_from_env("MAXPLAYER_WEBHOOK_TEST_HEADER_UNSET_4e2a")
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("MAXPLAYER_WEBHOOK_TEST_HEADER_UNSET_4e2a"),
            "{error}"
        );
    }

    #[test]
    fn tokens_are_validated_read_like_secrets_and_never_shown() {
        assert_eq!(
            format!("{:?}", Token::new(TOKEN.to_owned()).unwrap()),
            "Token(<redacted>)"
        );
        for bad in [
            "sk-ant-short",
            "mpwh_0123456789abcdef0123456789abcdef",
            "sk-ant-oat01 with spaces",
        ] {
            let error = Token::new(bad.to_owned()).unwrap_err().to_string();
            assert!(!error.contains(bad), "{error}");
        }
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("routine.token");
        fs::write(&path, format!("{TOKEN}\n")).unwrap();
        assert_eq!(read_token_file(&path).unwrap().expose(), TOKEN);
        fs::write(&path, "not-a-token-at-all-0123456789\n").unwrap();
        let error = read_token_file(&path).unwrap_err().to_string();
        assert!(
            error.contains("sk-ant-") && error.contains("routine.token"),
            "{error}"
        );
        let error = token_from_env("MAXPLAYER_WEBHOOK_TEST_TOKEN_UNSET_9c1d")
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("MAXPLAYER_WEBHOOK_TEST_TOKEN_UNSET_9c1d"),
            "{error}"
        );
    }

    /// `name` and `teams` are sent only when chosen; a url-less update sends no url.
    #[test]
    fn named_sets_send_only_the_fields_given() {
        let (relay, server) = serve("200 OK", r#"{"name":"austria","created":false}"#);
        let teams = Teams::Only(vec!["9b2f0c1e-0000-4000-8000-000000000001".to_owned()]);
        WebhookClient::new(&relay, Keys::generate())
            .unwrap()
            .set_named(&SetArgs {
                name: Some("austria"),
                teams: Some(&teams),
                ..SetArgs::default()
            })
            .unwrap();
        let sent: Value = serde_json::from_slice(&server.join().unwrap().body).unwrap();
        assert_eq!(
            sent,
            json!({"name": "austria", "teams": ["9b2f0c1e-0000-4000-8000-000000000001"]})
        );

        let (relay, server) = serve("200 OK", r#"{"teams":null}"#);
        let events = vec![WILDCARD.to_owned()];
        WebhookClient::new(&relay, Keys::generate())
            .unwrap()
            .set_named(&SetArgs {
                url: Some("https://hook.example/x"),
                teams: Some(&Teams::All),
                events: Some(&events),
                ..SetArgs::default()
            })
            .unwrap();
        let sent: Value = serde_json::from_slice(&server.join().unwrap().body).unwrap();
        assert_eq!(
            sent,
            json!({"url": "https://hook.example/x", "teams": ["*"], "events": ["*"]})
        );

        let (relay, server) = serve("200 OK", r#"{"deleted":true,"name":"b"}"#);
        WebhookClient::new(&relay, Keys::generate())
            .unwrap()
            .delete_named(Some("b"))
            .unwrap();
        let seen = server.join().unwrap();
        assert_eq!(seen.path, PATH_DELETE);
        assert_eq!(serde_json::from_slice::<Value>(&seen.body).unwrap(), json!({"name": "b"}));
        let client = WebhookClient::new("ws://127.0.0.1:9", Keys::generate()).unwrap();
        assert!(matches!(client.show_named(Some("Bad Name")), Err(WebhookError::Input(_))));
        assert!(matches!(
            client.set_named(&SetArgs {
                teams: Some(&Teams::Only(vec![])),
                ..SetArgs::default()
            }),
            Err(WebhookError::Input(_))
        ));
    }

    /// An older relay's refusals of the new fields become a sentence saying what it lacks.
    #[test]
    fn old_relay_refusals_are_explained() {
        let refused = |answer: &'static str| {
            let (relay, server) = serve("400 Bad Request", answer);
            let error = WebhookClient::new(&relay, Keys::generate())
                .unwrap()
                .set_named(&SetArgs {
                    name: Some("a"),
                    ..SetArgs::default()
                })
                .unwrap_err();
            server.join().unwrap();
            error
        };
        let error = refused(r#"{"error":"invalid request JSON: missing field `url` at line 1 column 12"}"#);
        assert!(matches!(&error, WebhookError::Unsupported(m) if m.contains("--url on every set")), "{error}");
        let error = refused(r#"{"error":"invalid request JSON: unknown field `name`, expected one of `url`, `events`"}"#);
        assert!(matches!(&error, WebhookError::Unsupported(m) if m.contains("named or team-filtered")), "{error}");
        let error = refused(r#"{"error":"unknown event \"*\"; expected team.message or team.member_joined"}"#);
        assert!(matches!(&error, WebhookError::Unsupported(m) if m.contains("--events '*'")), "{error}");
        let error = refused(r#"{"error":"url must be https"}"#);
        assert!(matches!(error, WebhookError::Api { status: 400, .. }), "{error}");
    }

    /// A relay without the list route (an unrouted 404) is asked for `show` instead.
    #[test]
    fn list_falls_back_to_show_on_an_older_relay() {
        let server = TcpListener::bind("127.0.0.1:0").unwrap();
        let relay = format!("ws://{}", server.local_addr().unwrap());
        let thread = std::thread::spawn(move || {
            let mut paths = Vec::new();
            for (status, answer) in [
                ("404 Not Found", ""),
                ("200 OK", r#"{"registered":true,"url":"https://hook.example/x"}"#),
            ] {
                let (mut socket, _) = server.accept().unwrap();
                let mut reader = BufReader::new(socket.try_clone().unwrap());
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                paths.push(line.split_whitespace().nth(1).unwrap().to_owned());
                let mut length = 0usize;
                loop {
                    let mut header = String::new();
                    reader.read_line(&mut header).unwrap();
                    let header = header.trim_end();
                    if header.is_empty() {
                        break;
                    }
                    if let Some((name, value)) = header.split_once(':') {
                        if name.eq_ignore_ascii_case("content-length") {
                            length = value.trim().parse().unwrap();
                        }
                    }
                }
                let mut body = vec![0; length];
                reader.read_exact(&mut body).unwrap();
                write!(
                    socket,
                    "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{answer}",
                    answer.len()
                )
                .unwrap();
            }
            paths
        });
        let reply = WebhookClient::new(&relay, Keys::generate())
            .unwrap()
            .list()
            .unwrap();
        assert_eq!(thread.join().unwrap(), [PATH_LIST, PATH_SHOW]);
        assert_eq!(reply.body["single"], true);
        assert_eq!(reply.body["webhooks"][0]["url"], "https://hook.example/x");
    }

    #[test]
    fn names_and_their_secret_files() {
        assert!(validate_name("austria").is_ok() && validate_name("a-1_b").is_ok());
        for bad in ["", "-a", "A", "a b", "a.b"] {
            assert!(validate_name(bad).is_err(), "{bad:?}");
        }
        assert!(validate_name(&"a".repeat(33)).is_err());
        assert_eq!(secret_file_name(DEFAULT_NAME), "webhook.secret");
        assert_eq!(secret_file_name("austria"), "webhook-austria.secret");
        assert!(is_secret_file_name("webhook.secret"));
        assert!(is_secret_file_name("webhook-austria.secret"));
        assert!(!is_secret_file_name("webhook-default.secret"));
        assert!(!is_secret_file_name("webhook-.secret"));
        assert!(!is_secret_file_name("webhook-../x.secret"));
        assert!(!is_secret_file_name("config.toml"));
        assert_eq!(parse_events(["*"]).unwrap(), ["*"]);
        assert!(parse_events(["*", "team.message"]).is_err());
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
        assert_eq!(
            parse_events(["job.settled", "job.failed", "job.delivered"]).unwrap(),
            ["job.settled", "job.failed", "job.delivered"]
        );
        assert!(parse_events(["job.posted"]).is_err());
        assert!(parse_events(["team.typing"]).is_err());
        assert!(parse_events([" ", ""]).is_err());
    }
}
