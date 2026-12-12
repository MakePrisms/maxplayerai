//! `maxplayer team dms`: people DM a team from bitchat or any NIP-17 Nostr DM app.
//!
//! The team's DM address is a member's own key. `team watch` on a home where `dms allow` allowed
//! someone posts each DM from an allowed key (NIP-17 kind 14 in a NIP-59 gift wrap) to that team
//! as `<label> (via DM): <text>` with the sender's key in a `dm` tag, once the review service
//! passed it like any team message (this home never screens its own posts, so it screens them first), and sends the team's new
//! delivered messages, this home's own included, to every allowed key as DMs. Only text; nothing
//! older than the first watch with an allowed key is sent either way. On one home a key can DM one
//! team. A bitchat message (plain, with its `bitchat-mid` tag, or a `bitchat1:` private-message
//! packet) gets bitchat's delivery receipt once it is posted, so bitchat shows it delivered.
//! `dms invite` prints the bitchat friend-invite link that adds this address as a named contact.
use super::*;

/// bitchat's default relays for private messages (bitchat/Nostr/NostrRelayManager.swift).
pub const DM_RELAYS: [&str; 4] = ["wss://relay.damus.io", "wss://nos.lol", "wss://relay.primal.net", "wss://offchain.pub"];
/// bitchat shows a plain NIP-17 DM by putting its first 255 characters into a private-message
/// packet whose content may be at most 255 UTF-8 bytes (one length byte); a longer one is cut, and
/// one whose first 255 characters are over 255 bytes is dropped (ViewModels/NostrInboundPipeline
/// `handleStandardNIP17Message`, Protocols/Packets.swift `PrivateMessagePacket`). So a message
/// goes as parts of at most this many UTF-8 bytes plus a `(i/n) ` prefix of at most 10 bytes,
/// and every part stays within 255 bytes.
pub const PART: usize = 245;
/// The most a whole part, prefix included, may take in UTF-8 bytes.
pub const PART_MAX_BYTES: usize = 255;
/// Messages one allowed key can post to the team per minute; more are dropped.
pub const RATE: u32 = 20;
/// A label is what the team sees in front of a DM: 1–40 characters.
pub const LABEL_MAX: usize = 40;
/// NIP-59 gift wraps carry a created_at up to two days in the past.
const WRAP_LOOKBACK: u64 = 3 * 86400;
const POLL: Duration = Duration::from_secs(4);
/// Longest wait for one DM relay publish.
const PUBLISH_WAIT: Duration = Duration::from_secs(10);
/// After the first relay takes a DM, how long the others get to answer before the next step.
const PUBLISH_GRACE: Duration = Duration::from_millis(500);
/// Posted rumor ids kept for dedupe across restarts (the subscription re-reads three days).
const SEEN_MAX: usize = 20_000;
/// Gift wraps already looked at in this run (one wrap arrives once per relay).
const WRAPS_SEEN_MAX: usize = 50_000;
/// Gift wraps waiting between the relay listener and the loop, and DMs waiting for the team relay;
/// more are dropped and counted in the log.
const QUEUE: usize = 1024;
/// Team messages older than this are not sent to phones; sent and relayed ids are kept twice as long.
pub const OUT_WINDOW: u64 = 86400;
/// With nobody allowed, how often the watch checks again (without connecting to the DM relays).
const IDLE_CHECK: Duration = Duration::from_secs(30);
/// After the review service was unavailable, how long a queued DM waits before it is asked again.
const REVIEW_RETRY: u64 = 30;
/// The longest wait for one review when the home sets none (`watch` sets its own).
const DM_REVIEW_WAIT: Duration = Duration::from_secs(60);
/// How often the DM side reads a team's member list at most, for the names phones see.
const ROSTER_RETRY: u64 = 60;
/// The longest bitchat message id that gets a delivery receipt (bitchat's are UUIDs).
const MID_MAX: usize = 64;
/// The largest bitchat packet payload this side unpacks (a private message is under 600 bytes).
const PACKET_MAX: usize = 4096;

/// `team/dms.json`: per team channel, allowed keys (hex) and their labels.
#[derive(Serialize, Deserialize, Default)]
pub struct Allowed {
    #[serde(default)]
    pub teams: BTreeMap<String, BTreeMap<String, String>>,
}

/// `team/dms-<channel>.json`: the first run's time and the DMs already posted.
#[derive(Serialize, Deserialize, Default)]
pub struct Progress {
    /// Messages (either way) created before the first run are never sent.
    pub since: u64,
    /// No DM created before this is posted: one second past the newest rumor time ever dropped
    /// from `seen`, so a forgotten id can never be posted again.
    #[serde(default)]
    pub floor: u64,
    /// Rumor ids posted to the team with their rumor times, oldest first.
    #[serde(default)]
    pub seen: Vec<(String, u64)>,
    #[serde(skip)]
    ids: BTreeSet<String>,
    /// Team messages already sent to phones, with their times.
    #[serde(default)]
    pub forwarded: BTreeMap<String, u64>,
    /// Team posts this home made from a DM: the key that sent the DM and when, so it is not sent
    /// back to them.
    #[serde(default)]
    pub relayed: BTreeMap<String, (String, u64)>,
}
impl Progress {
    pub fn posted(&self, id: &str) -> bool {
        self.ids.contains(id)
    }
    /// Record a posted rumor id and its rumor time, keeping the newest [`SEEN_MAX`].
    pub fn mark_posted(&mut self, id: String, at: u64) {
        self.ids.insert(id.clone());
        self.seen.push((id, at));
        if self.seen.len() > SEEN_MAX {
            let drop = self.seen.len() - SEEN_MAX;
            for (old, old_at) in self.seen.drain(..drop) {
                self.ids.remove(&old);
                self.floor = self.floor.max(old_at.saturating_add(1));
            }
        }
    }
    /// The oldest rumor time a DM may have: after the first run, after every forgotten id, and
    /// at most [`WRAP_LOOKBACK`] before the newest DM posted, so a restart re-reads days, not the
    /// whole history.
    /// Forget sent and relayed ids older than twice [`OUT_WINDOW`]; true when any went.
    pub fn prune(&mut self, now_secs: u64) -> bool {
        let keep = now_secs.saturating_sub(2 * OUT_WINDOW);
        let before = self.forwarded.len() + self.relayed.len();
        self.forwarded.retain(|_, at| *at >= keep);
        self.relayed.retain(|_, (_, at)| *at >= keep);
        before != self.forwarded.len() + self.relayed.len()
    }
    pub fn dm_floor(&self) -> u64 {
        let newest = self.seen.iter().map(|(_, at)| *at).max().unwrap_or(0);
        self.since.max(self.floor).max(newest.saturating_sub(WRAP_LOOKBACK))
    }
}

