//! Hosted Buzz only. Never follow a redirect with a grant or a relay assertion.
use super::Question;
use super::runtime::{Result, receive, send};
use crate::seller_node::signer::SignerHandle;
use base64::{
    Engine,
    engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD},
};
use nostr_sdk::prelude::{Event, EventBuilder, Keys, Kind, PublicKey, Tag, Timestamp};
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
    pub(super) seller: String,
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

impl Credentials {
    pub(super) fn validate(&self, seller: PublicKey) -> Result<()> {
        let bad = "invalid Buzz seller grant";
        let owner = PublicKey::from_hex(&self.grant.owner).map_err(|_| bad)?;
        owner.xonly().map_err(|_| bad)?;
        if self.seller != seller.to_hex()
            || owner == seller
            || self.grant.owner != owner.to_hex()
            || self.grant.token.trim().is_empty()
            || self.grant.issuer.trim().is_empty()
        {
            return Err(bad);
        }
        Ok(())
    }
}

// Only this module can construct signing commands. There is no raw event,
// caller-selected URL, tag list, kind, timestamp or digest interface.
pub(crate) struct Request(Operation);
enum Operation {
    #[cfg(unix)]
    Enroll(Enrollment),
    #[cfg(unix)]
    Profile(String),
    #[cfg(unix)]
    Leave,
    Assertion(String),
    #[cfg(unix)]
    Claim {
        slug: String,
        body: String,
    },
    Challenge {
        slug: String,
        value: String,
    },
    Reply {
        channel: uuid::Uuid,
        question: Question,
        text: String,
    },
}

fn assertion_body(seller: &str, name: &str) -> String {
    json!({"nostr_pubkey":seller,"relay_url":format!("wss://{name}")}).to_string()
}

impl Request {
    pub(crate) fn sign(self, keys: &Keys) -> Result<Event> {
        match self.0 {
            #[cfg(unix)]
            Operation::Leave => EventBuilder::new(Kind::from(28936u16), "")
                .tag(Tag::parse(["-"]).map_err(|_| AUTH)?)
                .sign_with_keys(keys)
                .map_err(|_| AUTH),
            #[cfg(unix)]
            Operation::Profile(handle) => {
                if !super::valid_handle(&handle) {
                    return Err("invalid Buzz handle");
                }
                let metadata = json!({"name":handle,"display_name":handle,"is_agent":true});
                EventBuilder::new(Kind::Metadata, metadata.to_string())
                    .sign_with_keys(keys)
                    .map_err(|_| AUTH)
            }
            #[cfg(unix)]
            Operation::Enroll(request) => proof(
                keys,
                GRANT_ENDPOINT,
                &request.body(&keys.public_key().to_hex())?,
            ),
            Operation::Assertion(slug) => proof(
                keys,
                ENDPOINT,
                &assertion_body(&keys.public_key().to_hex(), &host(&slug)?),
            ),
            #[cfg(unix)]
            Operation::Claim { slug, body } => {
                if body.len() > 65536 {
                    return Err(HTTP);
                }
                proof(
                    keys,
                    &format!("https://{}/api/invites/claim", host(&slug)?),
                    &body,
                )
            }
            Operation::Challenge { slug, value } => {
                if value.is_empty() || value.len() > 4096 {
                    return Err(AUTH);
                }
                let relay = format!("wss://{}", host(&slug)?);
                EventBuilder::new(Kind::from(22242u16), "")
                    .tags([
                        Tag::parse(["relay", &relay]).map_err(|_| AUTH)?,
                        Tag::parse(["challenge", &value]).map_err(|_| AUTH)?,
                    ])
                    .sign_with_keys(keys)
                    .map_err(|_| AUTH)
            }
            Operation::Reply {
                channel,
                question,
                text,
            } => {
                if channel != question.channel {
                    return Err("wrong Buzz channel");
                }
                question.reply(keys, &text).ok_or("invalid hook reply")
            }
        }
    }
}

#[cfg(unix)]
pub(super) async fn leave(signer: &SignerHandle) -> Result<Event> {
    signer.buzz_sign(Request(Operation::Leave)).await
}

#[cfg(unix)]
pub(super) async fn profile(signer: &SignerHandle, handle: &str) -> Result<Event> {
    signer
        .buzz_sign(Request(Operation::Profile(handle.into())))
        .await
}

