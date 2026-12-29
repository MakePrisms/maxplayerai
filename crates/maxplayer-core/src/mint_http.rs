//! The HTTP client for `https://` mints.
//!
//! cdk 0.18 has two HTTP backends and neither does what cdk 0.17 did for us:
//! - `bitreq` (its default) ignores `NO_PROXY` and SOCKS proxies;
//! - `reqwest` 0.13 trusts only the system certificate store, and cdk builds it with `expect`: on a
//!   machine without CA certificates (a slim container) opening a wallet panics.
//!
//! [`MintHttp`] is the client cdk 0.17 had: reqwest 0.12, the bundled Mozilla roots plus the system
//! store, the usual proxy variables. Redirects are refused, as in cdk 0.18: a request can carry
//! proofs, and a mint must not send them elsewhere.
//!
//! reqwest's own retry is off. It sends a request again, below cdk, when an HTTP/2 mint refuses the
//! stream; only cdk may decide to send proofs twice.

use cashu::mint_url::MintUrl;
use cashu::nuts::AuthToken;
use cdk::Error;
use cdk::http_client::{HttpError, RawResponse};
use cdk::wallet::{BaseHttpClient, HttpTransport};
use reqwest::Url;
use serde::Serialize;
use serde::de::DeserializeOwned;
use std::time::Duration;

/// A mint that does not accept a connection in this time is unreachable. There is no limit on the
/// whole request: cdk may replay a request that timed out ([`HttpError::is_replay_safe`]), which is
/// only safe before the request was sent. Callers bound how long they wait.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// cdk's mint client over [`MintHttp`]. Use [`client`]; cdk's own `HttpClient::new` picks a cdk
/// backend.
pub type MintHttpClient = BaseHttpClient<MintHttp>;

/// A mint client for `mint_url`.
pub fn client(mint_url: MintUrl) -> Result<MintHttpClient, Error> {
    let transport = MintHttp::new().map_err(|error| Error::HttpError(None, error.to_string()))?;
    Ok(BaseHttpClient::with_transport(mint_url, transport, None))
}

/// See the module docs.
#[derive(Clone, Debug)]
pub struct MintHttp {
    inner: reqwest::Client,
}

impl MintHttp {
    fn new() -> Result<Self, HttpError> {
        Self::build(Self::builder())
    }

    fn builder() -> reqwest::ClientBuilder {
        reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            .connect_timeout(CONNECT_TIMEOUT)
    }

    fn build(builder: reqwest::ClientBuilder) -> Result<Self, HttpError> {
        let inner = builder
            .build()
            .map_err(|error| HttpError::Build(error.to_string()))?;
        Ok(Self { inner })
    }

    async fn send(
        request: reqwest::RequestBuilder,
        auth: Option<AuthToken>,
    ) -> Result<RawResponse, HttpError> {
        let request = match auth {
            Some(auth) => request.header(auth.header_key(), auth.to_string()),
            None => request,
        };
        let response = request.send().await.map_err(http_error)?;
        let status = response.status().as_u16();
        let body = response.bytes().await.map_err(http_error)?;
        Ok(RawResponse::new(status, body.to_vec()))
    }
}

/// The same classes as cdk's reqwest backend: only a failed connect or a timeout may be replayed
/// (`HttpError::is_replay_safe`).
fn http_error(error: reqwest::Error) -> HttpError {
    if error.is_timeout() {
        HttpError::Timeout
    } else if error.is_connect() {
        HttpError::Connection(error.to_string())
    } else {
        HttpError::Other(error.to_string())
    }
}

#[async_trait::async_trait]
impl HttpTransport for MintHttp {
    fn with_proxy(
        &mut self,
        proxy: Url,
        host_matcher: Option<&str>,
        accept_invalid_certs: bool,
    ) -> Result<(), HttpError> {
        // Nothing here calls this; the proxy variables cover our users. Refuse rather than ignore.
        let _ = (proxy, host_matcher, accept_invalid_certs);
        Err(HttpError::Proxy(
            "set HTTPS_PROXY instead of an explicit mint proxy".to_owned(),
        ))
    }

    async fn http_get<R>(&self, url: Url, auth: Option<AuthToken>) -> Result<R, HttpError>
    where
        R: DeserializeOwned,
    {
        self.http_get_raw(url, auth).await?.json_or_status_error()
    }

    async fn http_get_raw(
        &self,
        url: Url,
        auth: Option<AuthToken>,
    ) -> Result<RawResponse, HttpError> {
        Self::send(self.inner.get(url), auth).await
    }

    async fn http_post<P, R>(
        &self,
        url: Url,
        auth: Option<AuthToken>,
        payload: &P,
    ) -> Result<R, HttpError>
    where
        P: Serialize + Send + Sync,
        R: DeserializeOwned,
    {
        Self::send(self.inner.post(url).json(payload), auth)
            .await?
            .json_or_status_error()
    }

