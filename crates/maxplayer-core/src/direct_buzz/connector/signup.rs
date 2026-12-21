//! Offline wire check only. Nothing here discovers a user, links a key, or sends a DM.
use nostr_sdk::prelude::{Event, EventBuilder, Keys, Kind, PublicKey, Tag};
use serde::Deserialize;
use uuid::Uuid;

const NOTICE: &str = "To get started, visit https://maxplayer.ai/ and then mention me again. Never send email, codes or keys in chat.";

struct OpenDm {
    command: Event,
    peer: PublicKey,
    authority: PublicKey,
}

#[derive(Deserialize)]
struct Receipt {
    event_id: String,
    accepted: bool,
    message: String,
}

#[derive(Deserialize)]
struct Opened {
    channel_id: String,
}

impl OpenDm {
    // Independent inputs from a trusted host, not tags or links supplied by a seller.
    fn new(sender: &Keys, peer: PublicKey, authority: PublicKey) -> Option<Self> {
        if sender.public_key() == peer || [peer, sender.public_key()].contains(&authority) {
            return None;
        }
        let command = EventBuilder::new(Kind::from(41010u16), "")
            .tags([
                Tag::parse(["p", &peer.to_hex()]).ok()?,
                Tag::parse(["client", &Uuid::new_v4().to_string()]).ok()?,
            ])
            .sign_with_keys(sender)
            .ok()?;
        Some(Self {
            command,
            peer,
            authority,
        })
    }

    // A successful HTTP /events body and current snapshots on the same authenticated
    // community connection are fixtures. A signature alone proves neither freshness nor origin.
    fn notice(&self, sender: &Keys, body: &str, metadata: &Event, roster: &Event) -> Option<Event> {
        let receipt: Receipt = serde_json::from_str(body).ok()?;
        if sender.public_key() != self.command.pubkey
            || !receipt.accepted
            || receipt.event_id != self.command.id.to_hex()
        {
            return None;
        }
        let opened: Opened =
            serde_json::from_str(receipt.message.strip_prefix("response:")?).ok()?;
        let id = Uuid::parse_str(&opened.channel_id).ok()?;
        if id.is_nil() || id.to_string() != opened.channel_id {
            return None;
        }
        self.check_dm(metadata, 39000, &opened.channel_id)?;
        self.check_dm(roster, 39002, &opened.channel_id)?;
        EventBuilder::new(Kind::from(9u16), NOTICE)
            .tags([
                Tag::parse(["h", &opened.channel_id]).ok()?,
                Tag::parse(["-"]).ok()?,
            ])
            .sign_with_keys(sender)
            .ok()
    }

    fn check_dm(&self, e: &Event, kind: u16, id: &str) -> Option<()> {
        if e.kind.as_u16() != kind || e.pubkey != self.authority || !e.content.is_empty() {
            return None;
        }
        e.verify().ok()?;
        let mut channel = false;
        let mut dm = false;
        let mut private = false;
        let mut expected = vec![self.command.pubkey.to_hex(), self.peer.to_hex()];
        for tag in e.tags.iter() {
            let fields = tag.as_slice();
            match fields.first()?.as_str() {
                "d" if !channel && fields == ["d", id] => channel = true,
                "t" if !dm && fields == ["t", "dm"] => dm = true,
                "private" if !private && fields.len() == 1 => private = true,
                "d" | "t" | "private" | "public" | "open" => return None,
                "p" => {
                    match fields {
                        [_, _] if kind == 39000 => {}
                        [_, _, relay, role]
                            if kind == 39002 && relay.is_empty() && !role.is_empty() => {}
                        _ => return None,
                    }
                    let index = expected.iter().position(|key| key == &fields[1])?;
                    expected.swap_remove(index);
                }
                _ => {}
            }
        }
        (channel && dm && (kind != 39000 || private) && expected.is_empty()).then_some(())
    }
}

mod tests {
    use super::*;
    use serde_json::json;

    fn receipt(open: &OpenDm, channel: &str) -> String {
        let result = json!({"channel_id":channel,"created":false});
        json!({"event_id":open.command.id.to_hex(),"accepted":true,"message":format!("response:{result}")}).to_string()
    }

    fn state(authority: &Keys, kind: u16, channel: &str, ty: &str, keys: &[PublicKey]) -> Event {
        let mut tags = vec![
            Tag::parse(["d", channel]).unwrap(),
            Tag::parse(["t", ty]).unwrap(),
        ];
        if kind == 39000 {
            tags.push(Tag::parse(["private"]).unwrap());
        }
        for key in keys {
            let hex = key.to_hex();
            tags.push(if kind == 39000 {
                Tag::parse(["p", &hex]).unwrap()
            } else {
                Tag::parse(["p", &hex, "", "member"]).unwrap()
            });
        }
        EventBuilder::new(Kind::from(kind), "")
            .tags(tags)
            .sign_with_keys(authority)
            .unwrap()
    }

