//! An agent can select a verdict, but cannot authorize a coverage gap.
//! Only the operator's offline Ed25519 key can do that.
use super::{
    enrollment::Pin,
    scan::{ResultStatus, Verdict},
};
use crate::home::MaxplayerHome;
use serde_json::Value;
use std::cell::RefCell;

pub const INVALID: &str =
    "review: unscanned confirmation is missing, invalid or not applicable; delivery held";
pub const WARNING: &str =
    "Unscanned files: the operator accepted incomplete coverage. Do not open or run automatically.";

// Scoped to one explicitly invoked collect future. A spawned watcher, a
// concurrent RPC and a direct accept never inherit this selection.
tokio::task_local! {
    static COLLECT: Context;
}
pub struct Context {
    pub job: String,
    pub turn: Option<String>,
    pub selected: Option<String>,
    pub status: RefCell<Option<Value>>,
}

pub async fn scope<T>(ctx: Context, f: impl std::future::Future<Output = T>) -> (T, Option<Value>) {
    COLLECT
        .scope(ctx, async {
            let result = f.await;
            (result, COLLECT.with(|c| c.status.take()))
        })
        .await
}

pub fn report(v: Value) {
    let _ = COLLECT.try_with(|c| c.status.replace(Some(v)));
}

pub fn require_new(home: &MaxplayerHome, job: &str, turn: Option<&str>) -> Result<(), String> {
    if COLLECT.try_with(|c| c.selected.is_some()).unwrap_or(false) {
        if super::enrollment::load(home, job)?.is_none()
            || crate::job_lifecycle::load_accepted_bind(home, turn.unwrap_or(job))
                .map_err(|_| INVALID)?
                .is_some()
        {
            return Err(INVALID.into());
        }
    }
    Ok(())
}

fn challenge(v: &Verdict, id: &str, turn: Option<&str>, amount: u64) -> Result<String, String> {
    let ResultStatus::Unscanned { coverage } = &v.malware else {
        return Err(INVALID.into());
    };
    let proof = v.proof.as_ref().ok_or(INVALID)?;
    let turn = turn.unwrap_or(&v.subject.offer);
    if ![
        turn,
        id,
        &v.subject.offer,
        &v.subject.event,
        &v.buyer,
        &v.request,
        &proof.manifest,
    ]
    .iter()
    .all(|x| super::hex_id(x))
    {
        return Err(INVALID.into());
    }
    Ok(format!(
        "maxplayer/accept-unscanned/1\nAccept incomplete coverage and allow settlement and release.\nbuyer={}\njob={}\nturn_key={}\nresult={}\namount_sats={}\nverdict={}\nrequest={}\nprofile={}\nmanifest={}\nscanned={}/{}\nexpires_unix={}\n",
        v.buyer,
        v.subject.offer,
        turn,
        v.subject.event,
        amount,
        id,
        v.request,
        v.profile.tag(),
        proof.manifest,
        coverage.bytes().filter(|b| *b == b'0').count(),
        proof.files,
        proof.scanned_at.saturating_add(900)
    ))
}

pub fn verify(
    pin: &Pin,
    v: &Verdict,
    id: &str,
    turn: Option<&str>,
    amount: u64,
    signature: &str,
) -> Result<(), String> {
    let key = pin
        .review
        .unscanned_operator_ed25519
        .as_deref()
        .ok_or(INVALID)?;
    let key = hex::decode(key).map_err(|_| INVALID)?;
    let sig = hex::decode(signature).map_err(|_| INVALID)?;
    ring::signature::UnparsedPublicKey::new(&ring::signature::ED25519, key)
        .verify(challenge(v, id, turn, amount)?.as_bytes(), &sig)
        .map_err(|_| INVALID.into())
}

