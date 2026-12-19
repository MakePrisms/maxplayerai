//! Hosted Buzz only. Never follow a redirect with a grant or a relay assertion.
use super::runtime::{Result, receive, send};
use base64::{
    Engine,
    engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD},
};
use nostr_sdk::prelude::{EventBuilder, Keys, Kind, PublicKey, SecretKey, Tag, Timestamp};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::time::Duration;
use tokio::{
    io::{AsyncRead, AsyncWrite},
    net::TcpStream,
    time::timeout,
};
use tokio_tungstenite::{
    MaybeTlsStream, WebSocketStream,
    tungstenite::{client::IntoClientRequest, http::HeaderValue, protocol::WebSocketConfig},
};

const ENDPOINT: &str = "https://app.builderlab.xyz/api/goose/v1/nip-fi/agent-assertion";
const INVALID: &str = "unexpected agent assertion";
const HTTP: &str = "could not obtain agent assertion";
const AUTH: &str = "relay authentication failed";

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Credentials {
    pub(super) agent: String,
    pub(super) grant: Grant,
}
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Grant {
    pub(super) owner: String,
    pub(super) issuer: String,
    pub(super) token: String,
}

pub(super) fn host(slug: &str) -> Result<String> {
    if slug.is_empty()
        || slug.len() > 63
        || slug.starts_with('-')
        || slug.ends_with('-')
        || !slug
            .bytes()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-')
    {
        return Err("expected a hosted Buzz community slug");
    }
    Ok(format!("{slug}.communities.buzz.xyz"))
}

fn decode(part: &str) -> Result<Value> {
    serde_json::from_slice(&URL_SAFE_NO_PAD.decode(part).map_err(|_| INVALID)?).map_err(|_| INVALID)
}

// The issuer is reached over pinned-origin HTTPS. Check for mixups here;
// the relay, not this client, verifies the assertion signature.
fn check(data: &Value, grant: &Grant, agent: &str, host: &str, now: u64) -> Result<String> {
    let token = data["assertion"].as_str().ok_or(INVALID)?;
    let parts: Vec<_> = token.split('.').collect();
    if parts.len() != 3
        || parts.iter().any(|s| {
            s.is_empty()
                || !s
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || b"-_".contains(&c))
        })
    {
        return Err(INVALID);
    }
    let header = decode(parts[0])?;
    let c = decode(parts[1])?;
    let exp = c["exp"].as_u64().ok_or(INVALID)?;
    let iat = c["iat"].as_u64().ok_or(INVALID)?;
    if header["typ"] != "nip-fi-agent+jwt"
        || !header["alg"]
            .as_str()
            .is_some_and(|alg| !alg.is_empty() && !alg.eq_ignore_ascii_case("none"))
        || c["aud"] != format!("https://{host}")
        || c["nostr_pubkey"] != agent
        || data["nostr_pubkey"] != agent
        || c["iss"] != grant.issuer
        || c["nostr_owner_pubkey"] != grant.owner
        || data["expires_at"] != exp
        || iat > now + 5
        || iat >= exp
        || exp <= now
    {
        return Err(INVALID);
    }
    Ok(token.to_owned())
}

pub(super) fn proof(keys: &Keys, url: &str, body: &str) -> Result<String> {
    let hash = hex::encode(Sha256::digest(body.as_bytes()));
    let mut bytes = [0; 32];
    getrandom::fill(&mut bytes).map_err(|_| HTTP)?;
    let nonce = URL_SAFE_NO_PAD.encode(bytes);
    let tags = [
        ["u", url],
        ["method", "POST"],
        ["payload", &hash],
        ["nonce", &nonce],
    ]
    .map(Tag::parse)
    .into_iter()
    .collect::<std::result::Result<Vec<_>, _>>()
    .map_err(|_| HTTP)?;
    let proof = EventBuilder::new(Kind::from(27235u16), "")
        .tags(tags)
        .sign_with_keys(keys)
        .map_err(|_| HTTP)?;
    let encoded = STANDARD.encode(serde_json::to_vec(&proof).map_err(|_| HTTP)?);
    Ok(format!("Nostr {encoded}"))
}

pub(super) async fn mint(keys: &Keys, grant: &Grant, host: &str) -> Result<String> {
    let agent = keys.public_key().to_hex();
    let body = json!({"nostr_pubkey":agent,"relay_url":format!("wss://{host}")}).to_string();
    let authorization = proof(keys, ENDPOINT, &body)?;
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        .timeout(Duration::from_secs(15))
        .build()
        .map_err(|_| HTTP)?;
    let mut response = client
        .post(ENDPOINT)
        .bearer_auth(&grant.token)
        .header("Nostr-Authorization", authorization)
        .header("Content-Type", "application/json")
        .body(body)
        .send()
        .await
        .map_err(|_| HTTP)?;
    if response.status() != reqwest::StatusCode::OK {
        return Err(HTTP);
    }
    let mut buf = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|_| HTTP)? {
        if buf.len() + chunk.len() > 65536 {
            return Err(INVALID);
        }
        buf.extend_from_slice(&chunk);
    }
    check(
        &serde_json::from_slice(&buf).map_err(|_| INVALID)?,
        grant,
        &agent,
        host,
        Timestamp::now().as_secs(),
    )
}

