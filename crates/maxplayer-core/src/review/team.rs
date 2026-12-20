//! Maxplayer Team screening (docs/specs/maxplayer-team.md §5): a reader asks the content
//! service to classify one team chat message or one team-repo commit before using it. Same
//! encrypted lane, classifier, threshold and override as private job reviews; the verdict goes
//! only to the requester, and no roster check is made.
use super::*;
use nostr_sdk::prelude::*;

/// Largest team chat event, as JSON (§5 client rules).
pub const MAX_MESSAGE_EVENT_BYTES: usize = 32 * 1024;
/// Chat text bound, the same as `maxplayer-chat`.
pub const MAX_MESSAGE_CHARS: usize = 8000;

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Request {
    pub subject: Subject,
    /// The kind-9 message, inline: the reviewer fetches nothing for it.
    pub message: Option<Event>,
    /// The channel creator, who owns the repo path (`/git/<creator>/<repo id>`).
    pub creator: Option<String>,
}

/// The repo id for a channel UUID: its 32 hex digits, then 32 zeros (§3).
pub fn repo_id(channel: &str) -> Option<String> {
    let id = uuid::Uuid::parse_str(channel).ok()?;
    (id.hyphenated().to_string() == channel).then(|| format!("{}{}", id.simple(), "0".repeat(32)))
}

/// A team chat message's repo id. Kind 9, valid signature, bounded size and text, and exactly
/// one two-element `h` tag holding a canonical lowercase UUID: the relay routes by the first
/// parseable `h` while fan-out matches any, so a second `h` could reach another team. Empty text
/// is allowed only with at least one `imeta` tag (team-attachment-send-fetch.md §5.7).
pub fn message_repo(event: &Event) -> Result<String, String> {
    let chars = event.content.chars().count();
    if event.kind != Kind::Custom(TEAM_MESSAGE_KIND)
        || event.verify().is_err()
        || event.as_json().len() > MAX_MESSAGE_EVENT_BYTES
        || (chars == 0 && !crate::team_attachments::has_imeta(event))
        || chars > MAX_MESSAGE_CHARS
    {
        return Err("invalid_subject".into());
    }
    let h: Vec<_> = event
        .tags
        .iter()
        .filter(|t| t.as_slice().first().map(String::as_str) == Some("h"))
        .collect();
    match h.as_slice() {
        [tag] if tag.as_slice().len() == 2 => {
            repo_id(&tag.as_slice()[1]).ok_or_else(|| "invalid_subject".into())
        }
        _ => Err("invalid_subject".into()),
    }
}

impl Request {
    pub fn message(event: Event) -> Result<Self, String> {
        let repo = message_repo(&event)?;
        Ok(Self {
            subject: Subject {
                offer: repo,
                event: event.id.to_hex(),
                kind: TEAM_MESSAGE_KIND,
                commit: None,
            },
            message: Some(event),
            creator: None,
        })
    }
    /// The screening request for the attachment `sha256` of `event` (§5.3): the message inline,
    /// the blob hash in `commit`, and `event` bound to repo, message and blob.
    pub fn attachment(event: Event, sha256: &str) -> Result<Self, String> {
        let repo = message_repo(&event)?;
        let request = Self {
            subject: Subject {
                event: team_attachment_event(&repo, &event.id.to_hex(), sha256),
                offer: repo,
                kind: TEAM_ATTACHMENT_SUBJECT_KIND,
                commit: Some(sha256.into()),
            },
            message: Some(event),
            creator: None,
        };
        request.check()?;
        Ok(request)
    }
    /// The `imeta` entries of the message that name this attachment's blob, all of which passed
    /// the §3 rules (origin left open; the reviewer re-checks it) and agree on `m` and `size`.
    pub fn attachment_imetas(&self) -> Result<Vec<crate::team_attachments::Imeta>, String> {
        let (Some(message), Some(x)) = (&self.message, &self.subject.commit) else {
            return Err("invalid_subject".into());
        };
        let mut named = Vec::new();
        for entry in crate::team_attachments::imetas_any_origin(message) {
            match entry {
                Ok(imeta) if &imeta.sha256 == x => named.push(imeta),
                Ok(_) => {}
                // An invalid entry may name this blob too; refuse rather than guess.
                Err(()) => {
                    if crate::team_attachments::imeta_names(message, x) {
                        return Err("invalid_subject".into());
                    }
                }
            }
        }
        let first = named.first().ok_or("invalid_subject")?;
        if named.iter().any(|i| i.mime != first.mime || i.size != first.size) {
            return Err("invalid_subject".into());
        }
        Ok(named)
    }
    pub fn commit(repo: &str, creator: &str, commit: &str) -> Result<Self, String> {
        let request = Self {
            subject: Subject {
                offer: repo.into(),
                event: team_commit_event(repo, commit),
                kind: TEAM_COMMIT_SUBJECT_KIND,
                commit: Some(commit.into()),
            },
            message: None,
            creator: Some(creator.into()),
        };
        request.check()?;
        Ok(request)
    }
    fn check(&self) -> Result<(), String> {
        self.subject.validate().map_err(|_| "invalid_subject")?;
        match (self.subject.kind, &self.message, &self.creator) {
            (TEAM_MESSAGE_KIND, Some(m), None)
                if message_repo(m)? == self.subject.offer && m.id.to_hex() == self.subject.event =>
            {
                Ok(())
            }
            (TEAM_COMMIT_SUBJECT_KIND, None, Some(c)) if hex_id(c) => Ok(()),
            (TEAM_ATTACHMENT_SUBJECT_KIND, Some(m), None)
                if message_repo(m)? == self.subject.offer
                    && self.subject.commit.as_deref().is_some_and(|x| {
                        self.subject.event == team_attachment_event(&self.subject.offer, &m.id.to_hex(), x)
                    }) =>
            {
                self.attachment_imetas().map(drop)
            }
            _ => Err("invalid_subject".into()),
        }
    }
    /// Revalidate before any fetch or classifier work. Recipients: the requester only.
    pub fn validate(&self, requester: &PublicKey) -> Result<Vec<String>, String> {
        self.check()?;
        Ok(vec![requester.to_hex()])
    }
    pub fn draft(&self, reviewer: &str) -> Result<EventDraft, String> {
        let mut draft = request_draft(&self.subject, reviewer)?;
        draft.tags.push(TagSpec::new(["visibility", "private"]));
        draft.content = serde_json::to_string(self).map_err(|_| "review: request encoding")?;
        super::private::check_size("request", draft.content.len(), super::private::MAX_MESSAGE)?;
        Ok(draft)
    }
}

