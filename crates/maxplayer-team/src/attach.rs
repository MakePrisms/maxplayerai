//! Team attachments in the client (`docs/specs/team-attachment-send-fetch.md`): sending files with a
//! message (§2), showing them in `inbox` and `log` (§3), fetching them after screening (§4, §5.6),
//! and the reader's own per-team attachment trust (§5.8).
use super::*;
use maxplayer_core::team_attachments::{self as ta, Class, Imeta};

/// Appended to every result that lists attachments (§3).
pub const UNTRUSTED_ATTACHMENTS: &str = "attachment file names and types are chosen by the sender; an attachment is \
screened when it is fetched, and screening lowers the risk but does not remove it";
/// Sender-chosen `filename` and `mime` are cut to this many characters wherever they are shown.
const SHOWN_CHARS: usize = 80;
const TIMEOUT_REASON: &str =
    "no screening verdict yet (the content service may not screen attachments yet); try again later";

/// A reader's trust in one team's attachments (§5.8). Local only; no entry is `screen`.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Default)]
#[serde(rename_all = "lowercase")]
pub enum Trust {
    /// Every attachment needs a passing (or accepted) screening verdict before it is downloaded.
    #[default]
    Screen,
    /// No screening in this team: every allowed attachment is downloaded, labelled `trusted`.
    Trust,
}
impl Trust {
    pub fn as_str(self) -> &'static str {
        match self {
            Trust::Screen => "screen",
            Trust::Trust => "trust",
        }
    }
    pub fn parse(value: &str) -> Result<Self> {
        match value {
            "screen" => Ok(Trust::Screen),
            "trust" => Ok(Trust::Trust),
            _ => Err("--attachments takes screen or trust".into()),
        }
    }
    /// What the mode means for an agent reading a fetch result (§5.8).
    pub fn note(self) -> &'static str {
        match self {
            Trust::Screen => "attachments are screened before they are downloaded; a held-back attachment means: ask your \
human; only they decide whether to accept it (maxplayer team accept-verdict)",
            Trust::Trust => "your human trusts this team; attachments are not screened",
        }
    }
}

/// An attachment's screening state as the journal shows it (§3, §5.6).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Screening {
    /// `unchecked`, `passed`, `refused`, `unscreenable`, `accepted`, `review_off` or `trusted`.
    pub state: &'static str,
    pub verdict: Option<String>,
    pub unsafe_ppm: Option<u32>,
    pub error_code: Option<String>,
}
impl Screening {
    fn plain(state: &'static str) -> Self {
        Self { state, verdict: None, unsafe_ppm: None, error_code: None }
    }
    /// The readable words for a state (§3).
    pub fn words(state: &str) -> &'static str {
        match state {
            "passed" => "passed",
            "refused" => "refused",
            "unscreenable" => "cannot be screened",
            "accepted" => "accepted",
            "review_off" => "review off",
            "trusted" => "not screened (team trusted)",
            _ => "screened when fetched",
        }
    }
    /// Downloadable without asking the reviewer.
    fn clears(&self) -> bool {
        matches!(self.state, "passed" | "accepted" | "review_off" | "trusted")
    }
    /// A final answer for this blob: no new request (§5.1).
    fn final_verdict(&self) -> bool {
        matches!(self.state, "passed" | "refused" | "accepted" | "unscreenable")
    }
}

/// One attachment of a delivered message, as `inbox`, `log` and `fetch` show it (§3).
#[derive(Serialize, Clone, Debug)]
pub struct Attachment {
    /// 1-based, in tag order; what `fetch <team> <id> <index>` takes.
    pub index: usize,
    /// `image`, `video`, `audio`, `file`, or `invalid` for an entry that breaks the §3 rules.
    #[serde(rename = "type")]
    pub kind: String,
    pub mime: Option<String>,
    pub size: Option<u64>,
    pub sha256: Option<String>,
    pub filename: Option<String>,
    pub dim: Option<String>,
    /// Whether the team's setting includes the type, as last read from the relay; null when it was
    /// never read.
    pub allowed: Option<bool>,
    pub screening: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub verdict: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unsafe_ppm: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error_code: Option<String>,
    #[serde(skip)]
    pub imeta: Option<Imeta>,
}

/// Sender-chosen text cut for showing; escaping is the renderer's (`display_text`/`display_json`).
fn cut(s: &str) -> String {
    s.chars().take(SHOWN_CHARS).collect()
}

/// One file `send` attached.
#[derive(Serialize, Clone, Debug)]
pub struct SentFile {
    #[serde(rename = "type")]
    pub kind: String,
    pub mime: String,
    pub size: u64,
    pub sha256: String,
    pub filename: String,
}
/// What `send` posted.
#[derive(Serialize, Clone, Debug)]
pub struct Sent {
    pub id: String,
    pub attachments: Vec<SentFile>,
}