/// Why a DM was not posted.
#[derive(Debug, PartialEq)]
pub enum Dropped {
    NotADm,
    Forged,
    Old,
    Empty,
    NotAllowed,
    RateLimited(String),
    /// A bitchat packet (delivery or read receipt, "favorited" notice): not text for the team.
    Packet,
}

/// A label shown to the team: 1–40 characters, no controls or invisible format characters.
pub fn validate_label(label: &str) -> Result<()> {
    let n = label.chars().count();
    if n == 0 || n > LABEL_MAX || display_text(label) != label || label.trim() != label {
        return Err(format!("a label is 1–{LABEL_MAX} printable characters without leading or trailing spaces").into());
    }
    Ok(())
}

/// The team post for one DM: the label the member chose, then the text, cut to the team limit.
/// Every line after the first starts with `> `, so a DM cannot fake a line from another sender.
pub fn team_text(label: &str, text: &str) -> Option<String> {
    let text = text.trim();
    if text.is_empty() {
        return None;
    }
    let body = text.lines().collect::<Vec<_>>().join("\n> ");
    Some(format!("{label} (via DM): {body}").chars().take(8000).collect())
}

/// How a team message reads on a phone: the sender's member name (their profile name, from the
/// last member list read), or the start of their key when it has none.
pub fn phone_text(name: Option<&str>, from_hex: &str, text: &str) -> String {
    let who = match name {
        Some(n) => display_text(n),
        None => short(from_hex).to_owned(),
    };
    format!("{who}: {text}")
}

/// One message as DM parts of at most [`PART`] UTF-8 bytes plus a `(i/n) ` prefix, cut between
/// characters, at a space where there is one in the second half of the part.
pub fn dm_parts(text: &str) -> Vec<String> {
    let mut parts = vec![];
    let mut rest = text;
    while rest.len() > PART {
        let mut end = PART;
        while !rest.is_char_boundary(end) {
            end -= 1;
        }
        let cut = rest[..end].rfind(' ').filter(|i| *i >= PART / 2).unwrap_or(end);
        parts.push(rest[..cut].to_owned());
        rest = rest[cut..].trim_start_matches(' ');
    }
    parts.push(rest.to_owned());
    let n = parts.len();
    if n == 1 {
        return parts;
    }
    parts.into_iter().enumerate().map(|(i, p)| format!("({}/{n}) {p}", i + 1)).collect()
}

/// At most [`RATE`] posts per key per minute.
#[derive(Default)]
pub struct RateLimit {
    window: BTreeMap<String, (u64, u32)>,
}
impl RateLimit {
    pub fn admit(&mut self, key: &str, now_secs: u64) -> bool {
        let minute = now_secs / 60;
        let slot = self.window.entry(key.to_owned()).or_insert((minute, 0));
        if slot.0 != minute {
            *slot = (minute, 0);
        }
        slot.1 += 1;
        slot.1 <= RATE
    }
}

/// One opened DM.
#[derive(Debug, PartialEq)]
pub struct Dm {
    pub sender: PublicKey,
    /// The rumor id.
    pub id: EventId,
    /// The rumor time.
    pub at: u64,
    pub text: String,
    /// bitchat's id for the message, to which its delivery receipt refers.
    pub mid: Option<String>,
}

/// A bitchat packet in a `bitchat1:` DM (base64url, BitFoundation/BinaryProtocol.swift): an
/// encrypted-type (0x11) packet's payload. v1 and v2 headers, an optional recipient, a v2 route
/// and a zlib-compressed payload are read; padding after the payload is ignored.
pub fn bitchat_payload(packet: &str) -> Option<Vec<u8>> {
    use base64::Engine;
    // a packet is a little over its payload: anything far larger is not decoded at all
    if packet.len() > PACKET_MAX * 2 {
        return None;
    }
    let packet = packet.trim_end_matches('=').replace('+', "-").replace('/', "_");
    let data = base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(packet).ok()?;
    let number = |b: &[u8]| b.iter().fold(0usize, |n, x| n << 8 | *x as usize);
    let (width, mut at) = match data.first()? {
        1 => (2, 14),
        2 => (4, 16),
        _ => return None,
    };
    if *data.get(1)? != 0x11 {
        return None;
    }
    let flags = *data.get(11)?;
    let len = number(data.get(12..12 + width)?);
    at += 8 + if flags & 0x01 != 0 { 8 } else { 0 };
    if width == 4 && flags & 0x08 != 0 {
        at += 1 + 8 * *data.get(at)? as usize;
    }
    let body = data.get(at..at.checked_add(len)?)?;
    if flags & 0x04 == 0 {
        return (body.len() <= PACKET_MAX).then(|| body.to_vec());
    }
    let size = number(body.get(..width)?);
    if size > PACKET_MAX {
        return None;
    }
    // Apple's COMPRESSION_ZLIB is raw deflate
    use std::io::Read;
    let mut out = vec![];
    flate2::read::DeflateDecoder::new(&body[width..]).take(size as u64 + 1).read_to_end(&mut out).ok()?;
    (out.len() == size).then_some(out)
}

/// A bitchat private message (noise payload 0x01, Protocols/Packets.swift `PrivateMessagePacket`:
/// one-byte-length TLVs, 0x00 its id and 0x01 its text): (id, text).
pub fn bitchat_message(payload: &[u8]) -> Option<(String, String)> {
    let (&kind, mut rest) = payload.split_first()?;
    if kind != 0x01 {
        return None;
    }
    let (mut mid, mut text) = (None, None);
    // a single byte left after the last entry is ignored, as bitchat's reader does
    // (`allowTrailingHeaderRemainder`)
    while rest.len() >= 2 {
        let len = rest[1] as usize;
        let value = String::from_utf8(rest.get(2..2 + len)?.to_vec()).ok()?;
        match rest[0] {
            0x00 => mid = Some(value),
            0x01 => text = Some(value),
            _ => return None,
        }
        rest = &rest[2 + len..];
    }
    Some((mid?, text?))
}

/// bitchat's delivery receipt for its message `mid`, sent as a DM's text: a `bitchat1:` packet
/// (v1, type 0x11, no recipient) whose payload is 0x03 and the id, as bitchat's
/// `NostrEmbeddedBitChat.encodeAckForNostrNoRecipient` builds it. bitchat then shows ✓✓.
pub fn bitchat_delivered(mid: &str, sender: &PublicKey, now_ms: u64) -> String {
    use base64::Engine;
    let payload_len = 1 + mid.len() as u16;
    let mut p = vec![1u8, 0x11, 7];
    p.extend(now_ms.to_be_bytes());
    p.push(0);
    p.extend(payload_len.to_be_bytes());
    p.extend(&sender.to_bytes()[..8]);
    p.push(0x03);
    p.extend(mid.as_bytes());
    format!("bitchat1:{}", base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(p))
}