    async fn http_post_form_raw<P>(
        &self,
        url: Url,
        auth: Option<AuthToken>,
        payload: &P,
    ) -> Result<RawResponse, HttpError>
    where
        P: Serialize + Send + Sync,
    {
        Self::send(self.inner.post(url).form(payload), auth).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cdk::error::ErrorCode;
    use cdk::wallet::MintConnector;
    use std::path::Path;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    /// Answers every connection with `response` and counts them.
    async fn serve(
        response: &'static str,
    ) -> (MintUrl, std::sync::Arc<std::sync::atomic::AtomicUsize>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let hits = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let seen = hits.clone();
        tokio::spawn(async move {
            loop {
                let (mut socket, _) = listener.accept().await.unwrap();
                seen.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let mut request = [0u8; 4096];
                let _ = socket.read(&mut request).await;
                let _ = socket.write_all(response.as_bytes()).await;
            }
        });
        (url.parse().unwrap(), hits)
    }

    #[tokio::test]
    async fn a_redirect_is_not_followed() {
        let (target, hits) = serve("HTTP/1.1 200 OK\r\ncontent-length: 2\r\n\r\n{}").await;
        let redirect = format!(
            "HTTP/1.1 307 Temporary Redirect\r\nlocation: {target}/v1/info\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"
        );
        let (mint, _) = serve(redirect.leak()).await;
        let error = client(mint).unwrap().get_mint_info().await.unwrap_err();
        assert!(matches!(error, Error::HttpError(Some(307), _)), "{error:?}");
        assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    /// A NUT error body keeps its code; that is what separates a refusal from a lost answer.
    #[tokio::test]
    async fn a_nut_error_body_keeps_its_code() {
        let body = r#"{"code":11001,"detail":"spent token"}"#;
        let refusal = format!(
            "HTTP/1.1 400 Bad Request\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
            body.len()
        );
        let (mint, _) = serve(refusal.leak()).await;
        let error = client(mint).unwrap().get_mint_info().await.unwrap_err();
        assert_eq!(
            cdk::error::ErrorResponse::from(error).code,
            ErrorCode::TokenAlreadySpent
        );
    }

    #[tokio::test]
    async fn a_refused_connection_is_replay_safe() {
        let closed = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url: Url = format!("http://{}", closed.local_addr().unwrap())
            .parse()
            .unwrap();
        drop(closed);
        let error = MintHttp::new().unwrap().http_get_raw(url, None).await;
        assert!(error.unwrap_err().is_replay_safe());
    }

    /// An HTTP/2 mint that refuses every stream sees each request once.
    #[tokio::test]
    async fn a_refused_http2_stream_is_not_sent_again() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url: Url = format!("http://{}/v1/swap", listener.local_addr().unwrap())
            .parse()
            .unwrap();
        let hits = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let seen = hits.clone();
        tokio::spawn(async move {
            loop {
                let (socket, _) = listener.accept().await.unwrap();
                let seen = seen.clone();
                tokio::spawn(async move {
                    let mut connection = h2::server::handshake(socket).await.unwrap();
                    while let Some(Ok((_request, mut stream))) = connection.accept().await {
                        seen.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        stream.send_reset(h2::Reason::REFUSED_STREAM);
                    }
                });
            }
        });
        // Without TLS there is no ALPN, so the client is told to speak HTTP/2.
        let http = MintHttp::build(MintHttp::builder().http2_prior_knowledge()).unwrap();
        let answer: Result<serde_json::Value, _> =
            http.http_post(url, None, &serde_json::json!({})).await;
        let error = answer.unwrap_err();
        assert!(!error.is_replay_safe(), "{error:?}");
        assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    const CHILD: &str = "MAXPLAYER_TEST_NO_CA_CHILD";

    /// A machine without CA certificates can still open a wallet (cdk's reqwest backend panics
    /// there). The certificate variables are process-wide, so the check runs in a child process.
    #[tokio::test]
    async fn a_wallet_opens_without_system_certificates() {
        if std::env::var_os(CHILD).is_some() {
            let store = cdk_sqlite::wallet::memory::empty().await.unwrap();
            crate::nostr_mint::https_wallet(
                "https://mint.example",
                cdk::nuts::CurrencyUnit::Sat,
                std::sync::Arc::new(store),
                [7; 64],
                None,
            )
            .unwrap();
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let empty = dir.path().join("none.pem");
        std::fs::write(&empty, "").unwrap();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "mint_http::tests::a_wallet_opens_without_system_certificates",
            ])
            .env(CHILD, "1")
            .env("SSL_CERT_FILE", &empty)
            .env("SSL_CERT_DIR", dir.path())
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && text.contains("1 passed"),
            "{text}{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    /// Nothing outside a test module builds a wallet or a mint client on cdk's own HTTP backend, or
    /// a wallet with cdk's request limiter.
    #[test]
    fn no_product_code_uses_cdks_http_backend() {
        fn scan(dir: &Path, found: &mut Vec<String>, builders: &mut usize) {
            for entry in std::fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    scan(&path, found, builders);
                } else if path.extension().is_some_and(|ext| ext == "rs") {
                    let text = std::fs::read_to_string(&path).unwrap();
                    let product = text.split("#[cfg(test)]\nmod tests").next().unwrap();
                    for line in product
                        .lines()
                        .filter(|l| !l.trim_start().starts_with("//"))
                    {
                        if line.contains("HttpClient::new(") || line.contains("Wallet::new(") {
                            found.push(format!("{}: {}", path.display(), line.trim()));
                        }
                    }
                    for built in product.split("WalletBuilder::new()").skip(1) {
                        *builders += 1;
                        let function = built.split("\n}\n").next().unwrap();
                        let mut chains: Vec<_> = function.split(".build()").collect();
                        chains.pop();
                        if chains.is_empty()
                            || !chains.iter().all(|chain| {
                                chain.contains(".client(")
                                    && chain.contains(".without_rate_limiting()")
                            })
                        {
                            found.push(format!("{}: incomplete WalletBuilder", path.display()));
                        }
                    }
                }
            }
        }
        let crates = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
        let (mut found, mut builders) = (Vec::new(), 0);
        for name in ["maxplayer-core", "maxplayer-trade", "maxplayer"] {
            scan(&crates.join(name).join("src"), &mut found, &mut builders);
        }
        assert!(found.is_empty(), "use crate::mint_http: {found:#?}");
        assert!(builders >= 3, "found only {builders} wallet builders");
    }
}