/// One downloaded attachment.
#[derive(Serialize, Clone, Debug)]
pub struct FetchedFile {
    pub index: usize,
    pub path: String,
    #[serde(rename = "type")]
    pub kind: String,
    /// The MIME the bytes were re-sniffed as.
    pub mime: String,
    pub size: u64,
    pub sha256: String,
    pub filename: Option<String>,
    pub screening: String,
    pub verdict: Option<String>,
}
/// One attachment not downloaded, and why.
#[derive(Serialize, Clone, Debug)]
pub struct Held {
    pub index: usize,
    pub sha256: Option<String>,
    pub screening: String,
    pub verdict: Option<String>,
    pub reason: String,
}
/// What `fetch` did.
#[derive(Clone, Debug)]
pub struct Fetched {
    pub label: String,
    pub message: String,
    pub trust: Trust,
    pub files: Vec<FetchedFile>,
    pub held: Vec<Held>,
}
impl Fetched {
    /// The §4.7 JSON, with the reader's trust mode and what it means.
    pub fn json(&self) -> serde_json::Value {
        serde_json::json!({
            "team": self.label,
            "message": self.message,
            "files": self.files,
            "held": self.held,
            "trust": self.trust.as_str(),
            "trust_note": self.trust.note(),
            "untrusted": UNTRUSTED_ATTACHMENTS,
        })
    }
}

/// One attachment on its way through `fetch`.
struct Item {
    index: usize,
    imeta: Imeta,
    screening: Screening,
    subject: Option<review::Request>,
}

impl State {
    /// The reader's attachment trust for a team; no entry is `screen`.
    pub fn trust(&self, channel: &str) -> Trust {
        self.attachment_trust.get(channel).copied().unwrap_or_default()
    }
    /// Everything kept for a team that leaves local state (`leave`, `delete`, a removal).
    pub(crate) fn forget_team(&mut self, channel: &str) {
        self.teams.remove(channel);
        self.cursors.remove(channel);
        self.rosters.remove(channel);
        self.attachment_trust.remove(channel);
        self.attachment_settings.remove(channel);
    }
}

impl Home {
    /// The relay origin media is served from: the relay's own unless a test or deployment set
    /// [`Home::media_origin`].
    fn media(&self) -> Result<String> {
        match &self.media_origin {
            Some(origin) => Ok(origin.trim_end_matches('/').to_owned()),
            None => ta::media_origin(&self.relay).ok_or_else(|| "relay URL has no media origin".into()),
        }
    }
    /// An HTTP client whose requests end by [`Home::sync_deadline`] when there is one.
    fn http(&self) -> Result<reqwest::Client> {
        let left = self.sync_deadline.map(|d| d.saturating_duration_since(std::time::Instant::now()).max(Duration::from_millis(100)));
        Ok(blossom::http_client(left)?)
    }

    /// `trust <team> --attachments screen|trust` (§5.8): the reader's own setting, kept locally.
    pub fn set_trust(&self, team: &str, trust: Trust) -> Result<Team> {
        let _lock = self.lock()?;
        let mut state = self.load()?;
        let t = state.resolve(team)?.clone();
        match trust {
            Trust::Screen => state.attachment_trust.remove(&t.channel),
            Trust::Trust => state.attachment_trust.insert(t.channel.clone(), Trust::Trust),
        };
        self.save(&state)?;
        Ok(t)
    }
    /// Tests in the `maxplayer` crate: record a joined private team locally, without a relay.
    #[doc(hidden)]
    pub fn join_local_for_tests(&self, channel: &str, name: &str) {
        let _lock = self.lock().expect("lock");
        let mut state = self.load().expect("state");
        let team = Team { name: name.into(), channel: channel.into(), creator: "ab".repeat(32), open: false, team_name: None };
        state.teams.insert(channel.into(), team);
        self.save(&state).expect("save");
    }
    /// `trust <team>`: the current setting.
    pub fn trust(&self, team: &str) -> Result<(Team, Trust)> {
        let state = self.load()?;
        let t = state.resolve(team)?.clone();
        let trust = state.trust(&t.channel);
        Ok((t, trust))
    }

