//! Native, member-to-member Buzz messages. No marketplace offer, buyer or receipt.
//!
//! This is a wire boundary, not permission to run a model. The runtime must scope
//! each stream to one authenticated community, check current roster and channel
//! access, reserve the question id and budget, and recheck access before sending.
//! Only the prompt goes to the model. Neither chat text nor model output chooses
//! the reply destination.

use nostr_sdk::prelude::{Event, EventBuilder, EventId, Keys, Kind, PublicKey, Tag, ToBech32};
use uuid::Uuid;

#[cfg(test)]
pub(crate) mod connector;

#[cfg(any(test, all(feature = "acp", target_os = "linux")))]
#[path = "direct_buzz/connector/ledger.rs"]
mod ledger;

#[cfg(feature = "acp")]
pub(crate) mod identity;
#[cfg(all(feature = "acp", unix))]
pub mod join;
#[cfg(all(feature = "acp", unix))]
mod login;
#[cfg(feature = "acp")]
pub mod runtime;

/// A single, explicitly enabled chat stream. Never construct from incoming message tags.
pub struct Stream {
    agent: PublicKey,
    channel: Uuid,
    handle: String,
    uri: String,
}

/// Routing fields are private and derived from the original signed message.
#[derive(Clone)]
pub struct Question {
    agent: PublicKey,
    channel: Uuid,
    source: EventId,
    root: EventId,
    prompt: String,
}

fn valid_handle(handle: &str) -> bool {
    !handle.is_empty()
        && handle.len() <= 64
        && handle
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_-.".contains(&b))
}

impl Stream {
    /// The first version supports a single ASCII handle, not a display-name search.
    pub fn new(agent: PublicKey, channel: Uuid, handle: &str) -> Option<Self> {
        if channel.is_nil() || !valid_handle(handle) {
            return None;
        }
        Some(Self {
            agent,
            channel,
            handle: format!("@{handle}"),
            uri: format!("nostr:{}", agent.to_bech32().ok()?),
        })
    }

    /// Accept a leading explicit mention plus its matching notification tag.
    /// A p tag alone can be a notification; a visible name alone can be ambiguous.
    /// Fail closed on copied broadcasts and ambiguous routes. Caller owns freshness.
    pub fn question(&self, event: &Event) -> Option<Question> {
        self.parse_question(event, false)
    }

    // Only the signed listener may queue a bare confirmation candidate. The
    // sandbox binds it to the exact notice, buyer and root; hooks discard it.
    fn parse_question(&self, event: &Event, allow_confirm: bool) -> Option<Question> {
        if event.kind != Kind::from(9u16)
            || event.pubkey == self.agent
            || event.content.len() > 8192
        {
            return None;
        }
        let mut channel = None;
        let mut addressed = false;
        let mut root = None;
        let mut parent = None;
        let key = self.agent.to_hex();
        for tag in event.tags.iter() {
            let t = tag.as_slice();
            let value = t.get(1);
            match t.first()?.as_str() {
                "h" => {
                    if channel.is_some() || *value? != self.channel.to_string() {
                        return None;
                    }
                    channel = Some(self.channel);
                }
                "p" if value == Some(&key) => addressed = true,
                "mention" if value == Some(&key) => return None,
                "buzz:sent-from-thread" => return None,
                "e" => {
                    let slot = match t.get(3).map(String::as_str) {
                        Some("root") => &mut root,
                        Some("reply") => &mut parent,
                        Some("mention") => continue,
                        _ => return None,
                    };
                    if slot.replace(EventId::from_hex(value?).ok()?).is_some() {
                        return None;
                    }
                }
                _ => {}
            }
        }
        if !addressed || (root.is_some() && parent.is_none()) {
            return None;
        }
        let prompt = if allow_confirm
            && parent.is_some()
            && root.is_some()
            && event.content.trim() == "confirm"
        {
            "confirm"
        } else {
            let (target, rest) = event.content.trim().split_once(char::is_whitespace)?;
            let target = target.trim_end_matches([',', ':']);
            if !target.eq_ignore_ascii_case(&self.handle) && target != self.uri {
                return None;
            }
            rest.trim()
        };
        if prompt.is_empty() || prompt.chars().count() > 2000 {
            return None;
        }
        let channel = channel?;
        // Untrusted fields can only reject traffic. Verify before returning any prompt.
        event.verify().ok()?;
        Some(Question {
            agent: self.agent,
            channel,
            source: event.id,
            root: root.or(parent).unwrap_or(event.id),
            prompt: prompt.to_owned(),
        })
    }
}

impl Question {
    pub fn prompt(&self) -> &str {
        &self.prompt
    }

    pub fn source(&self) -> EventId {
        self.source
    }

