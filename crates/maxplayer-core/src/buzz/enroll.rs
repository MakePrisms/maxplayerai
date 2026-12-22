//! One-time owner sign-in for communities that require it (NIP-FA). Most do not.
use super::{
    Result,
    identity::{self, Credentials},
};
use nostr_sdk::{
    prelude::PublicKey,
    secp256k1::{Message, Secp256k1, schnorr::Signature},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    fs::OpenOptions,
    io::{Read, Write},
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::Path,
};

const INVALID: &str = "invalid Buzz enrollment";
const ENROLLMENT: &str = "buzz-enrollment.json";

// The restricted format is a bare signature. Desktop emits a complete
// four-string NIP-OA tag. Never infer a broader scope by retrying verification.
#[derive(Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub(super) enum OwnerProof {
    Restricted(String),
    Desktop([String; 4]),
}

impl OwnerProof {
    pub(super) fn check_mode(&self, unrestricted: bool) -> Result<()> {
        if matches!(self, Self::Desktop(_)) != unrestricted {
            return Err("owner proof must match --allow-unrestricted-owner (Desktop proof only)");
        }
        Ok(())
    }

    pub(super) fn tag(&self, owner: &str) -> Value {
        match self {
            Self::Restricted(sig) => json!(["auth", owner, "kind=27235", sig]),
            Self::Desktop(tag) => json!(tag),
        }
    }

    pub(super) fn verify(&self, owner: PublicKey, seller: PublicKey) -> Result<()> {
        let (conditions, signature) = match self {
            Self::Restricted(sig) => ("kind=27235", sig),
            Self::Desktop([name, key, scope, sig])
                if name == "auth" && key == &owner.to_hex() && scope.is_empty() =>
            {
                ("", sig)
            }
            _ => return Err(INVALID),
        };
        if owner == seller {
            return Err(INVALID);
        }
        let sig: Signature = signature.parse().map_err(|_| INVALID)?;
        Secp256k1::verification_only()
            .verify_schnorr(
                &sig,
                &owner_message(seller, conditions),
                &owner.xonly().map_err(|_| INVALID)?,
            )
            .map_err(|_| INVALID)
    }
}
fn owner_message(seller: PublicKey, conditions: &str) -> Message {
    Message::from_digest(
        Sha256::digest(format!("nostr:agent-auth:{}:{conditions}", seller.to_hex())).into(),
    )
}

// One-time setup from the operator's vault. Never persist the owner's secret.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Vault {
    owner_signature: OwnerProof,
    seller: String,
    grant: identity::Grant,
}

/// Explicit operator action, separate from accepting terms or joining.
/// Reserve the output before making a potentially irreversible request.
pub async fn enroll(
    home: &Path,
    seller: &str,
    owner: &str,
    input: &[u8],
    unrestricted: bool,
) -> Result<()> {
    let signer = crate::seller_node::signer::existing(home).map_err(|_| INVALID)?;
    if signer.public_key_hex() != seller {
        return Err(INVALID);
    }
    let request = identity::Enrollment::prepare(input, owner, &signer, unrestricted).await?;
    let path = home.join(ENROLLMENT);
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .map_err(|_| "cannot create buzz-enrollment.json; never overwrites")?;
    // After dispatch, never assume the grant was not issued, even after
    // an HTTP error. Keep the reservation to prevent a blind second exchange.
    let vault = request.exchange().await.map_err(|_| "enrollment uncertain; inspect --home/buzz-enrollment.json and check Builderlab grant state before retrying")?;
    file.write_all(&vault)
        .and_then(|_| file.sync_all())
        .map_err(|_| "grant issued but could not save --home/buzz-enrollment.json")
}

fn saved(home: &Path) -> Result<Vault> {
    let input = private_file(home, ENROLLMENT)
        .map_err(|_| "expected private buzz-enrollment.json in seller home")?;
    serde_json::from_slice(&input)
        .map_err(|_| "invalid or incomplete buzz-enrollment.json; check grant state")
}