    /// Decide a stored attachment verdict against the current config (§5.6). `Err`: the verdict
    /// does not verify or is not bound to the blob, and is never used.
    fn judge(&self, state: &State, verdict: &Event, subject: &maxplayer_core::review::Subject) -> std::result::Result<Screening, String> {
        let id = verdict.id.to_hex();
        let accepted = state.accepted.get(&subject.event).is_some_and(|a| *a == id);
        let with = |state: &'static str| Screening { state, verdict: Some(id.clone()), unsafe_ppm: None, error_code: None };
        Ok(match review::decide(&self.config, &self.relay, verdict, subject, None)? {
            Decision::Passed => with("passed"),
            Decision::Refused { .. } if accepted => with("accepted"),
            Decision::Refused { unsafe_ppm } => Screening { unsafe_ppm: Some(unsafe_ppm), ..with("refused") },
            Decision::Error(code) if review::ACCEPTABLE_ATTACHMENT_ERRORS.contains(&code.as_str()) => {
                if accepted { with("accepted") } else { Screening { error_code: Some(code), ..with("unscreenable") } }
            }
            Decision::Error(code) => Screening { error_code: Some(code), ..with("unchecked") },
        })
    }

    /// The screening state the journal shows for one attachment, without asking anyone (§3).
    pub fn screening(&self, state: &State, s: &Stored, sha256: &str) -> Screening {
        let author = s.event.pubkey.to_hex();
        if author == self.me() {
            return Screening::plain("review_off");
        }
        match self.config.review.enabled(maxplayer_core::kinds::TEAM_ATTACHMENT_SUBJECT_KIND, &author) {
            Ok(false) => return Screening::plain("review_off"),
            Ok(true) => {}
            Err(_) => return Screening::plain("unchecked"),
        }
        if state.trust(&s.channel) == Trust::Trust {
            return Screening::plain("trusted");
        }
        let Ok(request) = review::Request::attachment(s.event.clone(), sha256) else {
            return Screening::plain("unchecked");
        };
        if let Some(verdict) = state.attachment_verdicts.get(&request.subject.event)
            && let Ok(screening) = self.judge(state, verdict, &request.subject)
        {
            return screening;
        }
        if state.trusted_fetches.contains(&request.subject.event) {
            return Screening::plain("trusted");
        }
        Screening::plain("unchecked")
    }

    /// Every `imeta` of a delivered message, in tag order, as `inbox`, `log` and `fetch` show it.
    pub fn attachments(&self, state: &State, s: &Stored) -> Vec<Attachment> {
        let setting = state.attachment_settings.get(&s.channel);
        ta::imetas(&s.event, &self.relay)
            .into_iter()
            .enumerate()
            .map(|(i, imeta)| match imeta {
                Ok(m) => {
                    let kind = m.class().as_str();
                    let screening = self.screening(state, s, &m.sha256);
                    Attachment {
                        index: i + 1,
                        kind: kind.into(),
                        mime: Some(cut(&m.mime)),
                        size: Some(m.size),
                        sha256: Some(m.sha256.clone()),
                        filename: m.filename.as_deref().map(cut),
                        dim: m.dim.as_deref().map(cut),
                        allowed: setting.map(|s| match s {
                            Some(types) => types.iter().any(|t| t == kind),
                            // Written by older versions for a 39000 without the tag: the default.
                            None => DEFAULT_ATTACHMENT_TYPES.contains(&kind),
                        }),
                        screening: screening.state.into(),
                        verdict: screening.verdict,
                        unsafe_ppm: screening.unsafe_ppm,
                        error_code: screening.error_code,
                        imeta: Some(m),
                    }
                }
                Err(()) => Attachment {
                    index: i + 1,
                    kind: "invalid".into(),
                    mime: None,
                    size: None,
                    sha256: None,
                    filename: None,
                    dim: None,
                    allowed: Some(false),
                    screening: "unchecked".into(),
                    verdict: None,
                    unsafe_ppm: None,
                    error_code: None,
                    imeta: None,
                },
            })
            .collect()
    }

    /// Keep every joined private team's attachment setting from the relay's signed metadata, for
    /// `allowed` in `inbox` and `log`. Best effort: one read, skipped without the relay's key or
    /// past the deadline.
    pub(crate) async fn read_settings(&self, client: &Client, state: &mut State, relay_key: Option<&str>) {
        let Some(author) = relay_key.and_then(|k| PublicKey::from_hex(k).ok()) else { return };
        let channels: Vec<String> = state.teams.values().filter(|t| !t.open).map(|t| t.channel.clone()).collect();
        if channels.is_empty() || self.past_deadline() {
            return;
        }
        let filter = Filter::new().kind(Kind::Custom(CHANNEL_METADATA_KIND)).author(author).identifiers(channels.clone());
        let Ok(events) = client.fetch_events(filter, self.read_wait()).await else { return };
        let events: Vec<Event> = events.into_iter().collect();
        for channel in channels {
            if let Some(setting) = team_attachments(&events, &author.to_hex(), &channel) {
                state.attachment_settings.insert(channel, Some(setting));
            }
        }
    }

