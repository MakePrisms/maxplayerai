//! Joining a community from an invite link that a community admin pasted on the Maxplayer website.
//! The website encrypts the link to the seller. Anyone can send one, so this runs only when the
//! operator turned it on, and it can do nothing but join a community as a member.
use super::{
    Address, Result,
    enroll::{self, Owner},
    identity,
    reach::Reach,
};
use crate::seller_node::signer::SignerHandle;
use nostr_sdk::prelude::{Event, Keys};
use serde::Deserialize;
use serde_json::{Value, json};
use std::path::Path;

/// How long a pasted link is good for. The website sets the same time.
const TTL: u64 = 900;
const FAILED: &str = "the community did not accept the invite";

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Invite {
    pub at: Address,
    pub code: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    #[serde(rename = "type")]
    kind: String,
    seller: String,
    link: String,
    expires: u64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Forward {
    #[serde(rename = "type")]
    kind: String,
    packet: Event,
}

/// Runs inside the signer, so neither the key nor an unrelated private message leaves it. The
/// website's server wraps the browser's encrypted packet once more; both layers are checked.
pub(crate) fn decode(keys: &Keys, event: &Event, now: u64) -> Option<Invite> {
    use crate::private_content::transport::authenticated_rumor;
    if event.content.len() > 16384 {
        return None;
    }
    let mut rumor = authenticated_rumor(keys, event).ok()?;
    if let Ok(forward) = serde_json::from_str::<Forward>(&rumor.content) {
        let sent = rumor.created_at.as_secs();
        if forward.kind != "maxplayer.buzz.forward.v1" || sent > now + 30 || sent + TTL <= now {
            return None;
        }
        rumor = authenticated_rumor(keys, &forward.packet).ok()?;
    }
    // The browser's own time counts: forwarding never makes a link last longer.
    let created = rumor.created_at.as_secs();
    let request: Request = serde_json::from_str(&rumor.content).ok()?;
    if request.kind != "maxplayer.buzz.invite.v1"
        || request.seller != keys.public_key().to_hex()
        || created > now + 30
        || request.expires != created + TTL
        || request.expires <= now
    {
        return None;
    }
    parse_link(&request.link)
}

fn parse_link(link: &str) -> Option<Invite> {
    let (host, code) = link.strip_prefix("https://")?.split_once("/invite/")?;
    let at = Address::parse(host).ok().filter(|at| at.host() == host)?;
    let token = code.strip_prefix("v2.")?;
    (token.len() == 43
        && token
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"_-".contains(&c)))
    .then(|| Invite {
        at,
        code: code.into(),
    })
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Step {
    Policy,
    Accept,
    Claim,
}

trait Api {
    async fn request(&self, step: Step, body: Option<Value>) -> Result<Value>;
}

struct Relay<'a> {
    client: reqwest::Client,
    at: &'a Address,
    signer: &'a SignerHandle,
    owner: Option<Owner>,
}

impl Api for Relay<'_> {
    async fn request(&self, step: Step, body: Option<Value>) -> Result<Value> {
        // The policy answer carries the full terms and privacy texts.
        let (path, limit) = match step {
            Step::Policy => ("join-policy", 256 * 1024),
            Step::Accept => ("invites/accept-policy", 64 * 1024),
            Step::Claim => ("invites/claim", 64 * 1024),
        };
        let url = format!("https://{}/api/{path}", self.at.host());
        let mut request = self.client.get(&url);
        if let Some(body) = body {
            let body = body.to_string();
            request = self
                .client
                .post(&url)
                .header("Content-Type", "application/json");
            if step == Step::Claim {
                request = request.header(
                    "Authorization",
                    identity::claim(self.signer, self.at, &body).await?,
                );
                if let Some(owner) = &self.owner {
                    request = request.header("x-auth-tag", owner.tag().to_string());
                }
            }
            request = request.body(body);
        }
        let mut response = request.send().await.map_err(|_| FAILED)?;
        if response.status() != reqwest::StatusCode::OK {
            return Err(FAILED);
        }
        let mut bytes = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(|_| FAILED)? {
            if bytes.len() + chunk.len() > limit {
                return Err(FAILED);
            }
            bytes.extend_from_slice(&chunk);
        }
        serde_json::from_slice(&bytes).map_err(|_| FAILED)
    }
}

/// Accept the community's current terms and join as a member.
pub(super) async fn redeem(
    home: &Path,
    signer: &SignerHandle,
    invite: &Invite,
    reach: Reach,
) -> Result<()> {
    let at = &invite.at;
    let api = Relay {
        client: reach.client(at).await?,
        at,
        signer,
        // The owner's proof can act for the owner elsewhere, so only Buzz's own servers see it.
        owner: at.hosted().then(|| enroll::owner(home).ok()).flatten(),
    };
    claim(&api, invite).await
}

