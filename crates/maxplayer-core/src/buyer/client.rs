//! The thin client half of the buyer boundary.
//!
//! A client (an MCP session, the CLI, a future seller surface) connects to
//! `$MAXPLAYER_HOME/buyer.sock`, writes one JSON request line, and reads one JSON
//! response line. It holds no wallet, no key, and no state — the daemon is the
//! single owner. This is a plain synchronous `UnixStream`, so a caller needs no
//! async runtime to talk to the buyer.

use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::Path;

use serde_json::{Value, json};

use super::protocol::{Request, Response};

/// Client-side failure talking to the buyer.
#[derive(Debug)]
pub enum ClientError {
    /// No daemon is listening on the socket (not started, or wrong home).
    NotRunning(String),
    /// Transport / framing failure.
    Io(String),
    /// No reply within the timeout a caller set ([`call_within`]).
    Timeout(String),
    /// The response could not be decoded.
    Decode(String),
}

impl std::fmt::Display for ClientError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotRunning(message) => write!(
                formatter,
                "no maxplayer buyer is listening ({message}); start it with `maxplayer buyer serve`"
            ),
            Self::Io(message) => write!(formatter, "buyer client io error: {message}"),
            Self::Timeout(message) => write!(formatter, "buyer daemon did not answer in time: {message}"),
            Self::Decode(message) => write!(formatter, "buyer client decode error: {message}"),
        }
    }
}

impl std::error::Error for ClientError {}

/// Send one request to the daemon at `sock_path` and return its response.
pub fn call(
    sock_path: impl AsRef<Path>,
    method: &str,
    params: Value,
) -> Result<Response, ClientError> {
    call_on(connect(sock_path)?, method, params)
}

fn connect(sock_path: impl AsRef<Path>) -> Result<UnixStream, ClientError> {
    UnixStream::connect(sock_path.as_ref()).map_err(|error| ClientError::NotRunning(error.to_string()))
}

/// [`call`] on an open connection.
fn call_on(stream: UnixStream, method: &str, params: Value) -> Result<Response, ClientError> {
    let request = Request {
        method: method.to_owned(),
        params,
        id: json!(1),
    };
    let mut line = serde_json::to_string(&request).map_err(|error| ClientError::Io(error.to_string()))?;
    line.push('\n');

    let mut writer = &stream;
    writer.write_all(line.as_bytes()).map_err(io_error)?;
    writer.flush().map_err(io_error)?;

    let mut reader = BufReader::new(&stream);
    let mut response_line = String::new();
    reader.read_line(&mut response_line).map_err(io_error)?;
    if response_line.trim().is_empty() {
        return Err(ClientError::Io("empty response from buyer".into()));
    }
    serde_json::from_str(response_line.trim()).map_err(|error| ClientError::Decode(error.to_string()))
}

/// A stream error; a read or write timeout set on the stream is [`ClientError::Timeout`].
fn io_error(error: std::io::Error) -> ClientError {
    match error.kind() {
        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut => ClientError::Timeout(error.to_string()),
        _ => ClientError::Io(error.to_string()),
    }
}

/// Convenience: call `status` and return the raw response.
pub fn status(sock_path: impl AsRef<Path>) -> Result<Response, ClientError> {
    call(sock_path, "status", json!({}))
}

/// [`status`] that gives up after `timeout` on each read and write, for a caller that must not hang
/// on a wedged daemon (`maxplayer doctor`).
pub fn status_within(sock_path: impl AsRef<Path>, timeout: std::time::Duration) -> Result<Response, ClientError> {
    call_within(sock_path, "status", json!({}), timeout)
}

/// [`call`] that gives up after `timeout` on each read and write (`maxplayer job watch`, whose exit
/// is what wakes its caller: a hang there would never be noticed).
pub fn call_within(
    sock_path: impl AsRef<Path>,
    method: &str,
    params: Value,
    timeout: std::time::Duration,
) -> Result<Response, ClientError> {
    let stream = connect(sock_path)?;
    stream
        .set_read_timeout(Some(timeout))
        .and_then(|()| stream.set_write_timeout(Some(timeout)))
        .map_err(|error| ClientError::Io(error.to_string()))?;
    call_on(stream, method, params)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A daemon that accepts the connection and never answers: `status_within` gives up after its
    /// timeout instead of hanging `maxplayer doctor`.
    #[test]
    fn status_within_gives_up_on_a_silent_daemon() {
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("buyer.sock");
        let listener = std::os::unix::net::UnixListener::bind(&sock).unwrap();
        let started = std::time::Instant::now();
        let result = status_within(&sock, std::time::Duration::from_millis(200));
        assert!(matches!(result, Err(ClientError::Timeout(_))), "{result:?}");
        assert!(started.elapsed() < std::time::Duration::from_secs(2), "{:?}", started.elapsed());
        drop(listener);
    }
}