pub(super) async fn reply(
    signer: &SignerHandle,
    channel: uuid::Uuid,
    question: &Question,
    text: &str,
) -> Result<Event> {
    signer
        .buzz_sign(Request(Operation::Reply {
            channel,
            question: question.clone(),
            text: text.into(),
        }))
        .await
}

#[cfg(unix)]
pub(super) async fn claim(signer: &SignerHandle, slug: &str, body: &str) -> Result<String> {
    encode(
        signer
            .buzz_sign(Request(Operation::Claim {
                slug: slug.into(),
                body: body.into(),
            }))
            .await?,
    )
}

fn proof(keys: &Keys, url: &str, body: &str) -> Result<Event> {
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
    Ok(proof)
}

fn encode(proof: Event) -> Result<String> {
    let encoded = STANDARD.encode(serde_json::to_vec(&proof).map_err(|_| HTTP)?);
    Ok(format!("Nostr {encoded}"))
}

#[cfg(unix)]
const GRANT_ENDPOINT: &str = "https://app.builderlab.xyz/api/goose/v1/nip-fi/agent-grant";
#[cfg(unix)]
const GRANT_TYPE: &str = "urn:nostr:params:oauth:token-type:nip-fi-agent-grant";
#[cfg(unix)]
const ENROLL: &str = "Buzz enrollment unconfirmed; check grant state before retrying";

#[cfg(unix)]
#[derive(Deserialize, Clone)]
#[serde(deny_unknown_fields)]
pub(super) struct Enrollment {
    session_token: String,
    owner_signature: super::join::OwnerProof,
    owner: String,
    seller: String,
}

#[cfg(unix)]
impl Enrollment {
    fn parse(input: &[u8], owner: &str, seller: &str) -> Result<(Self, String)> {
        let request: Self = serde_json::from_slice(input).map_err(|_| ENROLL)?;
        if request.owner != owner || request.seller != seller {
            return Err(ENROLL);
        }
        let body = request.body(seller)?;
        Ok((request, body))
    }

    fn body(&self, seller: &str) -> Result<String> {
        let owner = PublicKey::from_hex(&self.owner).map_err(|_| ENROLL)?;
        let agent = PublicKey::from_hex(seller).map_err(|_| ENROLL)?;
        if self.seller != agent.to_hex()
            || self.owner != owner.to_hex()
            || self.session_token.trim().is_empty()
            || self.session_token.len() > 8192
        {
            return Err(ENROLL);
        }
        self.owner_signature.verify(owner, agent)?;
        let tag = self.owner_signature.tag(&self.owner).to_string();
        let mut url = reqwest::Url::parse(GRANT_ENDPOINT).map_err(|_| ENROLL)?;
        url.query_pairs_mut().extend_pairs([
            (
                "grant_type",
                "urn:ietf:params:oauth:grant-type:token-exchange",
            ),
            ("subject_token", self.session_token.as_str()),
            (
                "subject_token_type",
                "urn:nostr:params:oauth:token-type:nip-fa-session",
            ),
            ("requested_token_type", GRANT_TYPE),
            ("agent_pubkey", seller),
            ("owner_attestation", tag.as_str()),
        ]);
        Ok(url
            .query()
            .filter(|s| s.len() <= 8192)
            .ok_or(ENROLL)?
            .to_owned())
    }

    fn vault(&self, response: Value) -> Result<Vec<u8>> {
        if response["issued_token_type"] != GRANT_TYPE
            || response["token_type"] != "N_A"
            || response["nostr_owner_pubkey"] != self.owner
        {
            return Err(ENROLL);
        }
        let token = response["access_token"]
            .as_str()
            .filter(|v| !v.trim().is_empty() && *v != self.session_token)
            .ok_or(ENROLL)?;
        let issuer = response["nip_fi_issuer"]
            .as_str()
            .filter(|v| !v.trim().is_empty())
            .ok_or(ENROLL)?;
        let data = serde_json::to_vec(
            &json!({"seller":self.seller,"owner_signature":self.owner_signature,
            "grant":{"owner":self.owner,"issuer":issuer,"token":token}}),
        )
        .map_err(|_| ENROLL)?;
        if data.len() > 16384 {
            return Err(ENROLL);
        }
        Ok(data)
    }