pub(super) async fn authenticate<S: AsyncRead + AsyncWrite + Unpin>(
    ws: &mut WebSocketStream<S>,
    keys: &Keys,
    relay: &str,
) -> Result<()> {
    let mut pending = None;
    loop {
        let msg = receive(ws).await?;
        match msg[0].as_str() {
            Some("AUTH") if pending.is_none() => {
                let challenge = msg[1]
                    .as_str()
                    .filter(|s| !s.is_empty() && s.len() <= 4096)
                    .ok_or(AUTH)?;
                let event = EventBuilder::new(Kind::from(22242u16), "")
                    .tags([
                        Tag::parse(["relay", relay]).map_err(|_| AUTH)?,
                        Tag::parse(["challenge", challenge]).map_err(|_| AUTH)?,
                    ])
                    .sign_with_keys(keys)
                    .map_err(|_| AUTH)?;
                pending = Some(event.id.to_hex());
                send(ws, json!(["AUTH", event])).await?;
            }
            Some("OK") if pending.is_some() && msg[1].as_str() == pending.as_deref() => {
                return if msg[2] == true { Ok(()) } else { Err(AUTH) };
            }
            Some("NOTICE") => continue,
            _ => return Err(AUTH),
        }
    }
}

pub(super) async fn connect(
    host: &str,
    input: Vec<u8>,
) -> Result<(Keys, WebSocketStream<MaybeTlsStream<TcpStream>>)> {
    let bad = "invalid credentials; expected an enrolled agent and grant";
    let creds = serde_json::from_slice::<Credentials>(&input).map_err(|_| bad)?;
    drop(input);
    let keys = Keys::new(SecretKey::from_hex(&creds.agent).map_err(|_| bad)?);
    drop(creds.agent);
    PublicKey::from_hex(&creds.grant.owner).map_err(|_| bad)?;
    if creds.grant.token.is_empty() || creds.grant.issuer.is_empty() {
        return Err(bad);
    }
    let jwt = mint(&keys, &creds.grant, host).await?;
    let relay = format!("wss://{host}");
    let mut request = relay.as_str().into_client_request().map_err(|_| AUTH)?;
    let mut header = HeaderValue::from_str(&format!("Bearer {jwt}")).map_err(|_| INVALID)?;
    header.set_sensitive(true);
    request
        .headers_mut()
        .insert("nostr-federated-identity", header);
    let config = WebSocketConfig::default()
        .max_frame_size(Some(2 << 20))
        .max_message_size(Some(2 << 20));
    timeout(Duration::from_secs(25), async {
        let mut ws = crate::relay_transport::authenticated_socket(request, config).await?;
        authenticate(&mut ws, &keys, &relay).await?;
        Ok((keys, ws))
    })
    .await
    .map_err(|_| "relay login timed out")?
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn bind_origin_owner_agent_and_expiry() {
        for bad in ["", "a.b", "b/c", "a:80", "user@host", "a-", "-a", "a?", "A"] {
            assert!(host(bad).is_err())
        }
        let name = host("example-1").unwrap();
        let grant = Grant {
            owner: "owner".into(),
            issuer: "issuer".into(),
            token: String::new(),
        };
        let h = URL_SAFE_NO_PAD.encode(json!({"typ":"nip-fi-agent+jwt","alg":"ES256"}).to_string());
        let payload = json!({"aud":format!("https://{name}"),"nostr_pubkey":"agent","nostr_owner_pubkey":"owner","iss":"issuer","iat":90,"exp":100});
        let wrap = |c: Value| json!({"assertion":format!("{h}.{}.sig",URL_SAFE_NO_PAD.encode(c.to_string())),"expires_at":100,"nostr_pubkey":"agent"});
        let data = wrap(payload.clone());
        assert!(check(&data, &grant, "agent", &name, 95).is_ok());
        assert!(check(&data, &grant, "agent", &name, 100).is_err());
        for field in ["aud", "nostr_owner_pubkey", "iss", "nostr_pubkey"] {
            let mut other = payload.clone();
            other[field] = json!("other");
            assert!(check(&wrap(other), &grant, "agent", &name, 95).is_err());
        }
    }
}