    /// Sign with the enrolled agent only. Direct replies carry a single reply
    /// marker; nested replies retain the original root and name the new parent.
    pub fn reply(&self, agent: &Keys, answer: &str) -> Option<Event> {
        if agent.public_key() != self.agent || answer.trim().is_empty() || answer.len() > 4076 {
            return None;
        }
        let mut tags = vec![Tag::parse(["h", &self.channel.to_string()]).ok()?];
        if self.root != self.source {
            tags.push(Tag::parse(["e", &self.root.to_hex(), "", "root"]).ok()?);
        }
        tags.push(Tag::parse(["e", &self.source.to_hex(), "", "reply"]).ok()?);
        tags.push(Tag::parse(["-"]).ok()?);
        EventBuilder::new(Kind::from(9u16), answer)
            .tags(tags)
            .sign_with_keys(agent)
            .ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ROOM: &str = "cb981fa2-a6db-4970-a9a0-9d5c5528c61b";

    fn message(keys: &Keys, body: &str, tags: &[&[&str]]) -> Event {
        EventBuilder::new(Kind::from(9u16), body)
            .tags(tags.iter().map(|t| Tag::parse(t.iter().copied()).unwrap()))
            .sign_with_keys(keys)
            .unwrap()
    }

    fn setup() -> (Keys, Keys, Stream) {
        let agent = Keys::generate();
        let stream = Stream::new(agent.public_key(), ROOM.parse().unwrap(), "maxie").unwrap();
        (agent, Keys::generate(), stream)
    }

    #[test]
    fn direct_limits_and_duplicate_parents() {
        let (agent, user, stream) = setup();
        let key = agent.public_key().to_hex();
        let h = ["h", ROOM];
        let p = ["p", &key];
        let ask = |n| message(&user, &format!("@maxie {}", "é".repeat(n)), &[&h, &p]);
        let q = stream.question(&ask(2000)).unwrap();
        assert!(stream.question(&ask(2001)).is_none());
        assert!(q.reply(&agent, &"é".repeat(2038)).is_some());
        assert!(q.reply(&agent, &"é".repeat(2039)).is_none());
        let ambiguous = message(
            &user,
            "@maxie question",
            &[
                &h,
                &p,
                &["e", &"12".repeat(32), "", "reply"],
                &["e", &"34".repeat(32), "", "reply"],
            ],
        );
        assert!(stream.question(&ambiguous).is_none());
        assert!(Stream::new(agent.public_key(), Uuid::nil(), "maxie").is_none());
        assert!(Stream::new(agent.public_key(), ROOM.parse().unwrap(), "bad handle").is_none());
    }

    #[test]
    fn direct_response_is_bound_to_the_question_and_agent() {
        let (agent, user, stream) = setup();
        let key = agent.public_key().to_hex();
        let e = message(&user, "@Maxie: hello", &[&["h", ROOM], &["p", &key]]);
        let q = stream.question(&e).unwrap();
        assert_eq!(q.prompt(), "hello");
        assert_eq!(q.source(), e.id);
        assert!(q.reply(&user, "no").is_none());
        assert!(q.reply(&agent, " ").is_none());
        let a = q.reply(&agent, "yes").unwrap();
        a.verify().unwrap();
        assert_eq!(a.pubkey, agent.public_key());
        assert_eq!(a.content, "yes");
        let tags: Vec<_> = a.tags.iter().map(|t| t.as_slice()).collect();
        assert_eq!(tags.len(), 3);
        assert_eq!(tags[0], ["h", ROOM]);
        assert_eq!(tags[1], ["e", &e.id.to_hex(), "", "reply"]);
        assert_eq!(tags[2], ["-"]);
    }

    #[test]
    fn nested_reply_preserves_root_not_just_previous_parent() {
        let (agent, user, stream) = setup();
        let key = agent.public_key().to_hex();
        let body = format!(
            "nostr:{} follow up",
            agent.public_key().to_bech32().unwrap()
        );
        let root = "12".repeat(32);
        let prior = "34".repeat(32);
        for parent in [&root, &prior] {
            let mut tags: Vec<&[&str]> = vec![&["h", ROOM]];
            let p = ["p", &key];
            let r = ["e", &root, "", "root"];
            let e = ["e", parent, "", "reply"];
            tags.push(&p);
            if parent != &root {
                tags.push(&r);
            }
            tags.push(&e);
            let msg = message(&user, &body, &tags);
            let q = stream.question(&msg).unwrap();
            assert_eq!(q.prompt(), "follow up");
            let a = q.reply(&agent, "answer").unwrap();
            let out: Vec<_> = a.tags.iter().map(|t| t.as_slice()).collect();
            assert_eq!(out[1], ["e", &root, "", "root"]);
            assert_eq!(out[2], ["e", &msg.id.to_hex(), "", "reply"]);
        }
    }

    #[test]
    fn reject_implicit_mentions_forgery_and_ambiguous_routing() {
        let (agent, user, stream) = setup();
        let key = agent.public_key().to_hex();
        let p = ["p", &key];
        let h = ["h", ROOM];
        let body = "@maxie question";
        let mut forged = message(&user, body, &[&h, &p]);
        forged.content.push('!');
        for e in [
            forged,
            message(&agent, body, &[&h, &p]),
            message(&user, body, &[&h]),
            message(&user, body, &[&p]),
            message(&user, body, &[&p, &["h", "other"]]),
            message(&user, body, &[&p, &h, &["h", "other"]]),
            message(&user, body, &[&p, &h, &["mention", &key]]),
            message(&user, body, &[&p, &h, &["buzz:sent-from-thread", "id"]]),
            message(&user, body, &[&p, &h, &["e", "invalid", "", "reply"]]),
            message(&user, body, &[&p, &h, &["e", &"12".repeat(32), "", "root"]]),
            message(&user, "untagged", &[&h, &p]),
            message(&user, "> @maxie quote", &[&h, &p]),
            message(&user, "@maxie2 question", &[&h, &p]),
        ] {
            assert!(stream.question(&e).is_none());
        }
    }
}