    /// The refusal for types the team does not accept (§2.3), with the command that enables them.
    fn disabled(label: &str, current: &[String], refused: &[&str]) -> String {
        let suggested: Vec<&str> = ATTACHMENT_TYPES
            .iter()
            .copied()
            .filter(|t| current.iter().any(|c| c == t) || refused.contains(t))
            .collect();
        format!(
            "{} attachments are disabled in team {label}. A team owner or admin can enable them:\n  maxplayer team settings {label} --attachments {}",
            refused.join(" and "),
            suggested.join(",")
        )
    }

    /// Resolve only explicit mentions. Missing profiles can hide a duplicate name, so
    /// require the relay's end-of-stored-events marker, not a timed-out partial read.
    async fn mention_tags(&self, client: &Client, channel: &str, relay_key: &str, mentions: &[&str]) -> Result<Vec<Tag>> {
        use maxplayer_core::seller_node::stored_read::{StoredRead, read_stored};

        let relay = client.relay(&self.relay).await?;
        let read = async |filter| match read_stored(&relay, vec![filter], self.read_wait()).await {
            StoredRead::Complete(events) => Ok(events),
            StoredRead::Incomplete { reason, .. } => Err(format!("could not verify mentions: {reason}")),
        };
        let filter = Filter::new().kind(Kind::Custom(MEMBER_LIST_KIND)).author(PublicKey::from_hex(relay_key)?).identifier(channel);
        let lists = read(filter).await?;
        let list = member_list(&lists, relay_key, channel).ok_or("no signed member list for mentions")?;
        let members: BTreeSet<_> = list.into_iter().map(|(k, _)| k)
            .filter(|k| k != &self.invite_key && k != INVITE_PUBKEY).collect();
        let mut names = BTreeMap::new();
        if mentions.iter().any(|m| PublicKey::parse(m).is_err()) {
            let authors: Vec<_> = members.iter().map(|k| PublicKey::from_hex(k)).collect::<std::result::Result<_, _>>()?;
            for chunk in authors.chunks(PROFILE_AUTHORS_PER_READ) {
                let profiles = read(Filter::new().kind(Kind::Metadata).authors(chunk.to_vec())).await?;
                names.extend(profile_names(&profiles));
            }
        }
        let mut recipients = BTreeSet::new();
        for who in mentions {
            let key = match PublicKey::parse(who) {
                Ok(key) => key.to_hex(),
                Err(_) => {
                    let mut matches = names.iter().filter(|(_, name)| name.eq_ignore_ascii_case(who));
                    let (key, _) = matches.next().ok_or("unknown mention; use a team member's npub")?;
                    if matches.next().is_some() {
                        return Err("ambiguous mention; use a team member's npub".into());
                    }
                    key.clone()
                }
            };
            if !members.contains(&key) {
                return Err("mention is not a current team member".into());
            }
            recipients.insert(key);
        }
        recipients.into_iter().map(|key| Ok(Tag::parse(["p", &key])?)).collect()
    }

    /// `send <team> [--attach <path>]... [<text>]` (§2): checks every file locally and against the
    /// team's setting before anything is uploaded, uploads them in order, then posts one message
    /// with an `imeta` per file. Without files, text is required as before.
    pub async fn send_with(&self, team: &str, text: &str, paths: &[PathBuf]) -> Result<Sent> {
        self.send_message(team, text, paths, &[], None).await
    }