/// The longest legacy envelope this side opens (a seal inside a wrap of one private message).
const LEGACY_MAX: usize = 64 * 1024;

/// Open one of bitchat's legacy private envelopes (`v2:` + base64url(nonce24 || ciphertext ||
/// tag16), Nostr/NostrProtocol.swift `decryptRawBytes`): XChaCha20-Poly1305, no associated data,
/// under HKDF-SHA256(no salt, info "nip44-v2") of the 33-byte compressed ECDH point between
/// `keys` and `peer`. The point's parity is not known from an x-only key, so both are tried.
pub fn open_legacy_v2(keys: &Keys, peer: &PublicKey, content: &str) -> Option<String> {
    use base64::Engine;
    use chacha20poly1305::aead::{Aead, KeyInit};
    use nostr_sdk::nostr::hashes::{Hash, HashEngine, hmac, sha256};
    if content.len() > LEGACY_MAX {
        return None;
    }
    let encoded = content.strip_prefix("v2:")?.trim_end_matches('=').replace('+', "-").replace('/', "_");
    let data = base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(encoded).ok()?;
    if data.len() <= 24 + 16 {
        return None;
    }
    let (nonce, sealed) = data.split_at(24);
    let even = peer.xonly().ok()?.public_key(nostr_sdk::nostr::secp256k1::Parity::Even);
    let point = nostr_sdk::nostr::secp256k1::ecdh::shared_secret_point(&even, keys.secret_key());
    let hmac = |key: &[u8], parts: &[&[u8]]| {
        let mut e = hmac::HmacEngine::<sha256::Hash>::new(key);
        for p in parts {
            e.input(p);
        }
        hmac::Hmac::<sha256::Hash>::from_engine(e).to_byte_array()
    };
    [0x02u8, 0x03].into_iter().find_map(|parity| {
        let prk = hmac(&[], &[&[parity], &point[..32]]);
        let key = hmac(&prk, &[b"nip44-v2", &[1]]);
        let cipher = chacha20poly1305::XChaCha20Poly1305::new(&key.into());
        let plain = cipher.decrypt(chacha20poly1305::XNonce::from_slice(nonce), sealed).ok()?;
        String::from_utf8(plain).ok()
    })
}

/// A legacy rumor read by its fields: bitchat's `id` on it is not the NIP-01 hash, so it is left
/// out and computed again.
fn legacy_rumor(json: &str) -> Option<UnsignedEvent> {
    let v: serde_json::Value = serde_json::from_str(json).ok()?;
    let tags: Vec<Vec<String>> = serde_json::from_value(v.get("tags")?.clone()).ok()?;
    Some(UnsignedEvent::new(
        PublicKey::from_hex(v.get("pubkey")?.as_str()?).ok()?,
        Timestamp::from(v.get("created_at")?.as_u64()?),
        Kind::from(u16::try_from(v.get("kind")?.as_u64()?).ok()?),
        tags.into_iter().map(Tag::parse).collect::<std::result::Result<Vec<_>, _>>().ok()?,
        v.get("content")?.as_str()?,
    ))
}

/// A gift wrap in bitchat's legacy format (a new bitchat contact's first messages, until it hears
/// back in the standard one): the seal's signer and the rumor, with NIP-59's checks (wrap addressed
/// only to this key, seal signed, untagged, legacy too, rumor by the seal's signer).
fn open_legacy(keys: &Keys, wrap: &Event) -> std::result::Result<(PublicKey, UnsignedEvent), Dropped> {
    let me = keys.public_key().to_hex();
    let addressed = wrap.tags.iter().map(|t| t.as_slice().to_vec()).collect::<Vec<_>>() == vec![vec!["p".to_owned(), me.clone()]];
    if !addressed || wrap.verify().is_err() {
        return Err(Dropped::NotADm);
    }
    let seal = open_legacy_v2(keys, &wrap.pubkey, &wrap.content).ok_or(Dropped::NotADm)?;
    let seal = Event::from_json(seal).map_err(|_| Dropped::NotADm)?;
    if seal.kind != Kind::Seal || !seal.tags.is_empty() || !seal.content.starts_with("v2:") {
        return Err(Dropped::NotADm);
    }
    seal.verify().map_err(|_| Dropped::Forged)?;
    let rumor = open_legacy_v2(keys, &seal.pubkey, &seal.content).ok_or(Dropped::NotADm)?;
    let rumor = legacy_rumor(&rumor).ok_or(Dropped::NotADm)?;
    let tags_ok = rumor.tags.is_empty() || rumor.tags.iter().map(|t| t.as_slice().to_vec()).collect::<Vec<_>>() == vec![vec!["p".to_owned(), me]];
    if rumor.pubkey != seal.pubkey {
        return Err(Dropped::Forged);
    }
    if !tags_ok {
        return Err(Dropped::NotADm);
    }
    Ok((seal.pubkey, rumor))
}

/// Open one gift wrap addressed to `keys`: a NIP-17 DM (kind 14) whose rumor author is the key that
/// signed the seal, created at or after `since`. A bitchat private-message packet opens to its
/// text; any other bitchat packet (a receipt) is [`Dropped::Packet`].
pub async fn open_dm(keys: &Keys, wrap: &Event, since: u64) -> std::result::Result<Dm, Dropped> {
    use nostr_sdk::nostr::nips::nip59::{Error as WrapError, UnwrappedGift};
    let (sender, mut rumor) = if wrap.content.starts_with("v2:") {
        open_legacy(keys, wrap)?
    } else {
        let gift = UnwrappedGift::from_gift_wrap(keys, wrap).await.map_err(|e| match e {
            WrapError::SenderMismatch => Dropped::Forged,
            _ => Dropped::NotADm,
        })?;
        (gift.sender, gift.rumor)
    };
    if rumor.kind != Kind::PrivateDirectMessage {
        return Err(Dropped::NotADm);
    }
    // Checked by the unwrap as well; kept so the rule does not depend on the library.
    if rumor.pubkey != sender {
        return Err(Dropped::Forged);
    }
    if rumor.created_at.as_secs() < since {
        return Err(Dropped::Old);
    }
    let id = rumor.id();
    let mut mid = rumor.tags.iter().find_map(|t| match t.as_slice() {
        [name, mid, ..] if name == "bitchat-mid" => Some(mid.clone()),
        _ => None,
    });
    let mut text = rumor.content;
    if let Some(packet) = text.strip_prefix("bitchat1:") {
        let (m, t) = bitchat_payload(packet).and_then(|p| bitchat_message(&p)).ok_or(Dropped::Packet)?;
        (mid, text) = (Some(m), t);
    }
    // bitchat's own notices, which bitchat itself never shows as messages
    let notice = text.trim_start();
    if ["[FAVORITED]:", "[UNFAVORITED]:", "verify:"].iter().any(|p| notice.starts_with(p)) {
        return Err(Dropped::Packet);
    }
    let mid = mid.filter(|m| !m.is_empty() && m.len() <= MID_MAX);
    Ok(Dm { sender, id, at: rumor.created_at.as_secs(), text, mid })
}

