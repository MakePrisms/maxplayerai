//! Offline test authority only. Account links are independently pre-established;
//! no runtime signup, kind 9, email or DM credential can establish a link.
#![cfg(test)]

use nostr_sdk::prelude::PublicKey;
use uuid::Uuid;

struct Link {
    key: PublicKey,
    principal: u64,
}

// All evidence belongs to this exact pair and scope. The earliest evidence
// expiry bounds the whole grant; no fallback to a less specific grant.
struct Grant {
    buyer: Option<Link>,
    seller: Option<Link>,
    community: String,
    stream: Uuid,
    expires: u64,
    buyer_has_access: bool,
    seller_has_access: bool,
    buyer_free_job_consent: bool,
    seller_opt_in: bool,
    stream_admin_opt_in: bool,
}

pub(super) struct Access {
    proof: Option<Grant>,
}

pub(super) fn fixture(
    buyer: PublicKey,
    seller: PublicKey,
    community: &str,
    stream: Uuid,
    expires: u64,
) -> Access {
    Access {
        proof: Some(Grant {
            buyer: Some(Link {
                key: buyer,
                principal: 1,
            }),
            seller: Some(Link {
                key: seller,
                principal: 2,
            }),
            community: community.to_owned(),
            stream,
            expires,
            buyer_has_access: true,
            seller_has_access: true,
            buyer_free_job_consent: true,
            seller_opt_in: true,
            stream_admin_opt_in: true,
        }),
    }
}

impl Access {
    pub(super) fn permits(
        &self,
        buyer: PublicKey,
        seller: PublicKey,
        community: &str,
        stream: Uuid,
        now: u64,
    ) -> bool {
        let Some(g) = &self.proof else { return false };
        let (Some(b), Some(s)) = (&g.buyer, &g.seller) else {
            return false;
        };
        buyer == b.key
            && seller == s.key
            && buyer != seller
            && b.principal != s.principal
            && !community.trim().is_empty()
            && community == g.community
            && !stream.is_nil()
            && stream == g.stream
            && now < g.expires
            && g.buyer_has_access
            && g.seller_has_access
            && g.buyer_free_job_consent
            && g.seller_opt_in
            && g.stream_admin_opt_in
    }

    pub(super) fn revoke(&mut self) {
        self.proof = None;
    }
}

mod tests {
    use super::*;
    use nostr_sdk::prelude::Keys;

    const COMMUNITY: &str = "wss://community.example";
    const STREAM: Uuid = Uuid::from_u128(1);

    fn key() -> PublicKey {
        Keys::generate().public_key()
    }

    #[test]
    fn exact_scope_only_until_expiry_or_revocation() {
        let (b, s) = (key(), key());
        let mut access = fixture(b, s, COMMUNITY, STREAM, 10);
        assert!(access.permits(b, s, COMMUNITY, STREAM, 9));
        assert!(!access.permits(key(), s, COMMUNITY, STREAM, 9));
        assert!(!access.permits(b, key(), COMMUNITY, STREAM, 9));
        assert!(!access.permits(b, s, "wss://other.example", STREAM, 9));
        assert!(!access.permits(b, s, COMMUNITY, Uuid::from_u128(2), 9));
        assert!(!access.permits(b, s, COMMUNITY, STREAM, 10));
        access.revoke();
        assert!(!access.permits(b, s, COMMUNITY, STREAM, 9));
    }

    #[test]
    fn rejects_self_and_different_keys_for_one_account() {
        let (b, s) = (key(), key());
        let same_key = fixture(b, b, COMMUNITY, STREAM, 10);
        assert!(!same_key.permits(b, b, COMMUNITY, STREAM, 9));
        let mut alias = fixture(b, s, COMMUNITY, STREAM, 10);
        let g = alias.proof.as_mut().unwrap();
        g.seller.as_mut().unwrap().principal = g.buyer.as_ref().unwrap().principal;
        assert!(!alias.permits(b, s, COMMUNITY, STREAM, 9));
    }

    #[test]
    fn no_proof_unlinked_or_missing_any_approval_denies() {
        let (b, s) = (key(), key());
        let permitted = |a: &Access| a.permits(b, s, COMMUNITY, STREAM, 9);
        assert!(!permitted(&Access { proof: None }));
        let deny_without = |remove: fn(&mut Grant)| {
            let mut a = fixture(b, s, COMMUNITY, STREAM, 10);
            remove(a.proof.as_mut().unwrap());
            assert!(!permitted(&a));
        };
        deny_without(|g| g.buyer = None);
        deny_without(|g| g.seller = None);
        deny_without(|g| g.buyer_has_access = false);
        deny_without(|g| g.seller_has_access = false);
        deny_without(|g| g.buyer_free_job_consent = false);
        deny_without(|g| g.seller_opt_in = false);
        deny_without(|g| g.stream_admin_opt_in = false);
    }
}