pub fn authorize(
    home: &MaxplayerHome,
    pin: &Pin,
    v: &Verdict,
    id: &str,
    turn: Option<&str>,
    amount: u64,
) -> Result<Option<String>, String> {
    let selected = COLLECT
        .try_with(|c| {
            c.selected
                .as_ref()
                .map(|s| s == id && c.job == v.subject.offer && c.turn.as_deref() == turn)
        })
        .ok()
        .flatten();
    if !matches!(v.malware, ResultStatus::Unscanned { .. }) {
        return if selected.is_none() {
            Ok(None)
        } else {
            Err(INVALID.into())
        };
    }
    let msg = challenge(v, id, turn, amount)?;
    let root = home.root.join("delivery-scans").join("approvals");
    if pin.review.unscanned_operator_ed25519.is_some() {
        super::enrollment::create_once(&root.join(format!("{id}.txt")), msg.as_bytes())?;
    }
    if selected.is_none() {
        return Ok(None);
    }
    if selected != Some(true) {
        return Err(INVALID.into());
    }
    let path = root.join(format!("{id}.sig"));
    let meta = std::fs::symlink_metadata(&path).map_err(|_| INVALID)?;
    if !meta.is_file() || meta.len() != 64 {
        return Err(INVALID.into());
    }
    let sig = hex::encode(std::fs::read(path).map_err(|_| INVALID)?);
    verify(pin, v, id, turn, amount, &sig)?;
    Ok(Some(sig))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::review::{
        ReviewConfig, Subject,
        scan::{Generation, Profile, Proof},
    };
    use ring::signature::{Ed25519KeyPair, KeyPair};

    #[tokio::test]
    async fn operator_consent_is_not_an_id_and_is_exactly_scoped() {
        let tmp = tempfile::tempdir().unwrap();
        let home = crate::home::bootstrap(tmp.path()).unwrap();
        let operator = Ed25519KeyPair::from_seed_unchecked(&[17; 32]).unwrap();
        let id = "11".repeat(32);
        let job = "22".repeat(32);
        let followup = "33".repeat(32);
        let pin = Pin {
            job: job.clone(),
            relay: "wss://invalid.test".into(),
            reviewer: "44".repeat(32),
            private: true,
            review: ReviewConfig {
                unscanned_operator_ed25519: Some(hex::encode(operator.public_key())),
                ..Default::default()
            },
        };
        let mut v = Verdict {
            schema: "delivery-scan/1".into(),
            buyer: "55".repeat(32),
            request: "66".repeat(32),
            subject: Subject {
                offer: job.clone(),
                event: "77".repeat(32),
                kind: crate::kinds::JOB_RESULT_KIND,
                commit: None,
            },
            profile: Profile::Only,
            malware: ResultStatus::Unscanned {
                coverage: "1".into(),
            },
            prompt: None,
            proof: Some(Proof {
                generation: Generation {
                    engine: "1.5.5".into(),
                    definitions: 2,
                    database_at: 900,
                    checked_at: 990,
                },
                scanned_at: 1000,
                manifest: "88".repeat(32),
                files: 1,
                bytes: 27,
            }),
        };
        for (turn, amount) in [(None, 0), (Some(followup.as_str()), 10)] {
            let ctx = || Context {
                job: job.clone(),
                turn: turn.map(str::to_owned),
                selected: Some(id.clone()),
                status: Default::default(),
            };
            let auth = || authorize(&home, &pin, &v, &id, turn, amount);
            assert_eq!(auth().unwrap(), None);
            assert!(scope(ctx(), async { auth() }).await.0.is_err());
            let root = home.root.join("delivery-scans/approvals");
            let text = std::fs::read(root.join(format!("{id}.txt"))).unwrap();
            let path = root.join(format!("{id}.sig"));
            std::fs::write(&path, operator.sign(&text).as_ref()).unwrap();
            assert_eq!(auth().unwrap(), None);
            let sig = scope(ctx(), async { auth() }).await.0.unwrap().unwrap();
            std::fs::remove_file(path).unwrap();
            std::fs::remove_file(root.join(format!("{id}.txt"))).unwrap();
            verify(&pin, &v, &id, turn, amount, &sig).unwrap();
            assert!(verify(&pin, &v, &id, turn, amount + 1, &sig).is_err());
            assert!(verify(&pin, &v, &id, Some(&"99".repeat(32)), amount, &sig).is_err());
            assert!(verify(&pin, &v, &"99".repeat(32), turn, amount, &sig).is_err());
            v.malware = ResultStatus::Detected;
            assert!(verify(&pin, &v, &id, turn, amount, &sig).is_err());
            v.malware = ResultStatus::Unscanned {
                coverage: "1".into(),
            };
        }
    }
}