/// Whether one opened DM goes to the team, and as what: allowed sender, under the rate limit,
/// not empty. Nothing is recorded for a dropped DM, so a sender allowed later is not shut out.
pub fn admit_dm(
    allowed: Option<&BTreeMap<String, String>>,
    limit: &mut RateLimit,
    sender: &PublicKey,
    text: &str,
    now_secs: u64,
) -> std::result::Result<String, Dropped> {
    let label = allowed.and_then(|m| m.get(&sender.to_hex())).ok_or(Dropped::NotAllowed)?;
    if text.starts_with("bitchat1:") {
        return Err(Dropped::Packet);
    }
    let body = team_text(label, text).ok_or(Dropped::Empty)?;
    if !limit.admit(&sender.to_hex(), now_secs) {
        return Err(Dropped::RateLimited(label.clone()));
    }
    Ok(body)
}

/// The gift wraps for one message to `receiver`, one per part; part i's rumor is dated `at + i` so
/// clients that sort by time show them in order.
pub async fn dm_wraps(keys: &Keys, receiver: PublicKey, text: &str, at: u64) -> Result<Vec<Event>> {
    let mut out = vec![];
    for (i, part) in dm_parts(text).into_iter().enumerate() {
        let rumor = EventBuilder::private_msg_rumor(receiver, part)
            .custom_created_at(Timestamp::from(at + i as u64))
            .build(keys.public_key());
        out.push(EventBuilder::gift_wrap(keys, &receiver, rumor, Vec::<Tag>::new()).await?);
    }
    Ok(out)
}

fn write_private(path: &Path, value: &impl Serialize) -> Result<()> {
    let tmp = path.with_extension("json.tmp");
    let _ = fs::remove_file(&tmp);
    let mut f = OpenOptions::new().write(true).create_new(true).mode(0o600).custom_flags(libc::O_NOFOLLOW).open(&tmp)?;
    f.write_all(serde_json::to_string_pretty(value)?.as_bytes())?;
    f.sync_all()?;
    fs::rename(tmp, path)?;
    Ok(())
}
fn read_or_default<T: for<'de> Deserialize<'de> + Default>(path: &Path) -> Result<T> {
    match fs::read_to_string(path) {
        Ok(s) => Ok(serde_json::from_str(&s)?),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(T::default()),
        Err(e) => Err(e.into()),
    }
}

/// The longest contact name a bitchat invite carries (bitchat `FriendInvite.maxNicknameLength`).
pub const INVITE_NAME_MAX: usize = 32;

/// The two keys a bitchat contact needs next to its npub (a Noise key and a mesh signing key),
/// derived from this home's key so its invite link never changes, a restored home's included. This
/// address never speaks bitchat's Bluetooth mesh or Noise, so they are opaque bytes and no private
/// keys exist for them. bitchat checks only their length and stores them (FriendInvite `parse`,
/// `acceptFriendInvite`); a signing key that is no Ed25519 point would only fail to verify mesh
/// packets this address never sends.
fn invite_ids(keys: &Keys) -> ([u8; 32], [u8; 32]) {
    use nostr_sdk::nostr::hashes::{Hash, sha256};
    let id = |label: &[u8]| sha256::Hash::hash(&[label, &keys.secret_key().to_secret_bytes()].concat()).to_byte_array();
    (id(b"maxplayer team dms invite noise"), id(b"maxplayer team dms invite signing"))
}

/// bitchat's friend-invite link (Services/FriendInvite.swift, version 1) for `keys`'s npub, shown in
/// bitchat as `name`: `noise` and `signing` bound to the npub by a BIP-340 signature over
/// SHA-256("bitchat-invite-v1" || noise || signing). Opening it in bitchat adds a contact that
/// DMs this key.
pub fn bitchat_invite(keys: &Keys, name: &str, noise: &[u8; 32], signing: &[u8; 32]) -> Result<String> {
    use base64::Engine;
    use nostr_sdk::nostr::hashes::{Hash, sha256};
    let b64 = |b: &[u8]| base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(b);
    let digest = sha256::Hash::hash(&[b"bitchat-invite-v1".as_slice(), noise, signing].concat()).to_byte_array();
    // without aux randomness, so the same keys give the same link
    let secp = nostr_sdk::nostr::secp256k1::Secp256k1::new();
    let sig = secp.sign_schnorr_no_aux_rand(&nostr_sdk::nostr::secp256k1::Message::from_digest(digest), &keys.secret_key().keypair(&secp));
    let query = |s: &str| {
        s.bytes()
            .map(|b| if b.is_ascii_alphanumeric() || b"-._~".contains(&b) { (b as char).to_string() } else { format!("%{b:02X}") })
            .collect::<String>()
    };
    Ok(format!(
        "https://bitchat.free/invite?v=1&n={}&k={}&s={}&p={}&b={}",
        query(name),
        b64(noise),
        b64(signing),
        keys.public_key().to_bech32()?,
        b64(sig.as_ref())
    ))
}

/// A DM accepted for a team but not posted yet (the team relay refused or was unreachable).
struct Pending {
    channel: String,
    id: String,
    at: u64,
    sender: String,
    label: String,
    body: String,
    /// bitchat's id for it: a delivery receipt goes back once it is posted.
    mid: Option<String>,
    /// Not asked again before this (the review service was unavailable).
    next_try: u64,
}

/// What the review service said about one DM's team post before it went out.
pub(crate) enum Screened<T = Option<Event>> {
    /// Passed, or review is off for team messages: post it (with its verdict; once posted, its id).
    Post(T),
    /// Refused, or an answer that cannot change by asking again: never posted.
    Refused(String),
    /// The review service was unavailable: ask again later.
    Later(String),
}