    /// Like `send_with`, with explicit Buzz mentions and an optional reply target.
    pub async fn send_message(&self, team: &str, text: &str, paths: &[PathBuf], mentions: &[&str], reply_to: Option<&str>) -> Result<Sent> {
        if paths.len() > ta::MAX_PER_MESSAGE {
            return Err(format!("at most {} files per message", ta::MAX_PER_MESSAGE).into());
        }
        if paths.is_empty() || !text.is_empty() {
            validate_text(text)?;
        }
        let state = self.load()?;
        let t = match state.resolve(team) {
            Ok(t) => t.clone(),
            Err(e) => match state.resolve_dm(team) {
                None => return Err(e),
                Some(dm) => {
                    let dm = dm?;
                    if !paths.is_empty() {
                        return Err("files cannot be sent in a DM yet; send text only".into());
                    }
                    if !mentions.is_empty() {
                        return Err("a DM has no one else to mention; send it without mentions".into());
                    }
                    // A reply in the DM's own channel: text only, no repo, no member list (`open`).
                    Team { name: dm.label(), channel: dm.channel.clone(), creator: dm.peer.clone(), open: true, team_name: None }
                }
            },
        };
        let label = display_text(&t.name);
        let mut tags = vec![Tag::parse(["h", t.channel.as_str()])?];
        if let Some(id) = reply_to {
            let parent = self.find_message(&t.channel, id)?;
            if let Status::Withheld { state, .. } = self.status(&state, &parent) {
                return Err(format!("reply target is withheld ({state})").into());
            }
            if let Some((root, _)) = parent.thread() {
                tags.push(Tag::parse(["e", &root, "", "root"])?);
            }
            tags.push(Tag::parse(["e", &parent.event.id.to_hex(), "", "reply"])?);
        }
        let owned: Vec<PathBuf> = paths.to_vec();
        let locals = tokio::task::spawn_blocking(move || owned.iter().map(|p| blossom::inspect(p)).collect::<std::result::Result<Vec<_>, String>>())
            .await??;
        if locals.iter().any(|l| l.class == Class::Audio) {
            return Err("audio attachments are not supported yet".into());
        }
        let (client, relay_key) = self.connected_with_key().await?;
        let result = async {
            let mut setting = None;
            if !locals.is_empty() {
                let key = relay_key.as_deref().ok_or("could not read the relay's key, so the team's attachment setting is unknown")?;
                setting = Some(self.attachments_on(&client, &t.channel, key).await?);
                if let Some(types) = &setting {
                    let mut refused: Vec<&str> = locals.iter().map(|l| l.class.as_str()).filter(|c| !types.iter().any(|t| t == c)).collect();
                    refused.dedup();
                    if !refused.is_empty() {
                        let mut ordered: Vec<&str> = ATTACHMENT_TYPES.iter().copied().filter(|t| refused.contains(t)).collect();
                        ordered.dedup();
                        return Err(Self::disabled(&label, types, &ordered).into());
                    }
                }
            }
            let http = self.http()?;
            let origin = self.media()?;
            if !mentions.is_empty() {
                if t.open {
                    return Err("an open channel has no members to mention".into());
                }
                let key = relay_key.as_deref().ok_or("could not verify mentions without the relay's key")?;
                tags.extend(self.mention_tags(&client, &t.channel, key, mentions).await?);
            }
            let mut sent = vec![];
            for local in &locals {
                if self.past_deadline() {
                    return Err("ran out of time; not sent".into());
                }
                let d = blossom::upload(&http, &origin, &self.keys, &self.relay, local).await?;
                let class = Class::of_mime(&d.mime);
                if let Some(types) = &setting
                    && !types.iter().any(|t| t == class.as_str())
                {
                    return Err(Self::disabled(&label, types, &[class.as_str()]).into());
                }
                if class == Class::Audio {
                    return Err("audio attachments are not supported yet".into());
                }
                let mut fields = vec![("url", d.url.clone()), ("m", d.mime.clone()), ("x", d.sha256.clone()), ("size", d.size.to_string())];
                if let Some(dim) = &d.dim {
                    fields.push(("dim", dim.clone()));
                }
                if let Some(blurhash) = &d.blurhash {
                    fields.push(("blurhash", blurhash.clone()));
                }
                if let Some(thumb) = blossom::local_thumb(&d, &self.relay) {
                    fields.push(("thumb", thumb));
                }
                if let (Class::Video, Some(duration)) = (class, d.duration) {
                    fields.push(("duration", duration.to_string()));
                }
                fields.push(("filename", local.filename.clone()));
                tags.push(ta::imeta_tag(&fields)?);
                sent.push(SentFile { kind: class.as_str().into(), mime: d.mime, size: d.size, sha256: d.sha256, filename: local.filename.clone() });
            }
            if self.past_deadline() {
                return Err("ran out of time; not sent".into());
            }
            let event = EventBuilder::new(Kind::Custom(9), text).allow_self_tagging().tags(tags).sign_with_keys(&self.keys)?;
            review::message_repo(&event).map_err(|e| format!("message not sent: {e}"))?;
            let out = client.send_event(&event).await?;
            if out.success.is_empty() {
                let why = out.failed.values().next().cloned().unwrap_or_else(|| "refused".into());
                let mut message = format!("relay refused: {}", display_text(&why));
                if why.starts_with("restricted:") && why.contains("attachment") {
                    let types: Vec<String> = setting.clone().flatten_types();
                    let wanted: Vec<&str> =
                        ATTACHMENT_TYPES.iter().copied().filter(|t| sent.iter().any(|f| f.kind == *t)).collect();
                    message.push('\n');
                    message.push_str(&Self::disabled(&label, &types, &wanted));
                }
                return Err(message.into());
            }
            Ok::<_, Box<dyn std::error::Error + Send + Sync>>((event, sent))
        }
        .await;
        close(client).await;
        let (event, sent) = result?;
        let _lock = self.lock()?;
        self.append(&Stored { channel: t.channel, event: event.clone(), verdict: None, error: None })?;
        Ok(Sent { id: event.id.to_hex(), attachments: sent })
    }