impl Vault {
    fn credentials(self) -> Credentials {
        Credentials {
            seller: self.seller,
            grant: self.grant,
        }
    }
}

/// Verify the external authorization before opening the browser. Never bind
/// a new owner key or persist the short-lived account session.
pub async fn enroll_browser(
    home: &Path,
    seller: &str,
    owner: &str,
    input: &[u8],
    unrestricted: bool,
) -> Result<()> {
    let key = crate::seller_node::signer::existing_public_key(home).map_err(|_| INVALID)?;
    let human = PublicKey::from_hex(owner).map_err(|_| INVALID)?;
    if key.to_hex() != seller || human.to_hex() != owner {
        return Err(INVALID);
    }
    let proof: OwnerProof =
        serde_json::from_slice(input).map_err(|_| "pipe the JSON owner proof only")?;
    proof.check_mode(unrestricted)?;
    proof.verify(human, key)?;
    if home.join(ENROLLMENT).try_exists().map_err(|_| INVALID)? {
        return Err("existing buzz-enrollment.json; inspect grant before retrying");
    }
    let token = super::login::login().await?;
    let input = serde_json::to_vec(
        &json!({"seller":seller,"owner":owner,"owner_signature":proof,"session_token":token}),
    )
    .map_err(|_| INVALID)?;
    enroll(home, seller, owner, &input, unrestricted).await
}

fn private_file(home: &Path, name: &str) -> Result<Vec<u8>> {
    let f = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(home.join(name))
        .map_err(|_| INVALID)?;
    let meta = f.metadata().map_err(|_| INVALID)?;
    // SAFETY: geteuid has no arguments or preconditions.
    if !meta.is_file()
        || meta.mode() & 0o077 != 0
        || meta.uid() != unsafe { libc::geteuid() }
        || meta.len() > 32768
    {
        return Err(INVALID);
    }
    let mut buf = Vec::new();
    f.take(32769).read_to_end(&mut buf).map_err(|_| INVALID)?;
    if buf.len() > 32768 {
        return Err(INVALID);
    }
    Ok(buf)
}

/// Proof of who owns this seller, for joining a community.
pub(super) struct Owner(Vault);

impl Owner {
    pub(super) fn tag(&self) -> Value {
        self.0.owner_signature.tag(&self.0.grant.owner)
    }
}

pub(super) fn owner(home: &Path) -> Result<Owner> {
    Ok(Owner(saved(home)?))
}

/// The saved owner grant, if this seller has one.
pub(super) fn credentials(home: &Path) -> Result<Credentials> {
    Ok(saved(home)?.credentials())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::home;
    use nostr_sdk::prelude::Keys;
    use std::fs;
    use tempfile::tempdir;

    fn local_seller(root: &Path) -> PublicKey {
        let h = home::bootstrap(root).unwrap();
        PublicKey::from_hex(&home::public_key_hex(&h).unwrap()).unwrap()
    }

    #[tokio::test]
    async fn enrollment_preflight_and_no_overwrite_before_dispatch() {
        let dir = tempdir().unwrap();
        let root = dir.path();
        let seller = local_seller(root);
        let owner = Keys::generate();
        let public = owner.public_key().to_hex();
        let path = root.join("buzz-enrollment.json");
        let input = |key: PublicKey| {
            serde_json::to_vec(&json!({
                "owner":public, "seller":seller.to_hex(), "session_token":"test",
                "owner_signature":owner.sign_schnorr(&owner_message(key,"kind=27235")).to_string()
            }))
            .unwrap()
        };
        assert!(
            enroll(
                root,
                &seller.to_hex(),
                &public,
                &input(owner.public_key()),
                false
            )
            .await
            .is_err()
        );
        assert!(!path.exists());
        fs::write(&path, "existing").unwrap();
        assert_eq!(
            enroll(root, &seller.to_hex(), &public, &input(seller), false).await,
            Err("cannot create buzz-enrollment.json; never overwrites")
        );
        assert_eq!(fs::read_to_string(path).unwrap(), "existing");
    }
}
