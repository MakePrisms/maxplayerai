//! Local, immutable buyer policy. Never infer consent to share a delivery
//! from a seller tag, a later config change, or a reviewer's capabilities.
use super::{ReviewConfig, hex_id};
use crate::home::MaxplayerHome;
use serde::{Deserialize, Serialize};
use std::io::Write;
use std::path::{Path, PathBuf};

#[derive(Serialize, Deserialize, PartialEq, Eq, Debug)]
#[serde(deny_unknown_fields)]
pub(crate) struct Pin {
    pub job: String,
    pub relay: String,
    pub reviewer: String,
    pub review: ReviewConfig,
    pub private: bool,
}
const LOST: &str = "review: delivery scan policy unavailable; restore the original policy";
const CHANGED: &str = "review: protected job requires the original relay and reviewer";

fn locations(home: &MaxplayerHome, id: &str) -> Result<[PathBuf; 2], String> {
    if !hex_id(id) {
        return Err(LOST.into());
    }
    Ok([
        home.root.join("delivery-scans").join(id).join("policy"),
        home.root.join("jobs").join(format!("{id}.scan")),
    ])
}

pub(crate) fn preflight(home: &MaxplayerHome, private: bool) -> Result<(), String> {
    let review = &home.config.review;
    if !review.require_delivery_malware {
        return Ok(());
    }
    review.validate()?;
    let key = review
        .reviewers
        .get(&home.config.relay_url)
        .ok_or(CHANGED)?;
    nostr_sdk::PublicKey::from_hex(key).map_err(|_| CHANGED)?;
    if private
        && &crate::private_content::runtime::Policy::from_home(home)
            .map_err(|_| CHANGED)?
            .service
            != key
    {
        return Err(CHANGED.into());
    }
    Ok(())
}

pub(crate) fn create_once(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let parent = path.parent().ok_or(LOST)?;
    std::fs::create_dir_all(parent).map_err(|_| LOST)?;
    let mut file = tempfile::NamedTempFile::new_in(parent).map_err(|_| LOST)?;
    file.write_all(bytes).map_err(|_| LOST)?;
    file.as_file().sync_all().map_err(|_| LOST)?;
    if let Err(e) = file.persist_noclobber(path) {
        if e.error.kind() != std::io::ErrorKind::AlreadyExists
            || std::fs::read(path).map_err(|_| LOST)? != bytes
        {
            return Err(LOST.into());
        }
    }
    std::fs::File::open(parent)
        .and_then(|p| p.sync_all())
        .map_err(|_| LOST.to_owned())
}

pub(crate) fn enroll(home: &MaxplayerHome, id: &str, private: bool) -> Result<(), String> {
    let review = &home.config.review;
    if !review.require_delivery_malware {
        return Ok(());
    }
    preflight(home, private)?;
    let relay = &home.config.relay_url;
    let pin = Pin {
        job: id.into(),
        relay: relay.clone(),
        reviewer: review.reviewers.get(relay).ok_or(CHANGED)?.clone(),
        review: review.clone(),
        private,
    };
    let bytes = serde_json::to_vec(&pin).map_err(|_| LOST)?;
    let [policy, marker] = locations(home, id)?;
    create_once(&policy, &bytes)?;
    create_once(&marker, super::input_digest(&bytes).as_bytes())
}

pub(crate) fn load(home: &MaxplayerHome, id: &str) -> Result<Option<Pin>, String> {
    let [policy, marker] = locations(home, id)?;
    let exists = |p: &Path| match std::fs::symlink_metadata(p) {
        Ok(meta) if meta.is_file() => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        _ => Err(LOST),
    };
    if !exists(&policy)? && !exists(&marker)? {
        return Ok(None);
    }
    if !exists(&policy)? || !exists(&marker)? {
        return Err(LOST.into());
    }
    let bytes = std::fs::read(policy).map_err(|_| LOST)?;
    if std::fs::read(marker).map_err(|_| LOST)? != super::input_digest(&bytes).as_bytes() {
        return Err(LOST.into());
    }
    let pin: Pin = serde_json::from_slice(&bytes).map_err(|_| LOST)?;
    if pin.job != id
        || !pin.review.require_delivery_malware
        || pin.relay != home.config.relay_url
        || pin.review.reviewers.get(&pin.relay) != Some(&pin.reviewer)
        || home.config.review.reviewers.get(&pin.relay) != Some(&pin.reviewer)
    {
        return Err(CHANGED.into());
    }
    pin.review.validate()?;
    Ok(Some(pin))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn rollback_is_prospective_even_when_prompt_review_is_off() {
        let dir = tempfile::tempdir().unwrap();
        let mut home = crate::home::bootstrap(dir.path()).unwrap();
        let legacy = "01".repeat(32);
        let pinned = "02".repeat(32);
        let after = "03".repeat(32);
        assert!(!home.config.review.require_delivery_malware);
        assert!(
            !toml::from_str::<ReviewConfig>("buyer_delivery = true")
                .unwrap()
                .require_delivery_malware
        );
        enroll(&home, &legacy, false).unwrap();
        assert!(!home.root.join("delivery-scans").exists());
        home.config.review.require_delivery_malware = true;
        home.config.review.buyer_delivery = false;
        enroll(&home, &pinned, false).unwrap();
        assert!(load(&home, &legacy).unwrap().is_none());
        home.config.review.require_delivery_malware = false;
        home.config.review.buyer_delivery = true;
        enroll(&home, &after, false).unwrap();
        assert!(load(&home, &after).unwrap().is_none());
        let policy = load(&home, &pinned).unwrap().unwrap();
        assert!(!policy.review.buyer_delivery);
        assert!(policy.review.require_delivery_malware);
        home.config.review.reviewers.clear();
        assert!(load(&home, &pinned).is_err());
        home.config.review.reviewers = policy.review.reviewers;
        std::fs::remove_file(locations(&home, &pinned).unwrap().first().unwrap()).unwrap();
        assert!(load(&home, &pinned).is_err());
    }
}