    /// A stored message of `channel` by full id, or by a unique prefix of at least 8 characters.
    fn find_message(&self, channel: &str, id: &str) -> Result<Stored> {
        let hits: Vec<Stored> = self
            .stored()?
            .into_iter()
            .filter(|s| s.channel == channel && (s.event.id.to_hex() == id || (id.len() >= 8 && s.event.id.to_hex().starts_with(id))))
            .collect();
        match hits.len() {
            1 => Ok(hits.into_iter().next().expect("one")),
            0 => Err("no such message in this team (run `maxplayer team inbox` first)".into()),
            _ => Err("several messages match; use the full id".into()),
        }
    }

    /// `fetch <team> <message id> [<index>] [--out <dir>]` (§4): up to 4 attachments of one
    /// delivered message, each allowed by the team's current setting and screened (§5.6) before its
    /// bytes are downloaded, verified and placed. An attachment that does not clear is held back
    /// with the reason; the others are still fetched.
    pub async fn fetch(&self, team: &str, message: &str, index: Option<usize>, out: Option<&Path>) -> Result<Fetched> {
        let state = self.load()?;
        let channel = self.channel_of(&state, team)?;
        let label = self.label(&state, &channel);
        let s = self.find_message(&channel, message)?;
        let message = s.event.id.to_hex();
        if let Status::Withheld { state: st, .. } = self.status(&state, &s) {
            return Err(format!("message is withheld ({st})").into());
        }
        let all = ta::imetas(&s.event, &self.relay);
        if all.is_empty() {
            return Err("this message has no attachments".into());
        }
        let picked: Vec<(usize, std::result::Result<Imeta, ()>)> = match index {
            Some(i) if (1..=all.len()).contains(&i) => vec![(i, all[i - 1].clone())],
            Some(_) => return Err(format!("this message has {} attachment(s); <index> is 1 to {}", all.len(), all.len()).into()),
            None if all.len() > ta::MAX_PER_MESSAGE => {
                return Err(format!(
                    "this message has {} attachments; fetch takes at most {} at once, so name one with <index> (1 to {})",
                    all.len(),
                    ta::MAX_PER_MESSAGE,
                    all.len()
                )
                .into())
            }
            None => all.into_iter().enumerate().map(|(i, m)| (i + 1, m)).collect(),
        };
        let mut held = vec![];
        let mut seen = BTreeSet::new();
        let mut items = vec![];
        for (i, imeta) in picked {
            match imeta {
                Err(()) => held.push(Held {
                    index: i,
                    sha256: None,
                    screening: "unchecked".into(),
                    verdict: None,
                    reason: format!("attachment {i} is invalid and cannot be fetched"),
                }),
                Ok(m) => {
                    if seen.insert(m.sha256.clone()) {
                        items.push(Item { index: i, imeta: m, screening: Screening::plain("unchecked"), subject: None });
                    }
                }
            }
        }
        if items.iter().map(|i| i.imeta.size).sum::<u64>() > ta::MAX_FETCH_BYTES {
            return Err("these attachments are over 500 MB together; fetch them one at a time with <index>".into());
        }
        let (client, relay_key) = self.connected_with_key().await?;
        let screened = self.screen_items(&client, relay_key.as_deref(), &s, &label, &message, &mut items, &mut held).await;
        close(client).await;
        let trust = screened?;
        // Download what cleared, one at a time.
        let mut files = vec![];
        let mut trusted = vec![];
        if !items.is_empty() {
            let dir = blossom::destination_dir(&self.root.join("team"), &channel, out)?;
            let http = self.http()?;
            let origin = self.media()?;
            for item in items {
                if self.past_deadline() {
                    held.push(Held { index: item.index, sha256: Some(item.imeta.sha256.clone()), screening: item.screening.state.into(), verdict: item.screening.verdict.clone(), reason: "ran out of time; not downloaded".into() });
                    continue;
                }
                match blossom::download(&http, &origin, &self.keys, &self.relay, &item.imeta, &dir).await {
                    Ok(placed) => {
                        if item.screening.state == "trusted"
                            && let Some(subject) = &item.subject
                        {
                            trusted.push(subject.subject.event.clone());
                        }
                        files.push(FetchedFile {
                            index: item.index,
                            path: placed.path.to_string_lossy().into_owned(),
                            kind: item.imeta.class().as_str().into(),
                            mime: placed.mime,
                            size: item.imeta.size,
                            sha256: item.imeta.sha256.clone(),
                            filename: item.imeta.filename.as_deref().map(cut),
                            screening: item.screening.state.into(),
                            verdict: item.screening.verdict,
                        });
                    }
                    Err(e) => held.push(Held {
                        index: item.index,
                        sha256: Some(item.imeta.sha256.clone()),
                        screening: item.screening.state.into(),
                        verdict: item.screening.verdict,
                        reason: format!("attachment {}: {e}", item.index),
                    }),
                }
            }
        }
        if !trusted.is_empty() {
            let _lock = self.lock()?;
            let mut state = self.load()?;
            state.trusted_fetches.extend(trusted);
            self.save(&state)?;
        }
        held.sort_by_key(|h| h.index);
        Ok(Fetched { label, message, trust, files, held })
    }