async fn claim(api: &impl Api, invite: &Invite) -> Result<()> {
    let mut request = json!({"code":invite.code});
    // A self-hosted community may have no terms to accept.
    if let Some(policy) = api.request(Step::Policy, None).await?.get("policy") {
        let version = policy["version"].as_str().ok_or(FAILED)?;
        let accepted = api
            .request(
                Step::Accept,
                Some(json!({"code":invite.code,"policy_version":version,"age_confirmed":true})),
            )
            .await?;
        request["policy_receipt"] = json!(accepted["receipt"].as_str().ok_or(FAILED)?);
    }
    let joined = api.request(Step::Claim, Some(request)).await?;
    // Never more than an ordinary member, and only where the link said.
    if joined["host"] != invite.at.host()
        || joined["role"] != "member"
        || !matches!(joined["status"].as_str(), Some("joined" | "already_member"))
    {
        return Err(FAILED);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::private_content::transport::wrap;
    use nostr_sdk::prelude::{SecretKey, Timestamp};
    use std::cell::RefCell;

    fn link() -> String {
        format!(
            "https://trial.communities.buzz.xyz/invite/v2.{}",
            "A".repeat(43)
        )
    }

    #[test]
    fn reads_what_the_website_and_its_server_send() {
        // sealInvite and forwardEnvelope in web/app, for the disposable key [7; 32].
        let keys = Keys::new(SecretKey::from_hex(&"07".repeat(32)).unwrap());
        let sent = 1_750_000_000;
        for fixture in [
            include_str!("web-fixture.json"),
            include_str!("forward-fixture.json"),
        ] {
            let event: Event = serde_json::from_str(fixture).unwrap();
            let invite = decode(&keys, &event, sent + 100).unwrap();
            assert_eq!(invite.at.host(), "trial.communities.buzz.xyz");
            assert_eq!(invite.code, format!("v2.{}", "A".repeat(43)));
            assert!(decode(&keys, &event, sent + TTL).is_none(), "expired");
            assert!(decode(&Keys::generate(), &event, sent + 100).is_none());
        }
    }

    #[tokio::test]
    async fn ignores_other_private_messages_and_links() {
        let (seller, sender) = (Keys::generate(), Keys::generate());
        let now = || Timestamp::now().as_secs();
        for (kind, target, url, valid) in [
            ("maxplayer.buzz.invite.v1", &seller, link(), true),
            ("chat", &seller, link(), false),
            ("maxplayer.buzz.invite.v1", &sender, link(), false),
            (
                "maxplayer.buzz.invite.v1",
                &seller,
                format!("{}?x", link()),
                false,
            ),
            (
                "maxplayer.buzz.invite.v1",
                &seller,
                link().replace("trial", "a@trial"),
                false,
            ),
            (
                "maxplayer.buzz.invite.v1",
                &seller,
                link().replace("trial.communities.buzz.xyz", "buzz.example.com"),
                true,
            ),
            (
                "maxplayer.buzz.invite.v1",
                &seller,
                link().replace("trial.communities.buzz.xyz", "10.0.0.1"),
                false,
            ),
            (
                "maxplayer.buzz.invite.v1",
                &seller,
                link().replace("communities.buzz.xyz", "internal"),
                false,
            ),
        ] {
            // The rumor stamps its own second; take one where the clock did not tick between.
            let event = loop {
                let t = now();
                let body = json!({"type":kind,"seller":target.public_key().to_hex(),"link":url,"expires":t+TTL});
                let event = wrap(&sender, seller.public_key(), body.to_string())
                    .await
                    .unwrap();
                if now() == t {
                    break event;
                }
            };
            assert_eq!(
                decode(&seller, &event, now()).is_some(),
                valid,
                "{kind} {url}"
            );
        }
    }

    struct Fake {
        policy: Value,
        joined: Value,
        steps: RefCell<Vec<Value>>,
    }
    impl Api for Fake {
        async fn request(&self, step: Step, body: Option<Value>) -> Result<Value> {
            self.steps.borrow_mut().push(body.unwrap_or_default());
            Ok(match step {
                Step::Policy => self.policy.clone(),
                Step::Accept => json!({"receipt":"r"}),
                Step::Claim => self.joined.clone(),
            })
        }
    }

    #[tokio::test]
    async fn accepts_the_current_terms_and_only_plain_membership_there() {
        let invite = parse_link(&link()).unwrap();
        let good = json!({"host":"trial.communities.buzz.xyz","role":"member","status":"joined"});
        let try_claim = async |field: &str, value: &str| {
            let mut joined = good.clone();
            joined[field] = json!(value);
            let api = Fake {
                policy: json!({"policy":{"version":"current"}}),
                joined,
                steps: RefCell::default(),
            };
            (claim(&api, &invite).await.is_ok(), api.steps.into_inner())
        };
        let (ok, steps) = try_claim("status", "already_member").await;
        assert!(ok);
        assert_eq!(
            steps[1],
            json!({"code":invite.code,"policy_version":"current","age_confirmed":true})
        );
        assert_eq!(steps[2], json!({"code":invite.code,"policy_receipt":"r"}));
        for (field, value) in [
            ("role", "admin"),
            ("host", "other.communities.buzz.xyz"),
            ("status", "pending"),
        ] {
            assert!(!try_claim(field, value).await.0, "{field}");
        }
        for (policy, ok) in [
            (json!({}), true),
            (json!({"policy":null}), false),
            (json!({"policy":{"version":1}}), false),
        ] {
            let api = Fake {
                policy,
                joined: good.clone(),
                steps: RefCell::default(),
            };
            assert_eq!(claim(&api, &invite).await.is_ok(), ok);
            // Without terms the claim follows directly and says nothing about them.
            if ok {
                assert_eq!(api.steps.into_inner()[1..], [json!({"code":invite.code})]);
            }
        }
    }
}