/// The content-service reviewer key for `relay`, which must be the configured service key.
fn reviewer(config: &crate::home::MaxplayerConfig, relay: &str) -> Result<PublicKey, String> {
    config.review.validate()?;
    let reviewer = config
        .review
        .reviewers
        .get(relay)
        .ok_or("review: configure the content-service reviewer key for this relay")?;
    if config.privacy.service_pubkey.as_deref() != Some(reviewer.as_str()) {
        return Err("review: team reviewer must be the configured content-service identity".into());
    }
    PublicKey::from_hex(reviewer).map_err(|_| "review: invalid reviewer key".into())
}

/// Direct Buzz uses the encrypted kind-9 contract, not team trust exceptions.
/// No disabled, skipped, overridden or missing verdict may authorize execution.
#[cfg(feature = "acp")]
pub(crate) async fn buzz_pass(
    config: &crate::home::MaxplayerConfig,
    client: &Client,
    signer: &crate::seller_node::signer::SignerHandle,
    event: Event,
) -> Result<(), String> {
    if !config.review.buzz_messages {
        return Err("Buzz screening not authorized".into());
    }
    let relay = &config.relay_url;
    let request = Request::message(event)?;
    let reviewer = reviewer(config, relay)?;
    let transport = super::private::Transport {
        client,
        relay,
        identity: super::private::Identity::Seller(signer),
        draft: &|key| request.draft(key),
        reviewer,
    };
    let mut policy = config.review.clone();
    policy.team_message = true;
    policy.skip_member_pubkeys.clear();
    let pass = wire::check_detailed(
        &transport, &policy, relay, &request.subject, signer.public_key_hex(), false, None,
    ).await?;
    pass.ok_or_else(|| String::from("missing Buzz verdict"))?;
    Ok(())
}