    // A dedicated CLI signer, never the live daemon. Independently reconstruct
    // and verify the form inside the actor before signing it.
    pub(super) async fn prepare(
        input: &[u8],
        owner: &str,
        signer: &SignerHandle,
        unrestricted: bool,
    ) -> Result<PreparedEnrollment> {
        let (enrollment, body) = Self::parse(input, owner, signer.public_key_hex())?;
        enrollment.owner_signature.check_mode(unrestricted)?;
        let event = signer
            .buzz_sign(Request(Operation::Enroll(enrollment.clone())))
            .await?;
        let client = client()?;
        let request = client
            .post(GRANT_ENDPOINT)
            .header("Nostr-Authorization", encode(event)?)
            .header("Content-Type", "application/x-www-form-urlencoded")
            .body(body)
            .build()
            .map_err(|_| ENROLL)?;
        Ok(PreparedEnrollment {
            enrollment,
            client,
            request,
        })
    }
}

#[cfg(unix)]
pub(super) struct PreparedEnrollment {
    enrollment: Enrollment,
    client: reqwest::Client,
    request: reqwest::Request,
}

#[cfg(unix)]
impl PreparedEnrollment {
    pub(super) async fn exchange(self) -> Result<Vec<u8>> {
        let response = self
            .client
            .execute(self.request)
            .await
            .map_err(|_| ENROLL)?;
        self.enrollment
            .vault(read_response(response).await.map_err(|_| ENROLL)?)
    }
}

pub(super) async fn mint(signer: &SignerHandle, grant: &Grant, slug: &str) -> Result<String> {
    let host = host(slug)?;
    let agent = signer.public_key_hex();
    let body = assertion_body(agent, &host);
    let authorization = encode(
        signer
            .buzz_sign(Request(Operation::Assertion(slug.into())))
            .await?,
    )?;
    let request = client()?
        .post(ENDPOINT)
        .bearer_auth(&grant.token)
        .header("Nostr-Authorization", authorization)
        .header("Content-Type", "application/json")
        .body(body);
    check(
        &read_response(request.send().await.map_err(|_| HTTP)?).await?,
        grant,
        agent,
        &host,
        Timestamp::now().as_secs(),
    )
}

pub(super) fn client() -> Result<reqwest::Client> {
    reqwest::Client::builder()
        .user_agent(concat!("Maxplayer/", env!("CARGO_PKG_VERSION")))
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        .timeout(Duration::from_secs(15))
        .build()
        .map_err(|_| HTTP)
}

pub(super) async fn read_response(mut response: reqwest::Response) -> Result<Value> {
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
    serde_json::from_slice(&buf).map_err(|_| INVALID)
}