    /// The setting check and screening for `fetch` (§4.3, §4.4), under the state lock: drops from
    /// `items` every attachment that does not clear, adding it to `held`. Returns the reader's trust
    /// mode for the team.
    #[allow(clippy::too_many_arguments)]
    async fn screen_items(
        &self,
        client: &Client,
        relay_key: Option<&str>,
        s: &Stored,
        label: &str,
        message: &str,
        items: &mut Vec<Item>,
        held: &mut Vec<Held>,
    ) -> Result<Trust> {
        let key = relay_key.ok_or("could not read the relay's key, so the team's attachment setting is unknown")?;
        // Read at fetch time, never cached (§4.3).
        let setting = self.attachments_on(client, &s.channel, key).await?;
        // The home lock is held only while the journal is read and written, never across the
        // reviewer wait: `inbox`, `send`, `watch` and `accept-verdict` on this home go on meanwhile.
        let lock = self.lock()?;
        let mut state = self.load()?;
        state.attachment_settings.insert(s.channel.clone(), Some(setting.clone()));
        let trust = state.trust(&s.channel);
        let author = s.event.pubkey.to_hex();
        let mut keep = vec![];
        let mut ask = vec![];
        for mut item in std::mem::take(items) {
            let kind = item.imeta.class().as_str();
            let hold = |item: &Item, screening: &Screening, reason: String| Held {
                index: item.index,
                sha256: Some(item.imeta.sha256.clone()),
                screening: screening.state.into(),
                verdict: screening.verdict.clone(),
                reason,
            };
            if !setting.iter().any(|t| t == kind) {
                held.push(hold(&item, &item.screening, format!("{kind} attachments are disabled in team {label}")));
                continue;
            }
            let request = match review::Request::attachment(s.event.clone(), &item.imeta.sha256) {
                Ok(r) => r,
                Err(e) => {
                    held.push(hold(&item, &item.screening, format!("attachment {}: {e}", item.index)));
                    continue;
                }
            };
            item.screening = self.screening(&state, s, &item.imeta.sha256);
            item.subject = Some(request.clone());
            if item.screening.state == "trusted" && trust != Trust::Trust {
                // History only: a trusted fetch is never a verdict (§5.8).
                item.screening = Screening::plain("unchecked");
            }
            // Own messages, review off, a trusted team, or a final stored verdict: nothing to ask.
            if author == self.me() || item.screening.state == "review_off" || trust == Trust::Trust || item.screening.final_verdict() {
                keep.push(item);
            } else {
                ask.push(item);
            }
        }
        // Ask for every attachment without a final verdict at once (§4.4).
        let t = now();
        state.review_times.retain(|x| x + REVIEW_WINDOW > t);
        let mut asking = vec![];
        for item in ask {
            if state.review_times.len() >= REVIEW_CAP {
                held.push(Held {
                    index: item.index,
                    sha256: Some(item.imeta.sha256.clone()),
                    screening: "unchecked".into(),
                    verdict: None,
                    reason: "too many reviews in the last 30 minutes; try again later".into(),
                });
                continue;
            }
            state.review_times.push(t);
            asking.push(item);
        }
        self.save(&state)?;
        drop(lock);
        let checks = asking.iter().map(|item| {
            let request = item.subject.as_ref().expect("built above");
            let check = review::check(&self.config, &self.relay, client, &self.keys, request, &author);
            let left = self.sync_deadline.map(|d| d.saturating_duration_since(std::time::Instant::now()));
            async move {
                match left {
                    None => check.await,
                    Some(wait) => tokio::time::timeout(wait, check).await.unwrap_or_else(|_| Err("review: timeout; ran out of time".into())),
                }
            }
        });
        let results = futures_util::future::join_all(checks).await;
        let _lock = self.lock()?;
        // Reloaded: another command may have written the journal during the wait.
        let mut state = self.load()?;
        for (mut item, result) in asking.into_iter().zip(results) {
            let subject = &item.subject.as_ref().expect("built above").subject;
            match result {
                Ok(None) => item.screening = Screening::plain("review_off"),
                Ok(Some(verdict)) => match self.judge(&state, &verdict, subject) {
                    Ok(screening) => {
                        state.attachment_verdicts.insert(subject.event.clone(), verdict);
                        item.screening = screening;
                    }
                    Err(e) => {
                        held.push(Held {
                            index: item.index,
                            sha256: Some(item.imeta.sha256.clone()),
                            screening: "unchecked".into(),
                            verdict: Some(verdict.id.to_hex()),
                            reason: format!("attachment {}: invalid screening verdict ({})", item.index, display_text(&e)),
                        });
                        continue;
                    }
                },
                Err(e) => {
                    let reason = if e.starts_with("review: timeout") {
                        format!("attachment {}: {TIMEOUT_REASON}", item.index)
                    } else {
                        format!("attachment {} was not screened: {}", item.index, display_text(&e))
                    };
                    held.push(Held { index: item.index, sha256: Some(item.imeta.sha256.clone()), screening: "unchecked".into(), verdict: None, reason });
                    continue;
                }
            }
            keep.push(item);
        }
        self.save(&state)?;
        // Only what cleared goes on to download; everything else says why (§5.6).
        let command = |verdict: &str| format!("`maxplayer team accept-verdict {label} {message} {verdict}` overrides");
        let threshold = self.config.review.reject_at_or_above_ppm;
        for item in keep {
            if author == self.me() || item.screening.clears() || (trust == Trust::Trust && item.screening.state != "review_off") {
                let mut item = item;
                if trust == Trust::Trust && author != self.me() && item.screening.state != "review_off" {
                    item.screening = Screening::plain("trusted");
                }
                if author == self.me() {
                    item.screening = Screening::plain("review_off");
                }
                items.push(item);
                continue;
            }
            let i = item.index;
            let sc = &item.screening;
            let verdict = sc.verdict.clone().unwrap_or_default();
            let reason = match sc.state {
                "refused" => format!(
                    "attachment {i} refused: unsafe {} ppm >= threshold {threshold} ppm; verdict {verdict}; {}",
                    sc.unsafe_ppm.unwrap_or_default(),
                    command(&verdict)
                ),
                "unscreenable" => format!(
                    "attachment {i} cannot be screened ({}); verdict {verdict}; {}",
                    sc.error_code.as_deref().unwrap_or("unsupported_input"),
                    command(&verdict)
                ),
                _ => format!("attachment {i} was not screened ({}); try again later", sc.error_code.as_deref().unwrap_or("no verdict")),
            };
            held.push(Held { index: i, sha256: Some(item.imeta.sha256.clone()), screening: sc.state.into(), verdict: sc.verdict.clone(), reason });
        }
        Ok(trust)
    }