/// Ask for (or reuse) the signed verdict on one team subject on `relay`. `Ok(None)`: review is
/// switched off for it. A refused verdict is returned too: the reader stores the signed event and
/// re-decides it with [`decide`] against its current config (spec §5). Private jobs need not be
/// enabled.
pub async fn check(
    config: &crate::home::MaxplayerConfig,
    relay: &str,
    client: &Client,
    keys: &Keys,
    request: &Request,
    counterparty: &str,
) -> Result<Option<Event>, String> {
    use super::wire::Transport as _;
    if !config.review.enabled(request.subject.kind, counterparty)? {
        return Ok(None);
    }
    let reviewer = reviewer(config, relay)?;
    request
        .validate(&keys.public_key())
        .map_err(|code| reviewer_error(&code))?;
    let draft = |reviewer: &str| request.draft(reviewer);
    let transport = super::private::Transport {
        client,
        relay,
        identity: super::private::Identity::Buyer(keys),
        draft: &draft,
        reviewer,
    };
    let subject = &request.subject;
    let id = match wire::check_detailed(&transport, &config.review, relay, subject, counterparty, false, None).await {
        Ok(Some(pass)) => pass.event_id,
        Ok(None) => return Ok(None),
        Err(e) if e.starts_with(VERDICT_REFUSED_PREFIX) => e
            .split("verdict event ")
            .nth(1)
            .and_then(|rest| rest.get(..64))
            .filter(|id| hex_id(id))
            .ok_or("review: refused verdict without an event id")?
            .to_owned(),
        // An attachment's final error verdict (`unsupported_input`, `input_too_large`) is returned
        // signed, so the journal can keep it and `accept-verdict` can name it
        // (team-attachment-send-fetch.md §5.3). Only one bound to this blob counts: a pre-branch
        // refusal (`rate_limited`, `queue_full`, …) is bound to the request instead, and a
        // retryable error from an earlier attempt must not stand in for this attempt's outcome.
        // With none, this attempt's error stands.
        Err(e) if subject.kind == TEAM_ATTACHMENT_SUBJECT_KIND => {
            let newest = transport
                .fetch(subject, &reviewer)
                .await?
                .into_iter()
                .filter(|ev| {
                    wire::verify(ev, &reviewer, subject).is_ok_and(|r| {
                        r.status == "error"
                            && Some(&r.input_sha256) == subject.commit.as_ref()
                            && r.error_code.as_deref().is_some_and(|c| ACCEPTABLE_ATTACHMENT_ERRORS.contains(&c))
                    })
                })
                .max_by_key(|ev| ev.created_at);
            return newest.map(Some).ok_or(e);
        }
        Err(e) => return Err(e),
    };
    transport
        .fetch(subject, &reviewer)
        .await?
        .into_iter()
        .find(|e| e.id.to_hex() == id)
        .map(Some)
        .ok_or_else(|| "review: verdict event not found".into())
}

/// Error codes a person may accept for one attachment: final for that blob, since a retry gets
/// the same answer (team-attachment-send-fetch.md §5.6).
pub const ACCEPTABLE_ATTACHMENT_ERRORS: &[&str] = &["unsupported_input", "input_too_large"];

