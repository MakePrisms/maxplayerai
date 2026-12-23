//! Buzz: people in a Buzz community talk to this seller in chat (docs/buzz.md).
//!
//! An admin adds the seller's key to a community and a stream, and the operator tells the seller
//! the community's address. From there the platform's own membership is the permission: whoever can
//! post in the stream can mention the seller. A mention runs on the seller's ordinary agent, tools,
//! sandbox and slots, and the Buzz thread is the conversation. No offer, award or payment exists.
#[cfg(all(feature = "acp", unix))]
mod enroll;
#[cfg(all(feature = "acp", unix))]
pub(crate) mod identity;
#[cfg(all(feature = "acp", unix))]
pub(crate) mod invite;
#[cfg(all(feature = "acp", unix))]
mod link;
#[cfg(all(feature = "acp", unix))]
mod login;
#[cfg(all(feature = "acp", unix))]
mod reach;
#[cfg(all(feature = "acp", unix))]
pub(crate) mod service;
#[cfg(all(feature = "acp", unix))]
mod store;
#[cfg(all(feature = "acp", unix))]
pub use enroll::{enroll, enroll_browser};
#[cfg(all(feature = "acp", unix))]
pub use service::{Check, NO_RELAY, check};
#[cfg(all(feature = "acp", unix))]
pub use store::{Community, Store};

#[cfg(any(test, all(feature = "acp", unix)))]
use nostr_sdk::prelude::{Event, EventId, Kind, PublicKey, ToBech32};
#[cfg(any(test, all(feature = "acp", unix)))]
use uuid::Uuid;

pub type Result<T> = std::result::Result<T, &'static str>;

/// A Buzz community's relay: a public DNS name, always over TLS on the default port.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Address(String);

impl Address {
    /// Accepts what people copy: wss://host, https://host/anything or a bare host.
    pub fn parse(text: &str) -> Result<Self> {
        const BAD: &str =
            "expected a Buzz community address such as wss://example.communities.buzz.xyz";
        let text = text.trim();
        let rest = match text.split_once("://") {
            Some(("wss" | "https", rest)) => rest,
            Some(_) => return Err(BAD),
            None => text,
        };
        let host = rest
            .split(['/', '?', '#'])
            .next()
            .unwrap_or("")
            .to_ascii_lowercase();
        let labels: Vec<_> = host.split('.').collect();
        let valid = |label: &&str| {
            !label.is_empty()
                && label.len() <= 63
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        };
        // A numeric last label would be an IP address; a single label a machine on this network.
        if host.len() > 253
            || labels.len() < 2
            || !labels.iter().all(valid)
            || labels.last().is_some_and(|l| {
                l.bytes().any(|b| b.is_ascii_digit()) && !l.starts_with("xn--")
                    || matches!(*l, "local" | "localhost" | "internal")
            })
        {
            return Err(BAD);
        }
        Ok(Self(host))
    }

    pub fn host(&self) -> &str {
        &self.0
    }

    pub fn url(&self) -> String {
        format!("wss://{}", self.0)
    }

    /// Communities hosted by Buzz, the only ones the owner grant is valid for.
    #[cfg(all(feature = "acp", unix))]
    fn hosted(&self) -> bool {
        self.0.ends_with(".communities.buzz.xyz")
    }
}

/// One signed chat message in a stream.
#[cfg(any(test, all(feature = "acp", unix)))]
#[derive(Clone, Debug)]
pub(crate) struct Incoming {
    pub event: Event,
    pub channel: Uuid,
    /// The first message of the thread; the message itself when it starts one.
    pub root: EventId,
    pub mentioned: bool,
    /// The text without a leading mention.
    pub text: String,
}

/// Length in bytes of an "@name" that starts s, if it names one of names and ends there.
#[cfg(any(test, all(feature = "acp", unix)))]
fn mention_len(s: &str, names: &[String]) -> Option<usize> {
    let rest = s.strip_prefix('@')?;
    names.iter().find_map(|name| {
        let chars = name.chars().count();
        let end = rest
            .char_indices()
            .nth(chars)
            .map_or(rest.len(), |(i, _)| i);
        let next = rest[end..].chars().next();
        let after = rest[end..].chars().nth(1);
        // "@maxie." ends a sentence; "@maxie.dev" and "@maxie2" are other names.
        let ends = match next {
            None => true,
            Some('.' | '-') => !after.is_some_and(char::is_alphanumeric),
            Some(c) => !c.is_alphanumeric() && c != '_',
        };
        (chars > 0 && ends && rest[..end].to_lowercase() == name.to_lowercase()).then_some(end + 1)
    })
}