/// Sort one review answer for a DM's team post (`subject` is the post's review subject).
pub(crate) fn screened(config: &MaxplayerConfig, relay: &str, subject: &maxplayer_core::review::Subject, answer: std::result::Result<Option<Event>, String>) -> Screened {
    match answer {
        Ok(None) => Screened::Post(None),
        Ok(Some(verdict)) => match review::decide(config, relay, &verdict, subject, None) {
            Ok(Decision::Passed) => Screened::Post(Some(verdict)),
            Ok(Decision::Refused { unsafe_ppm }) => Screened::Refused(format!("refused by review ({unsafe_ppm} ppm unsafe)")),
            Ok(Decision::Error(e)) => Screened::Refused(format!("review error: {e}")),
            Err(e) => Screened::Refused(format!("invalid verdict: {e}")),
        },
        Err(e) if failure_state(&e) == "error" => Screened::Later(e),
        Err(e) => Screened::Refused(e),
    }
}

/// One stored team message, as the DM side sees it.
pub struct TeamRow {
    pub channel: String,
    pub id: String,
    pub author: String,
    pub at: u64,
    pub text: String,
    pub delivered: bool,
    /// The author's member name, when known.
    pub name: Option<String>,
}

/// One team message for phones: who gets it and as what.
#[derive(Debug, PartialEq)]
pub struct Outgoing {
    pub id: String,
    pub at: u64,
    pub to: Vec<String>,
    pub text: String,
}

/// What goes to phones for one team: each delivered message not sent before, from the first run on
/// and at most [`OUT_WINDOW`] old, to every allowed key but the one whose DM it relays. A post this
/// home made from a DM is labelled already and goes as it is; any other carries its sender's name
/// and key. One nobody gets (only its own sender is allowed) is still returned, so it is recorded.
pub fn outgoing(rows: &[&TeamRow], me: &str, allowed: &BTreeMap<String, String>, p: &Progress, now_secs: u64) -> Vec<Outgoing> {
    let from = p.since.max(now_secs.saturating_sub(OUT_WINDOW));
    rows.iter()
        .filter(|r| r.delivered && r.at >= from && !p.forwarded.contains_key(&r.id))
        .map(|r| {
            let origin = p.relayed.get(&r.id).filter(|_| r.author == me).map(|(k, _)| k.as_str());
            Outgoing {
                id: r.id.clone(),
                at: r.at,
                to: allowed.keys().filter(|k| Some(k.as_str()) != origin).cloned().collect(),
                text: match origin {
                    Some(_) => r.text.clone(),
                    None => phone_text(r.name.as_deref(), &r.author, &r.text),
                },
            }
        })
        .collect()
}

impl Home {
    fn dms_allowed(&self) -> Result<Allowed> {
        read_or_default(&self.path("dms.json"))
    }
    fn private_team(&self, team: &str) -> Result<Team> {
        let t = self.load()?.resolve(team)?.clone();
        if t.open {
            return Err("DMs work for private teams only".into());
        }
        Ok(t)
    }
    /// The joined (private) team and its allowed keys with labels.
    pub fn dms_list(&self, team: &str) -> Result<(Team, BTreeMap<String, String>)> {
        let t = self.load()?.resolve(team)?.clone();
        let allowed = self.dms_allowed()?.teams.remove(&t.channel).unwrap_or_default();
        Ok((t, allowed))
    }
    /// Allow `who` (npub or hex) to DM the team; the team sees `label` in front of its messages.
    pub fn dms_allow(&self, team: &str, who: &str, label: &str) -> Result<(Team, PublicKey)> {
        validate_label(label)?;
        let key = PublicKey::parse(who).map_err(|_| "not a public key (npub or hex)")?;
        let _lock = self.lock()?;
        let t = self.private_team(team)?;
        if key == self.keys.public_key() {
            return Err("that is this home's own key".into());
        }
        let mut a = self.dms_allowed()?;
        if let Some((other, _)) = a.teams.iter().find(|(c, keys)| **c != t.channel && keys.contains_key(&key.to_hex())) {
            let name = self.load()?.teams.get(other).map(|o| o.name.clone()).unwrap_or_else(|| other.clone());
            return Err(format!("that key may already DM {}; on one home a key can DM one team (dms deny it there first)", display_text(&name)).into());
        }
        a.teams.entry(t.channel.clone()).or_default().insert(key.to_hex(), label.to_owned());
        write_private(&self.path("dms.json"), &a)?;
        Ok((t, key))
    }
    /// Stop relaying for `who`; false when it was not allowed.
    pub fn dms_deny(&self, team: &str, who: &str) -> Result<(Team, bool)> {
        let key = PublicKey::parse(who).map_err(|_| "not a public key (npub or hex)")?;
        let _lock = self.lock()?;
        let t = self.load()?.resolve(team)?.clone();
        let mut a = self.dms_allowed()?;
        let removed = a.teams.get_mut(&t.channel).is_some_and(|m| m.remove(&key.to_hex()).is_some());
        write_private(&self.path("dms.json"), &a)?;
        Ok((t, removed))
    }
    /// The bitchat invite link for this home's DM address, named `name` (default: the team's own
    /// name, else its label) for the private team `team`.
    pub fn dms_invite(&self, team: &str, name: Option<&str>) -> Result<(Team, String, String)> {
        let t = self.private_team(team)?;
        let name = name.map(str::to_owned).unwrap_or_else(|| t.team_name.clone().unwrap_or_else(|| t.name.clone()));
        if name.trim().is_empty() || name.chars().count() > INVITE_NAME_MAX || display_text(&name) != name {
            return Err(format!("a contact name is 1–{INVITE_NAME_MAX} printable characters").into());
        }
        let (noise, signing) = invite_ids(&self.keys);
        let link = bitchat_invite(&self.keys, &name, &noise, &signing)?;
        Ok((t, name, link))
    }
    /// `team/dms-<channel>.json`, with `since` set on the first run.
    pub fn dms_progress(&self, channel: &str) -> Result<Progress> {
        let mut p: Progress = read_or_default(&self.path(&format!("dms-{channel}.json")))?;
        p.ids = p.seen.iter().map(|(id, _)| id.clone()).collect();
        if p.since == 0 {
            p.since = now();
            self.save_dms_progress(channel, &p)?;
        }
        Ok(p)
    }
    pub fn save_dms_progress(&self, channel: &str, p: &Progress) -> Result<()> {
        write_private(&self.path(&format!("dms-{channel}.json")), p)
    }