pub(super) async fn authenticate<S: AsyncRead + AsyncWrite + Unpin>(
    ws: &mut WebSocketStream<S>,
    signer: &SignerHandle,
    slug: &str,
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
                let event = signer
                    .buzz_sign(Request(Operation::Challenge {
                        slug: slug.into(),
                        value: challenge.into(),
                    }))
                    .await?;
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
    slug: &str,
    signer: &SignerHandle,
    creds: &Credentials,
) -> Result<WebSocketStream<MaybeTlsStream<TcpStream>>> {
    let host = host(slug)?;
    creds.validate(PublicKey::from_hex(signer.public_key_hex()).map_err(|_| AUTH)?)?;
    let jwt = mint(signer, &creds.grant, slug).await?;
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
        authenticate(&mut ws, signer, slug).await?;
        Ok(ws)
    })
    .await
    .map_err(|_| "relay login timed out")?
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    #[tokio::test]
    async fn local_signer_pins_grant_assertion_and_claim_without_private_keys() {
        let dir = tempfile::tempdir().unwrap();
        let home = crate::home::bootstrap(dir.path()).unwrap();
        let signer = crate::seller_node::signer::spawn(&home).unwrap();
        let seller = signer.public_key_hex();
        let owner = Keys::generate();
        let public = owner.public_key().to_hex();
        let sign = |conditions: &str| {
            owner
                .sign_schnorr(&nostr_sdk::secp256k1::Message::from_digest(
                    Sha256::digest(format!("nostr:agent-auth:{seller}:{conditions}")).into(),
                ))
                .to_string()
        };
        let input = |conditions: &str| {
            serde_json::to_vec(&json!({"owner":public,"seller":seller,"owner_signature":sign(conditions),"session_token":"test&session=1"})).unwrap()
        };
        for bad in ["", "kind=9"] {
            assert!(Enrollment::parse(&input(bad), &public, seller).is_err());
        }
        let data = input("kind=27235");
        assert!(Enrollment::parse(&data, seller, seller).is_err());
        let (req, form) = Enrollment::parse(&data, &public, seller).unwrap();
        let prepared = Enrollment::prepare(&data, &public, &signer, false)
            .await
            .unwrap();
        assert!(
            Enrollment::prepare(&data, &public, &signer, true)
                .await
                .is_err()
        );
        let desktop = |tag: Value| {
            serde_json::to_vec(&json!({"owner":public,"seller":seller,"owner_signature":tag,"session_token":"test"})).unwrap()
        };
        let tag = json!(["auth", public, "", sign("")]);
        let native = desktop(tag.clone());
        assert!(
            Enrollment::prepare(&native, &public, &signer, false)
                .await
                .is_err()
        );
        let desktop_req = Enrollment::prepare(&native, &public, &signer, true)
            .await
            .unwrap();
        let mut parsed = reqwest::Url::parse(GRANT_ENDPOINT).unwrap();
        parsed.set_query(Some(
            std::str::from_utf8(desktop_req.request.body().unwrap().as_bytes().unwrap()).unwrap(),
        ));
        assert_eq!(
            parsed
                .query_pairs()
                .find(|(key, _)| key == "owner_attestation")
                .unwrap()
                .1,
            tag.to_string()
        );
        for malformed in [
            json!(["auth", seller, "", sign("")]),
            json!(["auth", public, "kind=9", sign("kind=9")]),
            json!(["auth", public, "", sign("kind=27235")]),
            json!(["other", public, "", sign("")]),
        ] {
            assert!(
                Enrollment::prepare(&desktop(malformed), &public, &signer, true)
                    .await
                    .is_err()
            );
        }
        let wire = prepared.request;
        assert_eq!(wire.method(), reqwest::Method::POST);
        assert_eq!(wire.url().as_str(), GRANT_ENDPOINT);
        assert!(wire.headers().get("authorization").is_none());
        assert_eq!(
            wire.headers()["content-type"],
            "application/x-www-form-urlencoded"
        );
        assert!(wire.body().unwrap().as_bytes().unwrap() == form.as_bytes());
        assert_eq!(form.split('&').count(), 6);
        assert!(form.contains("subject_token=test%26session%3D1"));
        let check = |e: Event, endpoint: &str, body: &str| {
            e.verify().unwrap();
            assert_eq!(e.pubkey.to_hex(), seller);
            assert_eq!(e.kind.as_u16(), 27235);
            assert!(e.content.is_empty());
            let tags = serde_json::to_value(&e.tags).unwrap();
            assert_eq!(tags.as_array().unwrap().len(), 4);
            assert_eq!(tags[0], json!(["u", endpoint]));
            assert_eq!(tags[1], json!(["method", "POST"]));
            assert_eq!(
                tags[2],
                json!(["payload", hex::encode(Sha256::digest(body.as_bytes()))])
            );
            assert_eq!(tags[3][0], "nonce");
        };
        let header = wire.headers()["nostr-authorization"].to_str().unwrap();
        check(
            serde_json::from_slice(
                &STANDARD
                    .decode(header.strip_prefix("Nostr ").unwrap())
                    .unwrap(),
            )
            .unwrap(),
            GRANT_ENDPOINT,
            &form,
        );
        check(
            signer
                .buzz_sign(Request(Operation::Assertion("trial".into())))
                .await
                .unwrap(),
            ENDPOINT,
            &assertion_body(seller, "trial.communities.buzz.xyz"),
        );
        let claim_body = r#"{"code":"test","policy_receipt":"receipt"}"#;
        let header = claim(&signer, "trial", claim_body).await.unwrap();
        check(
            serde_json::from_slice(
                &STANDARD
                    .decode(header.strip_prefix("Nostr ").unwrap())
                    .unwrap(),
            )
            .unwrap(),
            "https://trial.communities.buzz.xyz/api/invites/claim",
            claim_body,
        );
        assert!(claim(&signer, "evil.example", claim_body).await.is_err());
        assert!(
            signer
                .buzz_sign(Request(Operation::Challenge {
                    slug: "trial".into(),
                    value: "".into()
                }))
                .await
                .is_err()
        );
        let mut response = json!({"issued_token_type":GRANT_TYPE,"token_type":"N_A","nostr_owner_pubkey":public,"access_token":"test-grant","nip_fi_issuer":"test"});
        let vault = req.vault(response.clone()).unwrap();
        assert!(
            !std::str::from_utf8(&vault)
                .unwrap()
                .contains("test&session")
        );
        response["nostr_owner_pubkey"] = json!(seller);
        assert!(req.vault(response).is_err());
    }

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