/// Read a chat message. None for anything that is not one signed message in one stream.
#[cfg(any(test, all(feature = "acp", unix)))]
pub(crate) fn incoming(event: Event, me: &PublicKey, names: &[String]) -> Option<Incoming> {
    if event.kind != Kind::from(9u16) || event.pubkey == *me {
        return None;
    }
    let key = me.to_hex();
    let (mut channel, mut root, mut parent, mut tagged) = (None, None, None, false);
    for tag in event.tags.iter() {
        let t = tag.as_slice();
        let value = t.get(1).map(String::as_str);
        match t.first().map(String::as_str) {
            Some("h") => {
                if channel.replace(Uuid::parse_str(value?).ok()?).is_some() {
                    return None;
                }
            }
            Some("p") if value == Some(key.as_str()) => tagged = true,
            // A copy of a thread message shown in the stream; the original arrives on its own.
            Some("buzz:sent-from-thread") => return None,
            Some("e") => {
                let slot = match t.get(3).map(String::as_str) {
                    Some("root") => &mut root,
                    Some("reply") => &mut parent,
                    _ => continue,
                };
                if slot.replace(EventId::from_hex(value?).ok()?).is_some() {
                    return None;
                }
            }
            _ => {}
        }
    }
    // Replying to someone also tags them, so a mention needs both the tag and the name in the text.
    let uri = format!("nostr:{}", me.to_bech32().ok()?);
    let named = event
        .content
        .lines()
        .filter(|line| !line.trim_start().starts_with('>'))
        .any(|line| {
            line.contains(&uri)
                || line.char_indices().any(|(i, c)| {
                    c == '@'
                        && !line[..i]
                            .chars()
                            .next_back()
                            .is_some_and(char::is_alphanumeric)
                        && mention_len(&line[i..], names).is_some()
                })
        });
    let body = event.content.trim();
    let lead = mention_len(body, names)
        .or_else(|| body.starts_with(&uri).then_some(uri.len()))
        .unwrap_or(0);
    let text = body[lead..]
        .trim_start_matches([',', ':'])
        .trim()
        .to_owned();
    let root = root.or(parent).unwrap_or(event.id);
    Some(Incoming {
        channel: channel?,
        root,
        mentioned: tagged && named,
        text,
        event,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use nostr_sdk::prelude::{EventBuilder, Keys, Tag};

    const ROOM: &str = "cb981fa2-a6db-4970-a9a0-9d5c5528c61b";

    fn message(keys: &Keys, body: &str, tags: &[&[&str]]) -> Event {
        EventBuilder::new(Kind::from(9u16), body)
            .tags(tags.iter().map(|t| Tag::parse(t.iter().copied()).unwrap()))
            .sign_with_keys(keys)
            .unwrap()
    }

    #[test]
    fn address_accepts_what_people_paste_and_refuses_local_targets() {
        for ok in [
            "wss://trial.communities.buzz.xyz",
            "https://Trial.communities.buzz.xyz/channels/1?x=2",
            " trial.communities.buzz.xyz ",
        ] {
            assert_eq!(
                Address::parse(ok).unwrap().url(),
                "wss://trial.communities.buzz.xyz"
            );
        }
        for bad in [
            "",
            "localhost",
            "ws://a.example",
            "http://a.example",
            "wss://127.0.0.1",
            "wss://[::1]",
            "a.example:8080",
            "user@a.example",
            "relay.local",
            "db.internal",
            "-a.example",
            "a..example",
        ] {
            assert!(Address::parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn mention_needs_the_tag_and_the_name() {
        let (me, user) = (Keys::generate(), Keys::generate());
        let key = me.public_key().to_hex();
        let names = ["maxie".to_owned(), "Astra MP".to_owned()];
        let read = |body: &str, tags: &[&[&str]]| {
            incoming(message(&user, body, tags), &me.public_key(), &names)
        };
        let (h, p): (&[&str], &[&str]) = (&["h", ROOM], &["p", &key]);
        for (body, text) in [
            ("@maxie hello", "hello"),
            ("@Maxie: hello", "hello"),
            ("@astra mp, hello", "hello"),
            ("can you help, @maxie?", "can you help, @maxie?"),
            ("thanks @maxie.", "thanks @maxie."),
        ] {
            let m = read(body, &[h, p]).unwrap();
            assert!(m.mentioned, "{body}");
            assert_eq!(m.text, text);
            assert_eq!(m.root, m.event.id);
        }
        let uri = format!("nostr:{} hello", me.public_key().to_bech32().unwrap());
        assert_eq!(read(&uri, &[h, p]).unwrap().text, "hello");
        for body in [
            "hello",
            "> @maxie quoted",
            "@maxie2 hi",
            "@maxie.dev hi",
            "me@maxie hi",
            "@maxie_x hi",
        ] {
            assert!(!read(body, &[h, p]).unwrap().mentioned, "{body}");
        }
        assert!(!read("@maxie hello", &[h]).unwrap().mentioned, "no tag");
    }

    #[test]
    fn thread_root_is_kept_and_ambiguous_messages_are_dropped() {
        let (me, user) = (Keys::generate(), Keys::generate());
        let names = ["maxie".to_owned()];
        let (a, b) = ("12".repeat(32), "34".repeat(32));
        let read = |keys: &Keys, tags: &[&[&str]]| {
            incoming(message(keys, "hi", tags), &me.public_key(), &names)
        };
        let h: &[&str] = &["h", ROOM];
        assert_eq!(
            read(&user, &[h, &["e", &a, "", "reply"]])
                .unwrap()
                .root
                .to_hex(),
            a
        );
        assert_eq!(
            read(&user, &[h, &["e", &a, "", "root"], &["e", &b, "", "reply"]])
                .unwrap()
                .root
                .to_hex(),
            a
        );
        assert!(read(&user, &[]).is_none());
        assert!(read(&user, &[h, h]).is_none());
        assert!(read(&user, &[h, &["buzz:sent-from-thread", "x"]]).is_none());
        assert!(
            read(
                &user,
                &[h, &["e", &a, "", "reply"], &["e", &b, "", "reply"]]
            )
            .is_none()
        );
        assert!(read(&me, &[h]).is_none());
    }
}
