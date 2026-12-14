//! The single registry of every maxplayer nostr event kind.
//!
//! This module is the ONE place a kind *number* may appear. Every other site refers to a named
//! constant from here (re-exported through [`crate::gateway`] for the trade-path kinds). The
//! trade kinds form a contiguous maxplayer-owned block — `3400`–`3407` — plus the addressable
//! seller heartbeat `30340`.
//!
//! | Kind | Object | Author |
//! |---|---|---|
//! | `3400` | RECEIPT | buyer + seller (co-signed) |
//! | `3401` | OFFER | buyer |
//! | `3402` | CLAIM (bid + `creq` invoice) | seller |
//! | `3403` | RESULT | seller |
//! | `3404` | FEEDBACK (progress / error / refusal) | seller |
//! | `3405` | AWARD (claim selection) | buyer |
//! | `3406` | ACCEPT (pay-bind for one verified result) | buyer |
//! | `3407` | REJECT (verified delivery refusal) | buyer |
//! | `3412` | FOLLOW-UP (session turn / close) | buyer |
//! | `30340` | SELLER HEARTBEAT (addressable, `d="maxplayer-seller"`) | seller |
//! | `30341` | SWARM JOB (`a` = its swarm) | buyer |
//! | `30342` | SWARM MEMBERSHIP (`d = <buyer>:<swarm d>`) | seller |
//! | `30343` | SWARM DECISION (buyer-wide or per swarm) | buyer |
//! | `30344` | SWARM | buyer |
//!
//! The swarm kinds are specified in `docs/specs/swarm.md` §4 and validated in [`crate::swarm`].

/// A goal a buyer gives one of its swarms.
pub const SWARM_JOB_KIND: u16 = 30341;
/// A seller's persistent membership of one swarm.
pub const SWARM_MEMBERSHIP_KIND: u16 = 30342;
/// A buyer's decision on a seller, buyer-wide or for one swarm.
pub const SWARM_DECISION_KIND: u16 = 30343;
/// A named group of sellers a buyer creates.
pub const SWARM_KIND: u16 = 30344;

/// Co-signed settlement receipt (buyer + seller).
pub const JOB_RECEIPT_KIND: u16 = 3400;
/// Buyer-authored work offer.
pub const JOB_OFFER_KIND: u16 = 3401;
/// Seller-authored claim carrying the NUT-18 `creq` invoice.
pub const JOB_CLAIM_KIND: u16 = 3402;
/// Seller-authored typed delivery.
pub const JOB_RESULT_KIND: u16 = 3403;
/// Seller-authored progress / error / refusal feedback.
pub const JOB_FEEDBACK_KIND: u16 = 3404;
/// Buyer-authored claim award — the SELECTION of one claim, published before the seller executes.
/// A buyer-authored selection must not ride the seller's feedback kind.
pub const JOB_AWARD_KIND: u16 = 3405;
/// Buyer-authored ACCEPT — the pay-bind against one verified result, published after delivery.
///
/// Its own kind rather than a second [`JOB_AWARD_KIND`]: selection and pay-authorisation are
/// different statements, and sharing one kind made them indistinguishable on the wire, so a reader
/// could only tell them apart by counting events for a job. Two events of one kind is not a
/// discriminator — the seller could not tell claim-won from pay-authorised, and any award-presence
/// read had to reconcile a multiplicity it could not interpret.
pub const JOB_ACCEPT_KIND: u16 = 3406;
/// Buyer-authored terminal rejection of a specific delivered commit.
pub const JOB_REJECT_KIND: u16 = 3407;
/// Reviewer-signed execution-safety classification.
pub const REVIEW_KIND: u16 = 3408;
/// Buyer/seller request for a review.
pub const REVIEW_REQUEST_KIND: u16 = 3409;
/// Buyer-authored session FOLLOW-UP: start turn n >= 2 of an awarded job, or close the session
/// (`docs/specs/session-jobs.md` §2.1). Deliberately outside the contiguous `3400`–`3407` block
/// (`3410`/`3411` belong to `maxplayer-trade`).
pub const SESSION_FOLLOWUP_KIND: u16 = 3412;
/// Maxplayer Team chat message: a Buzz channel message (NIP-29 kind 9), reviewed as a subject
/// (`docs/specs/maxplayer-team.md` §5).
pub const TEAM_MESSAGE_KIND: u16 = 9;
/// Review subject kind for one team-repo commit (§5). Never published as an event of its own.
pub const TEAM_COMMIT_SUBJECT_KIND: u16 = 3413;
/// Review subject kind for one attachment of one team message
/// (`docs/specs/team-attachment-send-fetch.md` §5.2). Never published as an event of its own.
pub const TEAM_ATTACHMENT_SUBJECT_KIND: u16 = 3414;
/// Addressable seller liveness heartbeat, `d="maxplayer-seller"`. Must stay in the NIP-01
/// parameterized-replaceable range `30000`–`39999`, hence `30340` (not a `34xx` value).
pub const SELLER_HEARTBEAT_KIND: u16 = 30340;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trade_path_kinds_are_the_contiguous_maxplayer_block() {
        // The trade path lives in a contiguous maxplayer-owned block; none reuse the generic DVM range.
        assert_eq!(
            [
                JOB_RECEIPT_KIND,
                JOB_OFFER_KIND,
                JOB_CLAIM_KIND,
                JOB_RESULT_KIND,
                JOB_FEEDBACK_KIND,
                JOB_AWARD_KIND,
                JOB_ACCEPT_KIND,
                JOB_REJECT_KIND,
            ],
            [3400, 3401, 3402, 3403, 3404, 3405, 3406, 3407]
        );
        for kind in [5109u16, 6109, 7000] {
            assert!(
                ![
                    JOB_RECEIPT_KIND,
                    JOB_OFFER_KIND,
                    JOB_CLAIM_KIND,
                    JOB_RESULT_KIND,
                    JOB_FEEDBACK_KIND,
                    JOB_AWARD_KIND,
                    JOB_ACCEPT_KIND,
                    JOB_REJECT_KIND
                ]
                .contains(&kind),
                "generic DVM kind {kind} must not appear in the maxplayer block"
            );
        }
    }

    #[test]
    fn swarm_kinds_are_distinct_and_addressable() {
        let kinds = [
            SWARM_JOB_KIND,
            SWARM_MEMBERSHIP_KIND,
            SWARM_DECISION_KIND,
            SWARM_KIND,
        ];
        assert_eq!(kinds, [30341, 30342, 30343, 30344]);
        for kind in kinds {
            assert!((30000..=39999).contains(&kind));
            assert_ne!(kind, SELLER_HEARTBEAT_KIND);
        }
    }

    #[test]
    fn session_followup_kind_is_outside_the_block_and_trade_kinds() {
        assert_eq!(SESSION_FOLLOWUP_KIND, 3412);
        assert!(!(3400..=3407).contains(&SESSION_FOLLOWUP_KIND));
        // 3410/3411 are maxplayer-trade kinds; 3408/3409 are reviews.
        for taken in [REVIEW_KIND, REVIEW_REQUEST_KIND, 3410, 3411] {
            assert_ne!(SESSION_FOLLOWUP_KIND, taken);
        }
    }

    #[test]
    fn heartbeat_is_addressable_replaceable() {
        assert!((30000..=39999).contains(&SELLER_HEARTBEAT_KIND));
    }
}