    /// Joined private teams on this home with at least one allowed key, and those keys' labels.
    fn dms_active(&self) -> Result<Vec<(Team, BTreeMap<String, String>)>> {
        let state = self.load()?;
        let allowed = self.dms_allowed()?;
        Ok(allowed
            .teams
            .into_iter()
            .filter(|(_, keys)| !keys.is_empty())
            .filter_map(|(channel, keys)| state.teams.get(&channel).filter(|t| !t.open).map(|t| (t.clone(), keys)))
            .collect())
    }
    fn progress_for<'a>(&self, progress: &'a mut BTreeMap<String, Progress>, channel: &str) -> Result<&'a mut Progress> {
        if !progress.contains_key(channel) {
            progress.insert(channel.to_owned(), self.dms_progress(channel)?);
        }
        Ok(progress.get_mut(channel).expect("inserted above"))
    }

    /// The DM side of `team watch`: while a joined private team on this home has allowed keys,
    /// a DM to this home's key from an allowed key is posted to that team, and the team's new
    /// delivered messages go to its allowed keys as DMs, through `relays`. Returns only once
    /// `stopped`; errors are logged and retried with back-off, never ending the watch.
    /// Each team post made from a DM is also put in `wake`, for the watch's `--notify`.
    pub(crate) async fn dms_serve(&self, relays: &[String], wake: &crate::DmWake, stopped: &dyn Fn() -> bool) {
        let mut failures = 0u32;
        while !stopped() {
            let wait = match self.dms_session(relays, wake, stopped).await {
                Ok(()) => {
                    failures = 0;
                    Duration::from_secs(1)
                }
                Err(e) => {
                    failures += 1;
                    maxplayer_core::opline!("team dms: {}", display_text(&e.to_string()));
                    Duration::from_secs((2u64 << failures.min(5)).min(60))
                }
            };
            let until = tokio::time::Instant::now() + wait;
            while tokio::time::Instant::now() < until && !stopped() {
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
        }
    }

    /// One connection to the DM relays, for as long as some team has allowed keys. With none, it
    /// waits [`IDLE_CHECK`] without connecting and returns.
    async fn dms_session(&self, relays: &[String], wake: &crate::DmWake, stopped: &dyn Fn() -> bool) -> Result<()> {
        if self.dms_active()?.is_empty() {
            let until = tokio::time::Instant::now() + IDLE_CHECK;
            while tokio::time::Instant::now() < until && !stopped() {
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
            return Ok(());
        }
        // through the configured HTTP proxy, as the team side connects
        let client = maxplayer_core::relay_transport::client(self.keys.clone());
        for r in relays {
            client.add_relay(r.as_str()).await?;
        }
        client.connect().await;
        let result = self.dms_connected(&client, relays, wake, stopped).await;
        let _ = tokio::time::timeout(CLIENT_SHUTDOWN_WAIT, client.shutdown()).await;
        result
    }

    /// A listener task moves gift wraps from the DM relays into a queue, so a slow team relay or
    /// review never makes the relay pool drop notifications; each DM publish waits at most 10 s.
    async fn dms_connected(&self, client: &Client, relays: &[String], wake: &crate::DmWake, stopped: &dyn Fn() -> bool) -> Result<()> {
        let me = self.keys.public_key();
        let mut progress: BTreeMap<String, Progress> = BTreeMap::new();
        let mut floor = u64::MAX;
        // The subscription's floor covers these teams; when the set changes, reconnect.
        let mut teams: BTreeSet<String> = BTreeSet::new();
        for (t, _) in self.dms_active()? {
            floor = floor.min(self.progress_for(&mut progress, &t.channel)?.dm_floor());
            teams.insert(t.channel);
        }
        // NIP-17 inbox relays, so DM apps that read them know where to send.
        let inbox = EventBuilder::new(Kind::InboxRelays, "")
            .tags(relays.iter().filter_map(|r| Tag::parse(["relay", r.as_str()]).ok()))
            .sign_with_keys(&self.keys)?;
        let listed = publish_dm(client, relays, &inbox).await;
        maxplayer_core::opline!(
            "team dms: DM address {} on {} relay(s); its relay list accepted by {listed} so far",
            me.to_bech32()?,
            relays.len()
        );
        if listed == 0 {
            maxplayer_core::opline!("team dms: no DM relay answered: DMs cannot arrive until one does (check the network or HTTPS_PROXY)");
        }
        for (t, _) in self.dms_active()? {
            match self.dms_invite(&t.channel, None) {
                Ok((_, name, link)) => maxplayer_core::opline!("team dms: bitchat invite for {}: {link}", display_text(&name)),
                Err(e) => maxplayer_core::opline!("team dms: no bitchat invite for {}: {}", display_text(&t.name), display_text(&e.to_string())),
            }
        }

        let lost = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
        let (tx, mut rx) = tokio::sync::mpsc::channel::<Event>(QUEUE);
        let mut notes = client.notifications();
        let lost_in_listener = lost.clone();
        let listener = tokio::spawn(async move {
            use std::sync::atomic::Ordering::Relaxed;
            let lost = lost_in_listener;
            let mut wraps_seen: BTreeSet<EventId> = BTreeSet::new();
            loop {
                match notes.recv().await {
                    Ok(RelayPoolNotification::Event { event, .. }) if event.kind == Kind::GiftWrap => {
                        if wraps_seen.len() >= WRAPS_SEEN_MAX {
                            wraps_seen.clear();
                        }
                        if wraps_seen.insert(event.id) && tx.try_send(*event).is_err() {
                            lost.fetch_add(1, Relaxed);
                        }
                    }
                    Ok(RelayPoolNotification::Shutdown) => return,
                    Ok(_) => {}
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(n)) => {
                        lost.fetch_add(n, Relaxed);
                    }
                    Err(_) => return,
                }
            }
        });
        let filter = Filter::new().kind(Kind::GiftWrap).pubkey(me).since(Timestamp::from(floor.saturating_sub(WRAP_LOOKBACK)));
        let result = async {
            client.subscribe(filter, None).await?;
            let mut limit = RateLimit::default();
            let mut pending: Vec<Pending> = vec![];
            let mut tick = tokio::time::interval(POLL);
            // The store as last scanned: the team side is only read again once it changed.
            let mut scanned = None;
            let mut roster_tried = 0;
            loop {
                tokio::select! {
                    wrap = rx.recv() => {
                        let Some(wrap) = wrap else { return Err("the DM relay listener stopped".into()) };
                        let Dm { sender, id, at, text, mid } = match open_dm(&self.keys, &wrap, 0).await {
                            Ok(dm) => dm,
                            Err(Dropped::Forged) => {
                                maxplayer_core::opline!("team dms: dropped a DM whose seal and rumor authors differ");
                                continue;
                            }
                            Err(Dropped::NotADm) => {
                                // so a format this side does not read is never dropped silently
                                maxplayer_core::opline!(
                                    "team dms: dropped gift wrap {}: it does not open as a DM to this key (wrapped by {})",
                                    short(&wrap.id.to_hex()),
                                    short(&wrap.pubkey.to_hex())
                                );
                                continue;
                            }
                            Err(_) => continue,
                        };
                        let from = sender.to_hex();
                        let active = self.dms_active()?;
                        let Some((t, labels)) = active.iter().find(|(_, keys)| keys.contains_key(&from)) else {
                            maxplayer_core::opline!("team dms: dropped a DM from {} (not allowed)", short(&from));
                            continue;
                        };
                        let p = self.progress_for(&mut progress, &t.channel)?;
                        let id = id.to_hex();
                        if at < p.dm_floor() || p.posted(&id) || pending.iter().any(|q| q.id == id) {
                            continue;
                        }
                        match admit_dm(Some(labels), &mut limit, &sender, &text, now()) {
                            Ok(_) if pending.len() >= QUEUE => {
                                lost.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                            }
                            Ok(body) => pending.push(Pending { channel: t.channel.clone(), id, at, sender: from.clone(), label: labels[&from].clone(), body, mid, next_try: 0 }),
                            Err(Dropped::RateLimited(l)) => maxplayer_core::opline!("team dms: dropped a DM from {} (over {RATE} a minute)", display_text(&l)),
                            Err(_) => {}
                        }
                        self.post_pending(client, relays, wake, &mut pending, &mut progress).await?;
                    }
                    _ = tick.tick() => {
                        if stopped() {
                            return Ok(());
                        }
                        let dropped = lost.swap(0, std::sync::atomic::Ordering::Relaxed);
                        if dropped > 0 {
                            maxplayer_core::opline!("team dms: dropped {dropped} DM(s): the queue was full (the team relay is slow or down)");
                        }
                        self.post_pending(client, relays, wake, &mut pending, &mut progress).await?;
                        let active = self.dms_active()?;
                        if pending.is_empty() && active.iter().map(|(t, _)| &t.channel).ne(teams.iter()) {
                            // A team gained or lost its allowed keys; its DMs may be older than
                            // this subscription's floor, so subscribe again.
                            return Ok(());
                        }
                        let now_store = self.store_signature();
                        if now_store != scanned {
                            self.dms_forward(client, relays, &active, &mut progress, &mut roster_tried).await?;
                            scanned = now_store;
                        }
                    }
                }
            }
        }
        .await;
        listener.abort();
        result
    }

    /// Send each team's new delivered messages to its allowed keys (see [`outgoing`]). A message is
    /// recorded as sent before its DMs go out: a relay that refuses one is logged, not retried.
    async fn dms_forward(
        &self,
        client: &Client,
        relays: &[String],
        active: &[(Team, BTreeMap<String, String>)],
        progress: &mut BTreeMap<String, Progress>,
        roster_tried: &mut u64,
    ) -> Result<()> {
        let me = self.me();
        // Senders' member names for phones: the member list is read as `inbox` reads it (a sender
        // it does not list, or a list older than a day), at most once a minute.
        if now() >= *roster_tried + ROSTER_RETRY {
            let due = self.rosters_due(&self.load()?)?;
            if due.iter().any(|c| active.iter().any(|(t, _)| &t.channel == c)) {
                *roster_tried = now();
                match self.connected_with_key().await {
                    Ok((team_client, key)) => {
                        self.refresh_rosters(&team_client, key.as_deref()).await;
                        let _ = tokio::time::timeout(CLIENT_SHUTDOWN_WAIT, team_client.shutdown()).await;
                    }
                    Err(e) => maxplayer_core::opline!("team dms: member names not read: {}", display_text(&e.to_string())),
                }
            }
        }
        let rows: Vec<TeamRow> = {
            let _lock = self.lock_async().await?;
            let state = self.load()?;
            self.stored()?
                .into_iter()
                .filter(|s| active.iter().any(|(t, _)| t.channel == s.channel))
                .map(|s| {
                    let author = s.event.pubkey.to_hex();
                    TeamRow {
                        delivered: self.status(&state, &s) == Status::Delivered,
                        name: state.member_name(&s.channel, &author).map(str::to_owned),
                        id: s.event.id.to_hex(),
                        at: s.event.created_at.as_secs(),
                        text: s.event.content.clone(),
                        channel: s.channel,
                        author,
                    }
                })
                .collect()
        };
        for (t, allowed) in active {
            let p = self.progress_for(progress, &t.channel)?;
            let team_rows: Vec<&TeamRow> = rows.iter().filter(|r| r.channel == t.channel).collect();
            let out = outgoing(&team_rows, &me, allowed, p, now());
            if p.prune(now()) {
                self.save_dms_progress(&t.channel, p)?;
            }
            for o in out {
                // Recorded before it goes out, so a restart never sends it twice.
                p.forwarded.insert(o.id, o.at);
                self.save_dms_progress(&t.channel, p)?;
                for key in o.to {
                    let Ok(receiver) = PublicKey::from_hex(&key) else { continue };
                    let wraps = match dm_wraps(&self.keys, receiver, &o.text, now()).await {
                        Ok(w) => w,
                        Err(e) => {
                            maxplayer_core::opline!("team dms: could not wrap a DM for {}: {e}", short(&key));
                            continue;
                        }
                    };
                    let mut accepted = vec![];
                    for w in &wraps {
                        accepted.push(publish_dm(client, relays, w).await);
                    }
                    let sent = accepted.iter().filter(|n| **n > 0).count();
                    let fewest = accepted.iter().min().copied().unwrap_or(0);
                    maxplayer_core::opline!(
                        "team dms: DM -> {} ({sent}/{} part(s) sent; each on at least {fewest} of {} relays so far)",
                        short(&key),
                        wraps.len(),
                        relays.len()
                    );
                }
            }
        }
        Ok(())
    }
    /// Size and change time of the message log and team state: what the team side's view of
    /// delivered messages depends on.
    fn store_signature(&self) -> Option<Vec<(u64, std::time::SystemTime)>> {
        ["messages.jsonl", "state.json"]
            .iter()
            .map(|f| fs::metadata(self.path(f)).and_then(|m| Ok((m.len(), m.modified()?))).ok())
            .collect()
    }

    /// Post queued DMs to their teams in order: each team post (with its sender's key in a `dm`
    /// tag) is screened by the review service first, as other members screen it, since this home
    /// does not screen its own posts. A refused one is never posted and gets no receipt; while the
    /// service is unavailable the queue waits [`REVIEW_RETRY`]. Each posted one gets bitchat's
    /// delivery receipt, and its team goes in `wake`. Stops at the first failure and keeps the rest
    /// queued.
    async fn post_pending(
        &self,
        client: &Client,
        relays: &[String],
        wake: &crate::DmWake,
        pending: &mut Vec<Pending>,
        progress: &mut BTreeMap<String, Progress>,
    ) -> Result<()> {
        if pending.first().is_none_or(|q| q.next_try > now()) {
            return Ok(());
        }
        let team = match self.connect().await {
            Ok(c) => c,
            Err(e) => {
                maxplayer_core::opline!("team dms: could not reach the team relay (will retry): {}", display_text(&e.to_string()));
                return Ok(());
            }
        };
        let mut done = 0;
        for q in pending.iter_mut() {
            let posted = match self.screen_and_post(&team, q).await {
                Ok(Screened::Post(id)) => id,
                Ok(Screened::Refused(why)) => {
                    maxplayer_core::opline!("team dms: a DM from {} was not posted: {}", display_text(&q.label), display_text(&why));
                    let p = self.progress_for(progress, &q.channel)?;
                    p.mark_posted(q.id.clone(), q.at.min(now()));
                    self.save_dms_progress(&q.channel, p)?;
                    done += 1;
                    continue;
                }
                Ok(Screened::Later(why)) => {
                    maxplayer_core::opline!("team dms: review unavailable for a DM from {} (will retry): {}", display_text(&q.label), display_text(&why));
                    q.next_try = now() + REVIEW_RETRY;
                    break;
                }
                Err(e) => {
                    maxplayer_core::opline!(
                        "team dms: could not post a DM from {} to the team (will retry): {}",
                        display_text(&q.label),
                        display_text(&e.to_string())
                    );
                    break;
                }
            };
            let event_id = posted;
            maxplayer_core::opline!("team dms: team <- {}", display_text(&q.label));
            let p = self.progress_for(progress, &q.channel)?;
            // a phone clock in the future must not move the floor past real time
            p.mark_posted(q.id.clone(), q.at.min(now()));
            p.relayed.insert(event_id, (q.sender.clone(), now()));
            self.save_dms_progress(&q.channel, p)?;
            done += 1;
            if let Ok(mut w) = wake.lock() {
                *w = Some(q.channel.clone());
            }
            if let (Some(mid), Ok(to)) = (&q.mid, PublicKey::from_hex(&q.sender)) {
                self.send_receipt(client, relays, to, mid).await;
            }
        }
        let _ = tokio::time::timeout(CLIENT_SHUTDOWN_WAIT, team.shutdown()).await;
        pending.drain(..done);
        Ok(())
    }

    /// Sign one DM's team post, have it screened ([`screened`]) and, when it passes, publish and
    /// store it: Post(its id), or why it was not posted.
    async fn screen_and_post(&self, team: &Client, q: &Pending) -> Result<Screened<String>> {
        validate_text(&q.body)?;
        let event = EventBuilder::new(Kind::Custom(9), q.body.as_str())
            .tags([Tag::parse(["h", q.channel.as_str()])?, Tag::parse(["dm", q.sender.as_str()])?])
            .sign_with_keys(&self.keys)?;
        let request = review::Request::message(event.clone()).map_err(|e| e.to_string())?;
        let check = review::check(&self.config, &self.relay, team, &self.keys, &request, &q.sender);
        let answer = tokio::time::timeout(self.review_wait.unwrap_or(DM_REVIEW_WAIT), check)
            .await
            .unwrap_or_else(|_| Err("review timed out".into()));
        let verdict = match screened(&self.config, &self.relay, &request.subject, answer) {
            Screened::Post(v) => v,
            Screened::Refused(why) => return Ok(Screened::Refused(why)),
            Screened::Later(why) => return Ok(Screened::Later(why)),
        };
        let out = tokio::time::timeout(PUBLISH_WAIT, team.send_event(&event)).await.map_err(|_| "the team relay did not answer")??;
        if out.success.is_empty() {
            let why = out.failed.values().next().cloned().unwrap_or_else(|| "refused".into());
            return Err(format!("relay refused: {}", display_text(&why)).into());
        }
        // Posted: from here on it counts as posted, never as a retry that would post it twice. A
        // busy store only delays it here; the team side stores it as it comes back from the relay.
        let stored = async {
            let _lock = self.lock_async().await?;
            self.append(&Stored { channel: q.channel.clone(), event: event.clone(), verdict, error: None })
        };
        if let Err(e) = stored.await {
            maxplayer_core::opline!("team dms: posted a DM from {}; stored from the relay instead ({})", display_text(&q.label), display_text(&e.to_string()));
        }
        Ok(Screened::Post(event.id.to_hex()))
    }

    /// bitchat's delivery receipt for message `mid` to `to`; a failure is logged, not retried.
    async fn send_receipt(&self, client: &Client, relays: &[String], to: PublicKey, mid: &str) {
        let text = bitchat_delivered(mid, &self.keys.public_key(), now() * 1000);
        let rumor = EventBuilder::private_msg_rumor(to, text).build(self.keys.public_key());
        match EventBuilder::gift_wrap(&self.keys, &to, rumor, Vec::<Tag>::new()).await {
            Ok(wrap) => {
                let n = publish_dm(client, relays, &wrap).await;
                maxplayer_core::opline!("team dms: delivered receipt -> {} (on {n} of {} relays so far)", short(&to.to_hex()), relays.len());
            }
            Err(e) => maxplayer_core::opline!("team dms: could not wrap a receipt for {}: {e}", short(&to.to_hex())),
        }
    }
}