/// Re-decide a stored verdict offline against the current config (threshold, reviewer key).
/// `accepted` is a verdict id the reader accepted with `accept-verdict`: it overrides `Refused`
/// for exactly that verdict, and for an attachment also an [`ACCEPTABLE_ATTACHMENT_ERRORS`] error.
/// An attachment verdict must carry the blob's hash as `input_sha256` (§5.4 step 4).
pub fn decide(
    config: &crate::home::MaxplayerConfig,
    relay: &str,
    verdict: &Event,
    subject: &Subject,
    accepted: Option<&str>,
) -> Result<Decision, String> {
    let review = wire::verify(verdict, &reviewer(config, relay)?, subject)?;
    let attachment = subject.kind == TEAM_ATTACHMENT_SUBJECT_KIND;
    if attachment && subject.commit.as_deref() != Some(review.input_sha256.as_str()) {
        return Err("review: verdict is not bound to this attachment's bytes".into());
    }
    let accepted = accepted == Some(verdict.id.to_hex().as_str());
    Ok(match review.decision(subject, config.review.reject_at_or_above_ppm)? {
        Decision::Refused { .. } if accepted => Decision::Passed,
        Decision::Error(code)
            if attachment && accepted && ACCEPTABLE_ATTACHMENT_ERRORS.contains(&code.as_str()) =>
        {
            Decision::Passed
        }
        other => other,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    const CHANNEL: &str = "0b0e5f1c-9d4a-4c3e-8f21-6a7b8c9d0e1f";
    fn message(tags: Vec<Vec<&str>>, text: &str) -> Event {
        let tags: Vec<Tag> = tags.into_iter().map(|t| Tag::parse(t).unwrap()).collect();
        EventBuilder::new(Kind::Custom(9), text)
            .tags(tags)
            .sign_with_keys(&Keys::generate())
            .unwrap()
    }
    #[test]
    fn subjects_bind_team_ids_and_refuse_job_shaped_offers() {
        let repo = repo_id(CHANNEL).unwrap();
        assert_eq!(repo, format!("0b0e5f1c9d4a4c3e8f216a7b8c9d0e1f{}", "0".repeat(32)));
        assert!(repo_id(&CHANNEL.to_uppercase()).is_none());
        let commit = "c".repeat(40);
        let ok = Request::commit(&repo, &"a".repeat(64), &commit).unwrap();
        assert!(ok.validate(&Keys::generate().public_key()).is_ok());
        // A job id in a team request is refused before anything is fetched.
        assert!(Request::commit(&"e".repeat(64), &"a".repeat(64), &commit).is_err());
        // The commit subject's `event` is bound to repo and commit.
        let mut moved = ok.clone();
        moved.subject.commit = Some("d".repeat(40));
        assert!(moved.check().is_err());
        assert_ne!(team_commit_event(&repo, &commit), team_commit_event(&repo, &"d".repeat(40)));
        assert!(Request::commit(&repo, "not-hex", &commit).is_err());
    }
    #[test]
    fn messages_need_one_canonical_h_tag_and_bounded_text() {
        let ok = Request::message(message(vec![vec!["h", CHANNEL]], "hi")).unwrap();
        assert_eq!(ok.subject.offer, repo_id(CHANNEL).unwrap());
        assert!(ok.validate(&Keys::generate().public_key()).is_ok());
        let other = "1b0e5f1c-9d4a-4c3e-8f21-6a7b8c9d0e1f";
        for bad in [
            message(vec![vec!["h", CHANNEL], vec!["h", other]], "hi"),
            message(vec![vec!["h", CHANNEL, "extra"]], "hi"),
            message(vec![vec!["h", &CHANNEL.to_uppercase()]], "hi"),
            message(vec![], "hi"),
            message(vec![vec!["h", CHANNEL]], ""),
            message(vec![vec!["h", CHANNEL]], &"x".repeat(MAX_MESSAGE_CHARS + 1)),
        ] {
            assert!(Request::message(bad).is_err());
        }
        // A message moved to another team's subject is refused.
        let mut moved = ok.clone();
        moved.subject.offer = repo_id(other).unwrap();
        assert!(moved.check().is_err());
        let mut wrong = ok;
        wrong.subject.event = "f".repeat(64);
        assert!(wrong.check().is_err());
    }

    fn imeta(x: &str, mime: &str, size: &str) -> Vec<String> {
        vec![
            "imeta".into(),
            format!("url https://relay.example/media/{x}.png"),
            format!("m {mime}"),
            format!("x {x}"),
            format!("size {size}"),
        ]
    }
    fn signed(tags: Vec<Vec<String>>, text: &str) -> Event {
        let tags: Vec<Tag> = tags.into_iter().map(|t| Tag::parse(t).unwrap()).collect();
        EventBuilder::new(Kind::Custom(9), text).tags(tags).sign_with_keys(&Keys::generate()).unwrap()
    }
    #[test]
    fn empty_text_needs_an_imeta() {
        let x = "a".repeat(64);
        let h = vec!["h".to_string(), CHANNEL.to_string()];
        assert!(message_repo(&signed(vec![h.clone(), imeta(&x, "image/png", "12")], "")).is_ok());
        assert!(message_repo(&signed(vec![h], "")).is_err());
    }
    #[test]
    fn attachment_subjects_bind_repo_message_and_blob() {
        let (x, y) = ("a".repeat(64), "b".repeat(64));
        let h = vec!["h".to_string(), CHANNEL.to_string()];
        let event = signed(vec![h.clone(), imeta(&x, "image/png", "12"), imeta(&x, "image/png", "12")], "");
        let ok = Request::attachment(event.clone(), &x).unwrap();
        assert_eq!(ok.subject.kind, TEAM_ATTACHMENT_SUBJECT_KIND);
        assert_eq!(ok.subject.commit.as_deref(), Some(x.as_str()));
        assert_eq!(ok.subject.event, team_attachment_event(&repo_id(CHANNEL).unwrap(), &event.id.to_hex(), &x));
        assert_eq!(ok.attachment_imetas().unwrap().len(), 2);
        assert!(ok.validate(&Keys::generate().public_key()).is_ok());
        // A blob the message does not name.
        assert!(Request::attachment(event.clone(), &y).is_err());
        // Two entries for one blob that disagree on size.
        let split = signed(vec![h.clone(), imeta(&x, "image/png", "12"), imeta(&x, "image/png", "13")], "hi");
        assert!(Request::attachment(split, &x).is_err());
        // An invalid entry naming the blob.
        let mut bad = imeta(&x, "image/png", "12");
        bad[1] = format!("url https://relay.example/media/{x}.png?q");
        assert!(Request::attachment(signed(vec![h.clone(), bad], "hi"), &x).is_err());
        // The subject moved to another blob or message is refused.
        let mut moved = ok.clone();
        moved.subject.commit = Some(y.clone());
        assert!(moved.check().is_err());
        let other = signed(vec![h, imeta(&x, "image/png", "12")], "other");
        let mut swapped = ok;
        swapped.message = Some(other);
        assert!(swapped.check().is_err());
        // Distinct per message and per blob.
        let repo = repo_id(CHANNEL).unwrap();
        assert_ne!(team_attachment_event(&repo, &"1".repeat(64), &x), team_attachment_event(&repo, &"2".repeat(64), &x));
        assert_ne!(team_attachment_event(&repo, &"1".repeat(64), &x), team_attachment_event(&repo, &"1".repeat(64), &y));
    }
}