    #[test]
    fn signed_open_then_fixed_notice_only() {
        let sender = Keys::generate();
        let peer = Keys::generate().public_key();
        let relay = Keys::generate();
        let open = OpenDm::new(&sender, peer, relay.public_key()).unwrap();
        let cmd = &open.command;
        cmd.verify().unwrap();
        assert_eq!(cmd.pubkey, sender.public_key());
        assert_eq!(cmd.kind.as_u16(), 41010);
        assert!(cmd.content.is_empty());
        let tags: Vec<_> = cmd.tags.iter().map(Tag::as_slice).collect();
        assert_eq!(tags.len(), 2);
        assert_eq!(tags[0], ["p", &peer.to_hex()]);
        assert_eq!(tags[1][0], "client");
        assert!(Uuid::parse_str(&tags[1][1]).is_ok());

        let id = Uuid::new_v4().to_string();
        let meta = state(&relay, 39000, &id, "dm", &[sender.public_key(), peer]);
        let roster = state(&relay, 39002, &id, "dm", &[peer, sender.public_key()]);
        let dm = open
            .notice(&sender, &receipt(&open, &id), &meta, &roster)
            .unwrap();
        dm.verify().unwrap();
        assert_eq!(dm.pubkey, sender.public_key());
        assert_eq!(dm.kind.as_u16(), 9);
        assert_eq!(
            dm.content,
            "To get started, visit https://maxplayer.ai/ and then mention me again. \
             Never send email, codes or keys in chat."
        );
        assert_eq!(json!(dm.tags), json!([["h", id], ["-"]]));
    }

    #[test]
    fn no_fallback_on_uncertain_or_substituted_open() {
        let sender = Keys::generate();
        let peer = Keys::generate().public_key();
        let relay = Keys::generate();
        assert!(OpenDm::new(&sender, sender.public_key(), relay.public_key()).is_none());
        let open = OpenDm::new(&sender, peer, relay.public_key()).unwrap();
        let other = OpenDm::new(&sender, peer, relay.public_key()).unwrap();
        let id = Uuid::new_v4().to_string();
        let members = [peer, sender.public_key()];
        let meta = state(&relay, 39000, &id, "dm", &members);
        let roster = state(&relay, 39002, &id, "dm", &members);
        let ok = receipt(&open, &id);
        assert!(open.notice(&relay, &ok, &meta, &roster).is_none());
        for bad in [
            receipt(&other, &id),
            receipt(&open, &Uuid::new_v4().to_string()),
            ok.replace("true", "false"),
            ok.replace("response:", "duplicate: already processed"),
        ] {
            assert!(open.notice(&sender, &bad, &meta, &roster).is_none());
        }
    }

    #[test]
    fn only_pinned_private_pair() {
        let sender = Keys::generate();
        let peer = Keys::generate().public_key();
        let relay = Keys::generate();
        let other = Keys::generate();
        let open = OpenDm::new(&sender, peer, relay.public_key()).unwrap();
        let id = Uuid::new_v4().to_string();
        let me = sender.public_key();
        let members = [peer, me];
        let meta = state(&relay, 39000, &id, "dm", &members);
        let roster = state(&relay, 39002, &id, "dm", &members);
        let ok = receipt(&open, &id);
        let mut forged = roster.clone();
        forged.sig = meta.sig;
        for bad in [
            forged,
            state(&other, 39002, &id, "dm", &members),
            state(&relay, 39002, &id, "stream", &members),
            state(&relay, 39002, &id, "dm", &[me, other.public_key()]),
            state(&relay, 39002, &id, "dm", &[me, peer, other.public_key()]),
        ] {
            assert!(open.notice(&sender, &ok, &meta, &bad).is_none());
        }
        let public = EventBuilder::new(Kind::from(39000u16), "")
            .tags(
                meta.tags
                    .iter()
                    .filter(|t| t.as_slice()[0] != "private")
                    .cloned(),
            )
            .sign_with_keys(&relay)
            .unwrap();
        for bad in [
            public,
            state(&relay, 39000, &id, "stream", &members),
            state(&relay, 39000, &id, "dm", &[peer]),
            state(&relay, 39000, &Uuid::new_v4().to_string(), "dm", &members),
        ] {
            assert!(open.notice(&sender, &ok, &bad, &roster).is_none());
        }
    }
}