/// Publish one gift wrap to every DM relay at once and return as soon as one took it (after
/// [`PUBLISH_GRACE`] for the others to answer), or when all failed: an unreachable relay delays
/// nothing. Relays still trying finish in the background, each within [`PUBLISH_WAIT`]. How many
/// had taken it on return.
pub(crate) async fn publish_dm(client: &Client, relays: &[String], wrap: &Event) -> usize {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    for r in relays {
        let (client, relay, wrap, tx) = (client.clone(), r.clone(), wrap.clone(), tx.clone());
        tokio::spawn(async move {
            let ok = matches!(
                tokio::time::timeout(PUBLISH_WAIT, client.send_event_to([relay.as_str()], &wrap)).await,
                Ok(Ok(out)) if !out.success.is_empty()
            );
            let _ = tx.send(ok);
        });
    }
    drop(tx);
    let mut accepted = 0;
    let mut until: Option<tokio::time::Instant> = None;
    loop {
        let next = match until {
            None => rx.recv().await,
            Some(t) => tokio::time::timeout_at(t, rx.recv()).await.ok().flatten(),
        };
        match next {
            Some(true) => {
                accepted += 1;
                until.get_or_insert_with(|| tokio::time::Instant::now() + PUBLISH_GRACE);
            }
            Some(false) => {}
            None => return accepted,
        }
    }
}

#[cfg(test)]
#[path = "dms_tests.rs"]
mod tests;