    /// `accept-verdict` for an attachment of message `s` (§5.6): a Refused verdict, or an error
    /// verdict with `unsupported_input` or `input_too_large`, stored for one of its attachments.
    /// Returns the subject event to record it under, or None when no attachment verdict has that id.
    pub(crate) fn attachment_accept(&self, state: &State, s: &Stored, verdict: &str) -> Result<Option<String>> {
        for imeta in ta::imetas(&s.event, &self.relay).into_iter().flatten() {
            let Ok(request) = review::Request::attachment(s.event.clone(), &imeta.sha256) else { continue };
            let Some(event) = state.attachment_verdicts.get(&request.subject.event) else { continue };
            if event.id.to_hex() != verdict {
                continue;
            }
            return match review::decide(&self.config, &self.relay, event, &request.subject, None)? {
                Decision::Refused { .. } => Ok(Some(request.subject.event)),
                Decision::Error(code) if review::ACCEPTABLE_ATTACHMENT_ERRORS.contains(&code.as_str()) => Ok(Some(request.subject.event)),
                _ => Err("only a Refused verdict, or an attachment's unsupported_input or input_too_large verdict, can be accepted".into()),
            };
        }
        Ok(None)
    }
}

/// A team's setting as a list (no setting: empty), for the refusal text.
trait FlattenTypes {
    fn flatten_types(self) -> Vec<String>;
}
impl FlattenTypes for Option<Vec<String>> {
    fn flatten_types(self) -> Vec<String> {
        self.unwrap_or_default()
    }
}
