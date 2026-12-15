//! Postgres-backed tests for kind:9002: the event and the channel changes it
//! names commit together, or not at all.

use buzz_db::event::EventQuery;
use nostr::{EventBuilder, Keys, Kind, Tag};
use uuid::Uuid;

use crate::handlers::group_state_postgres_tests::{
    community, create_channel, edit_channel, group_state_tags, http_auth, metadata_event_id, state,
};
use crate::handlers::ingest::ingest_event;

/// Count stored events of `kind` in `channel_id`.
async fn count_kind(
    state: &crate::state::AppState,
    tenant: &buzz_core::TenantContext,
    channel_id: Uuid,
    kind: i32,
) -> usize {
    state
        .db
        .query_events(&EventQuery {
            kinds: Some(vec![kind]),
            channel_id: Some(channel_id),
            ..EventQuery::for_community(tenant.community())
        })
        .await
        .expect("query events")
        .len()
}

/// A change that fails inside the write stores nothing and changes nothing,
/// and the same event succeeds once the failure is gone. A test trigger makes
/// the topic UPDATE fail after the event row and the `about` change were
/// written in the same transaction. Before, the relay stored the event,
/// applied `about`, skipped `topic`, and reported success; a resend then
/// returned `duplicate:`. Mutation: store the event in its own transaction
/// → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn failed_edit_stores_nothing() {
    let state = state().await;
    let tenant = community(&state, "edit-atomic-fail").await;
    let owner = Keys::generate();
    let channel_id = create_channel(&state, &tenant, &owner, &[]).await;
    let before = state
        .db
        .get_channel(tenant.community(), channel_id)
        .await
        .expect("channel");
    let notices_before = count_kind(&state, &tenant, channel_id, 40099).await;

    // Each test runs in its own database, so this trigger affects only it.
    for statement in [
        "CREATE FUNCTION edit_atomic_fail() RETURNS trigger LANGUAGE plpgsql AS \
         $$ BEGIN RAISE EXCEPTION 'injected topic failure'; END $$",
        "CREATE TRIGGER edit_atomic_fail BEFORE UPDATE ON channels FOR EACH ROW \
         WHEN (NEW.topic = 'fail-topic') EXECUTE FUNCTION edit_atomic_fail()",
    ] {
        sqlx::query(statement)
            .execute(state.db.pool())
            .await
            .expect("install failure trigger");
    }

    let event = EventBuilder::new(Kind::Custom(9002), "")
        .tags([
            Tag::parse(["h", &channel_id.to_string()]).unwrap(),
            Tag::parse(["about", "changed"]).unwrap(),
            Tag::parse(["topic", "fail-topic"]).unwrap(),
        ])
        .sign_with_keys(&owner)
        .expect("sign 9002");

    for attempt in ["first send", "resend"] {
        match ingest_event(&state, &tenant, event.clone(), http_auth(&owner)).await {
            Ok(result) => assert!(
                !result.accepted,
                "{attempt}: a failed edit was reported as accepted: {:?}",
                result.message
            ),
            Err(error) => assert!(
                format!("{error:?}").contains("channel update failed"),
                "{attempt}: {error:?}"
            ),
        }
        let after = state
            .db
            .get_channel(tenant.community(), channel_id)
            .await
            .expect("channel");
        assert_eq!(
            after.description, before.description,
            "{attempt}: about is unchanged"
        );
        assert_eq!(after.topic, before.topic, "{attempt}: topic is unchanged");
        assert_eq!(
            count_kind(&state, &tenant, channel_id, 9002).await,
            0,
            "{attempt}"
        );
        assert_eq!(
            count_kind(&state, &tenant, channel_id, 40099).await,
            notices_before,
            "{attempt}: no system message announces a change that did not happen"
        );
    }

    // With the failure gone, the same signed event applies in full.
    sqlx::query("DROP TRIGGER edit_atomic_fail ON channels")
        .execute(state.db.pool())
        .await
        .expect("drop failure trigger");
    let retry = ingest_event(&state, &tenant, event, http_auth(&owner))
        .await
        .expect("retry");
    assert!(retry.accepted, "{:?}", retry.message);
    assert!(retry.message.is_empty(), "{:?}", retry.message);
    let after = state
        .db
        .get_channel(tenant.community(), channel_id)
        .await
        .expect("channel");
    assert_eq!(after.description.as_deref(), Some("changed"));
    assert_eq!(after.topic.as_deref(), Some("fail-topic"));
    assert_eq!(count_kind(&state, &tenant, channel_id, 9002).await, 1);
    assert_eq!(
        count_kind(&state, &tenant, channel_id, 40099).await,
        notices_before + 1
    );
}

/// A resend of a stored edit is a duplicate and changes nothing: its changes
/// and system messages committed with it the first time.
/// Mutation: apply the edit again on a duplicate → RED (second notice).
#[tokio::test]
#[ignore = "requires Postgres"]
async fn resent_edit_is_a_duplicate() {
    let state = state().await;
    let tenant = community(&state, "edit-atomic-resend").await;
    let owner = Keys::generate();
    let channel_id = create_channel(&state, &tenant, &owner, &[]).await;
    let notices_before = count_kind(&state, &tenant, channel_id, 40099).await;

    let event = EventBuilder::new(Kind::Custom(9002), "")
        .tags([
            Tag::parse(["h", &channel_id.to_string()]).unwrap(),
            Tag::parse(["about", "about-1"]).unwrap(),
            Tag::parse(["topic", "topic-1"]).unwrap(),
            Tag::parse(["purpose", "purpose-1"]).unwrap(),
            Tag::parse(["ttl", "3600"]).unwrap(),
            Tag::parse(["t", "label-1"]).unwrap(),
        ])
        .sign_with_keys(&owner)
        .expect("sign 9002");

    let first = ingest_event(&state, &tenant, event.clone(), http_auth(&owner))
        .await
        .expect("first send");
    assert!(first.accepted, "{:?}", first.message);
    assert!(first.message.is_empty(), "{:?}", first.message);

    let channel = state
        .db
        .get_channel(tenant.community(), channel_id)
        .await
        .expect("channel");
    assert_eq!(channel.description.as_deref(), Some("about-1"));
    assert_eq!(channel.topic.as_deref(), Some("topic-1"));
    assert_eq!(
        channel.topic_set_by.as_deref(),
        Some(owner.public_key().to_bytes().as_slice())
    );
    assert_eq!(channel.purpose.as_deref(), Some("purpose-1"));
    assert_eq!(channel.ttl_seconds, Some(3600));
    assert!(channel.ttl_deadline.is_some());
    assert_eq!(channel.labels, vec!["label-1"]);
    // topic, purpose and ttl each announce their change.
    assert_eq!(
        count_kind(&state, &tenant, channel_id, 40099).await,
        notices_before + 3
    );

    let resend = ingest_event(&state, &tenant, event, http_auth(&owner))
        .await
        .expect("resend");
    assert!(resend.accepted, "{:?}", resend.message);
    assert_eq!(resend.message, "duplicate:");
    assert_eq!(count_kind(&state, &tenant, channel_id, 9002).await, 1);
    assert_eq!(
        count_kind(&state, &tenant, channel_id, 40099).await,
        notices_before + 3
    );
}

/// Restoring a channel that is not archived is refused before storage.
/// Before, the event was stored and reported accepted while the restore
/// failed. Mutation: drop the pre-storage check → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn unarchive_of_an_active_channel_is_refused() {
    let state = state().await;
    let tenant = community(&state, "edit-atomic-unarchive").await;
    let owner = Keys::generate();
    let channel_id = create_channel(&state, &tenant, &owner, &[]).await;
    let notices_before = count_kind(&state, &tenant, channel_id, 40099).await;

    let error = edit_channel(
        &state,
        &tenant,
        &owner,
        channel_id,
        &[&["archived", "false"]],
    )
    .await
    .expect_err("unarchive of an active channel");
    assert!(error.contains("channel is not archived"), "{error}");
    assert_eq!(count_kind(&state, &tenant, channel_id, 9002).await, 0);

    // Archive then restore still works, and each step is announced.
    edit_channel(
        &state,
        &tenant,
        &owner,
        channel_id,
        &[&["archived", "true"]],
    )
    .await
    .expect("archive");
    edit_channel(
        &state,
        &tenant,
        &owner,
        channel_id,
        &[&["archived", "false"]],
    )
    .await
    .expect("unarchive");
    let channel = state
        .db
        .get_channel(tenant.community(), channel_id)
        .await
        .expect("channel");
    assert!(channel.archived_at.is_none());
    assert_eq!(count_kind(&state, &tenant, channel_id, 9002).await, 2);
    assert_eq!(
        count_kind(&state, &tenant, channel_id, 40099).await,
        notices_before + 2
    );
}

/// Resending a committed archive or unarchive is a duplicate, not a refusal.
/// After the first send commits, the channel is already in the requested
/// state, so an archive-state check before the duplicate check would refuse
/// the identical resend (a lost response would look like a failure).
/// Mutation: check the archive state before the duplicate check in the
/// atomic write → RED ("channel is not archived").
#[tokio::test]
#[ignore = "requires Postgres"]
async fn resent_archive_and_unarchive_are_duplicates() {
    let state = state().await;
    let tenant = community(&state, "edit-atomic-archive-resend").await;
    let owner = Keys::generate();
    let channel_id = create_channel(&state, &tenant, &owner, &[]).await;
    let notices_before = count_kind(&state, &tenant, channel_id, 40099).await;

    for (value, archived) in [("true", true), ("false", false)] {
        let event = EventBuilder::new(Kind::Custom(9002), "")
            .tags([
                Tag::parse(["h", &channel_id.to_string()]).unwrap(),
                Tag::parse(["archived", value]).unwrap(),
            ])
            .sign_with_keys(&owner)
            .expect("sign 9002");
        let first = ingest_event(&state, &tenant, event.clone(), http_auth(&owner))
            .await
            .expect("first send");
        assert!(first.accepted, "archived={value}: {:?}", first.message);
        assert!(
            first.message.is_empty(),
            "archived={value}: {:?}",
            first.message
        );

        let resend = ingest_event(&state, &tenant, event, http_auth(&owner))
            .await
            .expect("resend");
        assert!(resend.accepted, "archived={value}: {:?}", resend.message);
        assert_eq!(resend.message, "duplicate:", "archived={value}");

        let channel = state
            .db
            .get_channel(tenant.community(), channel_id)
            .await
            .expect("channel");
        assert_eq!(channel.archived_at.is_some(), archived, "archived={value}");
    }
    assert_eq!(count_kind(&state, &tenant, channel_id, 9002).await, 2);
    assert_eq!(
        count_kind(&state, &tenant, channel_id, 40099).await,
        notices_before + 2
    );
}

/// A kind:9002 `join_role` change goes through the same transaction as the
/// other settings: it is stored, and it is announced by one
/// `join_role_changed` system message. Mutation: drop the `join_role` arm
/// from the edit → RED (the event changes nothing).
#[tokio::test]
#[ignore = "requires Postgres"]
async fn join_role_edit_is_applied_and_announced() {
    let state = state().await;
    let tenant = community(&state, "edit-atomic-join-role").await;
    let owner = Keys::generate();
    let channel_id = create_channel(&state, &tenant, &owner, &[]).await;
    let notices_before = count_kind(&state, &tenant, channel_id, 40099).await;

    let event = EventBuilder::new(Kind::Custom(9002), "")
        .tags([
            Tag::parse(["h", &channel_id.to_string()]).unwrap(),
            Tag::parse(["join_role", "guest"]).unwrap(),
        ])
        .sign_with_keys(&owner)
        .expect("sign 9002");
    let result = ingest_event(&state, &tenant, event, http_auth(&owner))
        .await
        .expect("ingest");
    assert!(result.accepted, "{:?}", result.message);

    let after = state
        .db
        .get_channel(tenant.community(), channel_id)
        .await
        .expect("channel");
    assert_eq!(after.join_role, "guest");
    let notices = state
        .db
        .query_events(&EventQuery {
            kinds: Some(vec![40099]),
            channel_id: Some(channel_id),
            ..EventQuery::for_community(tenant.community())
        })
        .await
        .expect("query events");
    assert_eq!(notices.len(), notices_before + 1);
    let announced = notices
        .iter()
        .filter_map(|stored| serde_json::from_str::<serde_json::Value>(&stored.event.content).ok())
        .any(|content| content["type"] == "join_role_changed" && content["join_role"] == "guest");
    assert!(announced, "one join_role_changed system message");
}

/// `auto_join` is a community setting: only a relay owner or admin may set
/// it, on an open, unarchived stream channel, and kind:39000 advertises it
/// only while it is effective. Mutations: drop the relay-role tier → the
/// channel owner's edit is accepted (RED); drop the in-transaction guard →
/// `true` on a private or archived channel is accepted (RED); guard only
/// `true` again → the relay admin's `false` is stored in the private
/// channel (RED); mirror the column instead of the effective state in
/// `group_metadata_tags` → the tag survives the flip to private (RED).
#[tokio::test]
#[ignore = "requires Postgres"]
async fn auto_join_is_relay_admin_only_and_advertised_while_effective() {
    let state = state().await;
    let tenant = community(&state, "edit-auto-join").await;
    let owner = Keys::generate();
    let channel_id = create_channel(&state, &tenant, &owner, &[]).await;
    let notices_before = count_kind(&state, &tenant, channel_id, 40099).await;
    let advertised = |tags: Vec<Vec<String>>| tags.contains(&vec!["auto_join".to_string()]);

    // The channel owner is not a relay owner or admin: refused, nothing changes.
    let refused = edit_channel(
        &state,
        &tenant,
        &owner,
        channel_id,
        &[&["auto_join", "true"]],
    )
    .await
    .expect_err("channel owner must not set auto_join");
    assert!(
        refused.contains("relay owner or admin"),
        "channel owner refusal: {refused}"
    );
    assert!(
        !state
            .db
            .get_channel(tenant.community(), channel_id)
            .await
            .expect("channel")
            .auto_join
    );
    assert!(!advertised(
        group_state_tags(&state, &tenant, channel_id, 39000).await
    ));

    // A relay admin who is not a channel member sets it. One transaction
    // stores the event, the column and one `auto_join_changed` notice, and
    // the republished kind:39000 advertises it.
    let admin = Keys::generate();
    state
        .db
        .add_relay_member(
            tenant.community(),
            &admin.public_key().to_hex(),
            "admin",
            None,
            &Keys::generate(),
        )
        .await
        .map(|write| write.outcome)
        .expect("seed relay admin");
    edit_channel(
        &state,
        &tenant,
        &admin,
        channel_id,
        &[&["auto_join", "true"]],
    )
    .await
    .expect("relay admin sets auto_join");
    assert!(
        state
            .db
            .get_channel(tenant.community(), channel_id)
            .await
            .expect("channel")
            .auto_join
    );
    assert!(advertised(
        group_state_tags(&state, &tenant, channel_id, 39000).await
    ));
    let notices = state
        .db
        .query_events(&EventQuery {
            kinds: Some(vec![40099]),
            channel_id: Some(channel_id),
            ..EventQuery::for_community(tenant.community())
        })
        .await
        .expect("query events");
    assert_eq!(notices.len(), notices_before + 1);
    assert!(
        notices
            .iter()
            .filter_map(
                |stored| serde_json::from_str::<serde_json::Value>(&stored.event.content).ok()
            )
            .any(|content| content["type"] == "auto_join_changed" && content["auto_join"] == true),
        "one auto_join_changed system message"
    );
    let listed = state
        .db
        .list_auto_join_channels(tenant.community())
        .await
        .expect("list auto_join channels");
    assert_eq!(
        listed.iter().map(|c| c.id).collect::<Vec<_>>(),
        [channel_id]
    );

    // Private: the stored value stays, but it is no longer effective, so the
    // tag disappears and the relay would not join anyone.
    edit_channel(
        &state,
        &tenant,
        &owner,
        channel_id,
        &[&["visibility", "private"]],
    )
    .await
    .expect("make private");
    assert!(
        state
            .db
            .get_channel(tenant.community(), channel_id)
            .await
            .expect("channel")
            .auto_join
    );
    assert!(!advertised(
        group_state_tags(&state, &tenant, channel_id, 39000).await
    ));
    assert!(state
        .db
        .list_auto_join_channels(tenant.community())
        .await
        .expect("list auto_join channels")
        .is_empty());

    // Both values are refused on a private channel, the same way, and
    // nothing of either event is stored: the relay admin is not a member,
    // so storing even a `false` would write into a channel they cannot
    // read. Opening and flagging in one event is accepted: the guard sees
    // the event's result. `visibility` still needs the channel owner, so
    // that event comes from the owner once they are also on the relay
    // roster: both tiers run. The nonce keeps the `true` from signing the
    // same event id as the accepted edit above, which the relay would drop
    // as a duplicate.
    let (events_before, notices_before) = (
        count_kind(&state, &tenant, channel_id, 9002).await,
        count_kind(&state, &tenant, channel_id, 40099).await,
    );
    let refused_edits: [&[&[&str]]; 2] = [
        &[&["auto_join", "true"], &["nonce", "private"]],
        &[&["auto_join", "false"]],
    ];
    for tags in refused_edits {
        let refused = edit_channel(&state, &tenant, &admin, channel_id, tags)
            .await
            .expect_err("auto_join on a private channel");
        assert!(
            refused.contains("open, unarchived"),
            "private refusal of {tags:?}: {refused}"
        );
    }
    assert_eq!(
        count_kind(&state, &tenant, channel_id, 9002).await,
        events_before,
        "a refused auto_join event is not stored"
    );
    assert_eq!(
        count_kind(&state, &tenant, channel_id, 40099).await,
        notices_before,
        "a refused auto_join event announces nothing"
    );
    assert!(
        state
            .db
            .get_channel(tenant.community(), channel_id)
            .await
            .expect("channel")
            .auto_join,
        "the refused `false` leaves the stored value in place"
    );
    state
        .db
        .add_relay_member(
            tenant.community(),
            &owner.public_key().to_hex(),
            "owner",
            None,
            &Keys::generate(),
        )
        .await
        .map(|write| write.outcome)
        .expect("seed relay owner");
    edit_channel(
        &state,
        &tenant,
        &owner,
        channel_id,
        &[&["visibility", "open"], &["auto_join", "true"]],
    )
    .await
    .expect("open and flag in one event");
    assert!(advertised(
        group_state_tags(&state, &tenant, channel_id, 39000).await
    ));

    // Archived and forum channels cannot be default channels. Archiving and
    // flagging in one event is refused by the guard on the event's result,
    // and nothing of that event applies; on a channel that is already
    // archived the archive fence refuses the edit first.
    let archived_id = create_channel(&state, &tenant, &owner, &[]).await;
    let refused = edit_channel(
        &state,
        &tenant,
        &owner,
        archived_id,
        &[&["archived", "true"], &["auto_join", "true"]],
    )
    .await
    .expect_err("archive and flag in one event");
    assert!(
        refused.contains("open, unarchived"),
        "archive-and-flag refusal: {refused}"
    );
    assert!(
        state
            .db
            .get_channel(tenant.community(), archived_id)
            .await
            .expect("channel")
            .archived_at
            .is_none(),
        "a refused event archives nothing"
    );
    edit_channel(
        &state,
        &tenant,
        &owner,
        archived_id,
        &[&["archived", "true"]],
    )
    .await
    .expect("archive");
    let refused = edit_channel(
        &state,
        &tenant,
        &admin,
        archived_id,
        &[&["auto_join", "true"]],
    )
    .await
    .expect_err("auto_join=true on an archived channel");
    assert!(refused.contains("archived"), "archived refusal: {refused}");
    let forum_id = create_channel(&state, &tenant, &owner, &[&["channel_type", "forum"]]).await;
    let refused = edit_channel(&state, &tenant, &admin, forum_id, &[&["auto_join", "true"]])
        .await
        .expect_err("auto_join=true on a forum");
    assert!(
        refused.contains("stream channels"),
        "forum refusal: {refused}"
    );
    for id in [archived_id, forum_id] {
        assert!(
            !state
                .db
                .get_channel(tenant.community(), id)
                .await
                .expect("channel")
                .auto_join
        );
    }
}

/// Sign a kind:9002 that sets `archived` to `value` on `channel_id`.
fn archive_event(owner: &Keys, channel_id: Uuid, value: &str) -> nostr::Event {
    EventBuilder::new(Kind::Custom(9002), "")
        .tags([
            Tag::parse(["h", &channel_id.to_string()]).unwrap(),
            Tag::parse(["archived", value]).unwrap(),
        ])
        .sign_with_keys(owner)
        .expect("sign 9002")
}

/// The loader returns every effective default channel. It used to stop at 32
/// while kind:9002 kept accepting the flag past that, so the kind:39000 tag
/// promised a join the relay never made for the newest channels. Mutation:
/// put a `LIMIT` back on `list_auto_join_channels` → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn every_default_channel_is_listed() {
    let state = state().await;
    let tenant = community(&state, "auto-join-all").await;
    let admin = Keys::generate();
    state
        .db
        .add_relay_member(
            tenant.community(),
            &admin.public_key().to_hex(),
            "admin",
            None,
            &Keys::generate(),
        )
        .await
        .map(|write| write.outcome)
        .expect("seed relay admin");

    let mut flagged = Vec::new();
    for _ in 0..33 {
        let channel_id = create_channel(&state, &tenant, &admin, &[]).await;
        edit_channel(
            &state,
            &tenant,
            &admin,
            channel_id,
            &[&["auto_join", "true"]],
        )
        .await
        .expect("relay admin sets auto_join");
        flagged.push(channel_id);
    }

    let listed: Vec<Uuid> = state
        .db
        .list_auto_join_channels(tenant.community())
        .await
        .expect("list auto_join channels")
        .iter()
        .map(|channel| channel.id)
        .collect();
    assert_eq!(listed, flagged, "every flagged channel, oldest first");
}

/// A resend checked after its first copy committed is a duplicate.
/// Validation runs on the new archive state and must not refuse the resend;
/// the write must then report it as a duplicate, with no change and no
/// notice. This is what a resend sees when it is validated after a racing
/// first copy commits. Before, validation read the archive state and refused
/// the resend ("channel is not archived"). Mutation: refuse a restore of an
/// active channel during validation → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn resend_validated_after_the_first_commit_is_a_duplicate() {
    let state = state().await;
    let tenant = community(&state, "edit-atomic-resend-window").await;
    let owner = Keys::generate();
    let channel_id = create_channel(&state, &tenant, &owner, &[]).await;

    for value in ["true", "false"] {
        let event = archive_event(&owner, channel_id, value);
        let first = ingest_event(&state, &tenant, event.clone(), http_auth(&owner))
            .await
            .expect("first send");
        assert!(
            first.accepted && first.message.is_empty(),
            "{:?}",
            first.message
        );
        let notices = count_kind(&state, &tenant, channel_id, 40099).await;

        crate::handlers::side_effects::validate_admin_event(&tenant, 9002, &event, &state)
            .await
            .unwrap_or_else(|e| panic!("archived={value}: resend refused in validation: {e}"));
        let (_, inserted) =
            crate::handlers::side_effects::persist_edit_metadata(&tenant, &event, &state)
                .await
                .expect("resend write");
        assert!(
            !inserted,
            "archived={value}: the resend changed the channel"
        );
        assert_eq!(
            count_kind(&state, &tenant, channel_id, 40099).await,
            notices,
            "archived={value}: the resend added a notice"
        );
    }
    assert_eq!(count_kind(&state, &tenant, channel_id, 9002).await, 2);
}

/// Two copies of one restore, sent at the same time, change the channel
/// once. Both are held at the channel's TTL lock until both wait there, so
/// both pass validation before either commits. One applies the restore; the
/// other is reported as a duplicate, with no second notice. The case
/// where a copy validates after the other commits is covered by
/// `resend_validated_after_the_first_commit_is_a_duplicate`.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn concurrent_copies_of_a_restore_apply_once() {
    let pool = sqlx::PgPool::connect(&crate::test_support::database_url())
        .await
        .expect("connect test pool");
    let state = crate::state::tests::test_state_with_database_pool(pool.clone()).await;
    let tenant = community(&state, "edit-atomic-restore-race").await;
    let owner = Keys::generate();
    let channel_id = create_channel(&state, &tenant, &owner, &[]).await;
    edit_channel(
        &state,
        &tenant,
        &owner,
        channel_id,
        &[&["archived", "true"]],
    )
    .await
    .expect("archive");
    let notices = count_kind(&state, &tenant, channel_id, 40099).await;

    let lock_key = format!(
        "buzz_channel_ttl:{}:{channel_id}",
        tenant.community().as_uuid()
    );
    let mut holder = pool.begin().await.expect("begin lock holder");
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind(&lock_key)
        .execute(&mut *holder)
        .await
        .expect("hold the TTL lock");

    let event = archive_event(&owner, channel_id, "false");
    let tasks: Vec<_> = (0..2)
        .map(|_| {
            let state = std::sync::Arc::clone(&state);
            let tenant = tenant.clone();
            let event = event.clone();
            let auth = http_auth(&owner);
            tokio::spawn(async move { ingest_event(&state, &tenant, event, auth).await })
        })
        .collect();

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        let waiting: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM pg_locks WHERE locktype = 'advisory' AND NOT granted \
             AND ((classid::bigint << 32) | objid::bigint) = hashtextextended($1, 0)",
        )
        .bind(&lock_key)
        .fetch_one(&pool)
        .await
        .expect("read lock waiters");
        if waiting == 2 {
            break;
        }
        assert!(
            tasks.iter().all(|task| !task.is_finished()),
            "a copy finished without waiting for the lock"
        );
        assert!(
            std::time::Instant::now() < deadline,
            "both copies never waited for the TTL lock"
        );
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    holder.commit().await.expect("release the TTL lock");

    let mut messages = Vec::new();
    for task in tasks {
        let result = tokio::time::timeout(std::time::Duration::from_secs(10), task)
            .await
            .expect("a copy returns after the lock is released")
            .expect("task must not panic")
            .expect("both copies are accepted");
        assert!(result.accepted, "{:?}", result.message);
        messages.push(result.message);
    }
    messages.sort();
    assert_eq!(messages, ["", "duplicate:"]);
    let channel = state
        .db
        .get_channel(tenant.community(), channel_id)
        .await
        .expect("channel");
    assert!(channel.archived_at.is_none());
    assert_eq!(
        count_kind(&state, &tenant, channel_id, 40099).await,
        notices + 1
    );
}

/// The refusal NOSTR.md documents for a private-to-open edit.
const REFUSAL: &str = "invalid: a private channel with other members cannot be made open; create a new open channel instead";

/// What `edit_channel` returns for that refusal: ingest rejects the event
/// with exactly the documented OK message.
fn refused() -> Result<(), String> {
    Err(format!("Rejected({REFUSAL:?})"))
}

/// Seed `agent` as a user whose NIP-OA owner is `owner`.
async fn seed_agent(
    state: &crate::state::AppState,
    tenant: &buzz_core::TenantContext,
    agent: &Keys,
    owner: &Keys,
) {
    for user in [agent, owner] {
        state
            .db
            .ensure_user(tenant.community(), user.public_key().to_bytes().as_slice())
            .await
            .expect("ensure user");
    }
    assert!(state
        .db
        .set_agent_owner(
            tenant.community(),
            agent.public_key().to_bytes().as_slice(),
            owner.public_key().to_bytes().as_slice(),
        )
        .await
        .expect("set agent owner"));
}

/// A private channel can be made open only when nobody but the sender and
/// the sender's own agents is a member (Channels for IFC): opening it would
/// change the admission rules under anyone else who joined. Someone else's
/// agent counts as someone else, and so does the sender's owner when an
/// agent sends. Removed members count too: their posts stay in the
/// history that opening would publish. A refused change stores
/// nothing and leaves the channel private. Mutation: drop the check in
/// `apply_channel_metadata_event` → the refused rows open → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn private_to_open_needs_no_other_members() {
    use buzz_db::channel::MemberRole;

    let state = state().await;
    let tenant = community(&state, "private-to-open").await;
    let owner = Keys::generate();
    let own_agent = Keys::generate();
    let stranger = Keys::generate();
    let strangers_agent = Keys::generate();
    // A member with no users row, as `put_members_on` can leave one.
    let unknown = Keys::generate();
    seed_agent(&state, &tenant, &own_agent, &owner).await;
    seed_agent(&state, &tenant, &strangers_agent, &stranger).await;

    struct Row<'a> {
        name: &'a str,
        members: Vec<(&'a Keys, MemberRole)>,
        removed: Vec<&'a Keys>,
        sender: &'a Keys,
        opens: bool,
    }
    let rows = [
        Row {
            name: "only the owner",
            members: vec![],
            removed: vec![],
            sender: &owner,
            opens: true,
        },
        Row {
            name: "the owner and their agent (a Solo chat)",
            members: vec![(&own_agent, MemberRole::Member)],
            removed: vec![],
            sender: &owner,
            opens: true,
        },
        Row {
            name: "a removed person still counts: their posts stay",
            members: vec![(&stranger, MemberRole::Member)],
            removed: vec![&stranger],
            sender: &owner,
            opens: false,
        },
        Row {
            name: "the owner's removed agent",
            members: vec![(&own_agent, MemberRole::Member)],
            removed: vec![&own_agent],
            sender: &owner,
            opens: true,
        },
        Row {
            name: "another person",
            members: vec![
                (&own_agent, MemberRole::Member),
                (&stranger, MemberRole::Guest),
            ],
            removed: vec![],
            sender: &owner,
            opens: false,
        },
        Row {
            name: "a member with no user row",
            members: vec![(&unknown, MemberRole::Member)],
            removed: vec![],
            sender: &owner,
            opens: false,
        },
        Row {
            name: "someone else's agent",
            members: vec![(&strangers_agent, MemberRole::Bot)],
            removed: vec![],
            sender: &owner,
            opens: false,
        },
        Row {
            name: "an agent sending, with its owner a member",
            members: vec![(&own_agent, MemberRole::Admin)],
            removed: vec![],
            sender: &own_agent,
            opens: false,
        },
    ];

    for row in rows {
        let channel_id =
            create_channel(&state, &tenant, &owner, &[&["visibility", "private"]]).await;
        for (member, role) in &row.members {
            state
                .db
                .add_member(
                    tenant.community(),
                    channel_id,
                    member.public_key().to_bytes().as_slice(),
                    *role,
                    Some(owner.public_key().to_bytes().as_slice()),
                )
                .await
                .expect("add member");
        }
        for member in &row.removed {
            state
                .db
                .remove_member(
                    tenant.community(),
                    channel_id,
                    member.public_key().to_bytes().as_slice(),
                    owner.public_key().to_bytes().as_slice(),
                )
                .await
                .expect("remove member");
        }
        let events_before = count_kind(&state, &tenant, channel_id, 9002).await;

        let result = edit_channel(
            &state,
            &tenant,
            row.sender,
            channel_id,
            &[&["visibility", "open"]],
        )
        .await;
        let visibility = state
            .db
            .get_channel(tenant.community(), channel_id)
            .await
            .expect("channel")
            .visibility;
        if row.opens {
            assert_eq!(result, Ok(()), "{}", row.name);
            assert_eq!(visibility, "open", "{}", row.name);
            // Open to private stays allowed, whoever is in the channel.
            edit_channel(
                &state,
                &tenant,
                row.sender,
                channel_id,
                &[&["visibility", "private"]],
            )
            .await
            .unwrap_or_else(|e| panic!("{}: make private again: {e}", row.name));
        } else {
            assert_eq!(result, refused(), "{}", row.name);
            assert_eq!(visibility, "private", "{}", row.name);
            assert_eq!(
                count_kind(&state, &tenant, channel_id, 9002).await,
                events_before,
                "{}: a refused edit is not stored",
                row.name
            );
        }
    }

    // A channel that someone else joined while it was open, then made
    // private again, cannot be reopened.
    let channel_id = create_channel(&state, &tenant, &owner, &[&["visibility", "open"]]).await;
    state
        .db
        .add_member(
            tenant.community(),
            channel_id,
            stranger.public_key().to_bytes().as_slice(),
            MemberRole::Member,
            None,
        )
        .await
        .expect("stranger joins");
    edit_channel(
        &state,
        &tenant,
        &owner,
        channel_id,
        &[&["visibility", "private"]],
    )
    .await
    .expect("make private");
    assert_eq!(
        edit_channel(
            &state,
            &tenant,
            &owner,
            channel_id,
            &[&["visibility", "open"]],
        )
        .await,
        refused(),
        "reopen with a stranger in it"
    );
}

/// MAXPLAYER: the `attachments` value kind:39000 publishes for `tags`.
fn attachments_tag(tags: &[Vec<String>]) -> Option<Vec<String>> {
    tags.iter()
        .find(|t| t.first().map(String::as_str) == Some("attachments"))
        .cloned()
}

/// MAXPLAYER: the attachment types stored for `channel_id` (`None`: never set).
async fn stored_types(
    state: &crate::state::AppState,
    tenant: &buzz_core::TenantContext,
    channel_id: Uuid,
) -> Option<Vec<String>> {
    state
        .db
        .get_channel(tenant.community(), channel_id)
        .await
        .expect("channel")
        .attachment_types
}

/// MAXPLAYER: add `keys` to `channel_id`, as `role` when given.
async fn add_member(
    state: &std::sync::Arc<crate::state::AppState>,
    tenant: &buzz_core::TenantContext,
    owner: &Keys,
    channel_id: Uuid,
    keys: &Keys,
    role: Option<&str>,
) {
    let mut tags = vec![
        Tag::parse(["h", &channel_id.to_string()]).unwrap(),
        Tag::parse(["p", &keys.public_key().to_hex()]).unwrap(),
    ];
    if let Some(role) = role {
        tags.push(Tag::parse(["role", role]).unwrap());
    }
    let event = EventBuilder::new(Kind::Custom(9000), "")
        .tags(tags)
        .sign_with_keys(owner)
        .unwrap();
    let added = ingest_event(state, tenant, event, http_auth(owner))
        .await
        .expect("put-user");
    assert!(added.accepted, "put-user refused: {}", added.message);
}

/// MAXPLAYER (docs/specs/team-attachment-setting.md): a new channel is unset
/// and publishes the default (image, video, file); an owner or admin replaces
/// the whole set, which kind:39000 then carries in canonical order; a bare tag
/// sets none, which stays none; an edit without the tag keeps it; a plain
/// member is refused and changes nothing.
/// Mutation: leave `attachments` out of PRIVILEGED_METADATA_TAGS, read it
/// inside the `content()` loop (a bare tag then changes nothing), or let a
/// bare tag fall back to the default → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn owners_and_admins_set_attachment_types() {
    let state = state().await;
    let tenant = community(&state, "edit-attachments").await;
    let owner = Keys::generate();
    let admin = Keys::generate();
    let member = Keys::generate();
    let channel_id = create_channel(&state, &tenant, &owner, &[]).await;
    let published = |tags: Vec<Vec<String>>| attachments_tag(&tags);
    let stored = || stored_types(&state, &tenant, channel_id);
    assert_eq!(stored().await, None, "a new channel is unset");
    assert_eq!(
        published(group_state_tags(&state, &tenant, channel_id, 39000).await),
        Some(vec![
            "attachments".into(),
            "image".into(),
            "video".into(),
            "file".into()
        ]),
        "a new channel accepts the default"
    );
    add_member(&state, &tenant, &owner, channel_id, &admin, Some("admin")).await;
    add_member(&state, &tenant, &owner, channel_id, &member, None).await;

    edit_channel(&state, &tenant, &owner, channel_id, &[&["attachments", "file", "image"]])
        .await
        .expect("the owner sets the types");
    assert_eq!(stored().await, Some(vec!["image".into(), "file".into()]));
    assert_eq!(
        published(group_state_tags(&state, &tenant, channel_id, 39000).await),
        Some(vec!["attachments".into(), "image".into(), "file".into()])
    );

    edit_channel(&state, &tenant, &owner, channel_id, &[&["name", "renamed"]])
        .await
        .expect("rename");
    assert_eq!(
        stored().await,
        Some(vec!["image".into(), "file".into()]),
        "no tag, no change"
    );

    edit_channel(&state, &tenant, &admin, channel_id, &[&["attachments", "video"]])
        .await
        .expect("an admin sets the types");
    assert_eq!(stored().await, Some(vec!["video".into()]));

    let refused = edit_channel(&state, &tenant, &member, channel_id, &[&["attachments", "image"]])
        .await
        .expect_err("a plain member may not");
    assert!(refused.contains("not authorized"), "{refused}");
    assert_eq!(stored().await, Some(vec!["video".into()]));

    edit_channel(&state, &tenant, &owner, channel_id, &[&["attachments"]])
        .await
        .expect("a bare tag sets none");
    assert_eq!(stored().await, Some(vec![]));
    assert_eq!(
        published(group_state_tags(&state, &tenant, channel_id, 39000).await),
        Some(vec!["attachments".to_string()])
    );
    edit_channel(&state, &tenant, &owner, channel_id, &[&["name", "again"]])
        .await
        .expect("rename");
    assert_eq!(stored().await, Some(vec![]), "an explicit none stays none");
    assert_eq!(
        published(group_state_tags(&state, &tenant, channel_id, 39000).await),
        Some(vec!["attachments".to_string()])
    );
}

/// MAXPLAYER: rewrite the `attachments` tag of `channel_id`'s live kind:39000
/// in place, as an older relay (or an earlier start) published it: `None`
/// drops the tag, `Some(tag)` replaces it.
async fn rewrite_published_attachments(
    pool: &sqlx::PgPool,
    state: &crate::state::AppState,
    tenant: &buzz_core::TenantContext,
    channel_id: Uuid,
    tag: Option<&[&str]>,
) {
    let id = metadata_event_id(state, tenant, channel_id).await;
    let replacement = tag.map(|tag| serde_json::json!(tag).to_string());
    sqlx::query(
        "UPDATE events SET tags = ( \
             SELECT coalesce(jsonb_agg(CASE WHEN t->>0 = 'attachments' THEN $2::jsonb ELSE t END \
                                       ORDER BY o) \
                             FILTER (WHERE t->>0 <> 'attachments' OR $2::jsonb IS NOT NULL), \
                             '[]'::jsonb) \
             FROM jsonb_array_elements(events.tags) WITH ORDINALITY AS x(t, o)) \
         WHERE id = decode($1, 'hex')",
    )
    .bind(&id)
    .bind(replacement)
    .execute(pool)
    .await
    .expect("rewrite the published attachments tag");
}

/// MAXPLAYER (setting spec §2.3, revision 3): the re-sign after startup
/// re-signs a kind:39000 whose `attachments` tag is not the set the relay
/// enforces, and only then:
/// - the upgrade: a channel published as none (a bare tag) whose row
///   migration 100032 left unset now accepts the default, so its 39000 must
///   say so;
/// - a 39000 signed before the relay had the setting carries no tag at all;
/// - after the maintenance script marks a channel set, the default that the
///   first start published is replaced by what the owner chose, none (`{}`)
///   or `["image"]`;
/// - a channel that is already right, and an archived one, are not re-signed.
/// It runs with one channel per page, so paging is exercised.
/// Mutation: skip channels nobody set, compare against the stored set instead
/// of the effective one, treat a missing tag as matching, ignore the set
/// flag, drop the archived filter, re-sign every channel, or stop after the
/// first page → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn startup_resigns_stale_attachment_metadata() {
    let state = state().await;
    let tenant = community(&state, "attachments-resign").await;
    let owner = Keys::generate();
    let pool = sqlx::PgPool::connect(&crate::test_support::database_url())
        .await
        .expect("pool");
    let unset = |channel: Uuid| {
        let pool = pool.clone();
        let community = *tenant.community().as_uuid();
        async move {
            sqlx::query(
                "UPDATE channels SET attachment_types_set = false \
                 WHERE community_id = $1 AND id = $2",
            )
            .bind(community)
            .bind(channel)
            .execute(&pool)
            .await
            .expect("unset");
        }
    };
    let default_tag: Vec<String> = vec![
        "attachments".into(),
        "image".into(),
        "video".into(),
        "file".into(),
    ];

    // The upgrade: published as none, left unset by 100032.
    let bare = create_channel(&state, &tenant, &owner, &[]).await;
    edit_channel(&state, &tenant, &owner, bare, &[&["attachments"]])
        .await
        .expect("publish none");
    unset(bare).await;
    // Signed before the relay knew the setting: no tag.
    let missing = create_channel(&state, &tenant, &owner, &[]).await;
    rewrite_published_attachments(&pool, &state, &tenant, missing, None).await;
    // Marked set by the script after the first start published the default.
    let chose_none = create_channel(&state, &tenant, &owner, &[]).await;
    edit_channel(&state, &tenant, &owner, chose_none, &[&["attachments"]])
        .await
        .expect("choose none");
    rewrite_published_attachments(
        &pool,
        &state,
        &tenant,
        chose_none,
        Some(&["attachments", "image", "video", "file"]),
    )
    .await;
    let chose_image = create_channel(&state, &tenant, &owner, &[]).await;
    edit_channel(&state, &tenant, &owner, chose_image, &[&["attachments", "image"]])
        .await
        .expect("choose image");
    rewrite_published_attachments(
        &pool,
        &state,
        &tenant,
        chose_image,
        Some(&["attachments", "image", "video", "file"]),
    )
    .await;
    // Already right, and archived: left alone.
    let fresh = create_channel(&state, &tenant, &owner, &[]).await;
    let archived = create_channel(&state, &tenant, &owner, &[]).await;
    edit_channel(&state, &tenant, &owner, archived, &[&["attachments"]])
        .await
        .expect("publish none");
    unset(archived).await;
    sqlx::query("UPDATE channels SET archived_at = now() WHERE community_id = $1 AND id = $2")
        .bind(tenant.community().as_uuid())
        .bind(archived)
        .execute(&pool)
        .await
        .expect("archive");

    let relay_pubkey = state.relay_keypair.public_key().to_bytes();
    let listed = |rows: Vec<buzz_db::channel::StaleAttachmentsMetadata>| -> Vec<Uuid> {
        rows.into_iter()
            .filter(|r| r.community_id == tenant.community())
            .map(|r| r.channel_id)
            .collect()
    };
    let mut expected = vec![bare, missing, chose_none, chose_image];
    expected.sort();
    let candidates = state
        .db
        .list_channels_with_stale_attachments_metadata(&relay_pubkey, None, 100_000)
        .await
        .expect("list");
    assert_eq!(listed(candidates), expected, "exactly the stale channels");
    let fresh_before = metadata_event_id(&state, &tenant, fresh).await;
    let archived_before = metadata_event_id(&state, &tenant, archived).await;

    let summary = crate::handlers::side_effects::reconcile_channel_attachment_metadata(&state, 1)
        .await
        .expect("reconcile");
    assert_eq!(summary.failed, 0);
    assert!(summary.repaired >= expected.len(), "{}", summary.repaired);
    let published =
        |tags: Vec<Vec<String>>| -> Option<Vec<String>> { attachments_tag(&tags) };
    assert_eq!(
        published(group_state_tags(&state, &tenant, bare, 39000).await),
        Some(default_tag.clone()),
        "unset: the default"
    );
    assert_eq!(
        published(group_state_tags(&state, &tenant, missing, 39000).await),
        Some(default_tag.clone()),
        "no tag: the default"
    );
    assert_eq!(
        published(group_state_tags(&state, &tenant, chose_none, 39000).await),
        Some(vec!["attachments".to_string()]),
        "marked set with none: none, not the default"
    );
    assert_eq!(
        published(group_state_tags(&state, &tenant, chose_image, 39000).await),
        Some(vec!["attachments".to_string(), "image".to_string()]),
        "marked set with image: image, not the default"
    );
    assert_eq!(metadata_event_id(&state, &tenant, fresh).await, fresh_before);
    assert_eq!(
        metadata_event_id(&state, &tenant, archived).await,
        archived_before,
        "archived channels are skipped"
    );
    let candidates = state
        .db
        .list_channels_with_stale_attachments_metadata(&relay_pubkey, None, 100_000)
        .await
        .expect("list");
    assert!(listed(candidates).is_empty(), "idempotent");
}

/// MAXPLAYER: make `count` channels whose live kind:39000 publishes none (a
/// bare tag) while their rows are unset, as after migration 100032; sorted
/// in the order the background re-sign visits them.
async fn stale_channels(
    state: &std::sync::Arc<crate::state::AppState>,
    tenant: &buzz_core::TenantContext,
    owner: &Keys,
    count: usize,
) -> Vec<Uuid> {
    let mut channels = Vec::new();
    for _ in 0..count {
        let channel_id = create_channel(state, tenant, owner, &[]).await;
        edit_channel(state, tenant, owner, channel_id, &[&["attachments"]])
            .await
            .expect("publish none");
        sqlx::query(
            "UPDATE channels SET attachment_types_set = false \
             WHERE community_id = $1 AND id = $2",
        )
        .bind(tenant.community().as_uuid())
        .bind(channel_id)
        .execute(state.db.pool())
        .await
        .expect("unset");
        channels.push(channel_id);
    }
    channels.sort();
    channels
}

/// MAXPLAYER: the background re-sign checks for shutdown before every
/// channel, not only between pages: shutdown begins while it re-signs the
/// first of two stale channels in one page; that one completes, the second
/// is left for the next start.
/// Mutation: check `shutting_down` only between pages → RED (the second
/// channel is re-signed).
#[tokio::test]
#[ignore = "requires Postgres"]
async fn background_resign_stops_before_the_next_channel_on_shutdown() {
    let state = state().await;
    let tenant = community(&state, "attachments-resign-stop").await;
    let owner = Keys::generate();
    let stale = stale_channels(&state, &tenant, &owner, 2).await;

    let (arrived, release) =
        crate::nip_fi_test_hooks::group_state_lock_hook::arm(tenant.community());
    let task = tokio::spawn({
        let state = std::sync::Arc::clone(&state);
        async move {
            crate::handlers::side_effects::reconcile_channel_attachment_metadata(&state, 100_000)
                .await
        }
    });
    tokio::time::timeout(std::time::Duration::from_secs(30), arrived)
        .await
        .expect("the re-sign reaches the first stale channel")
        .expect("the hook stays armed until it does");
    state
        .shutting_down
        .store(true, std::sync::atomic::Ordering::Release);
    release.notify_one();
    let summary = task
        .await
        .expect("re-sign task must not panic")
        .expect("re-sign");
    assert_eq!(summary.failed, 0);

    assert_eq!(
        attachments_tag(&group_state_tags(&state, &tenant, stale[0], 39000).await),
        Some(vec![
            "attachments".into(),
            "image".into(),
            "video".into(),
            "file".into()
        ]),
        "the channel in progress finishes"
    );
    assert_eq!(
        attachments_tag(&group_state_tags(&state, &tenant, stale[1], 39000).await),
        Some(vec!["attachments".to_string()]),
        "the next channel is left for the next start"
    );
}

/// MAXPLAYER: the background re-sign racing an owner's kind:9002 never
/// leaves its older read live. The re-sign has read the channel (unset, so
/// the default) and is held before it signs; the owner then sets `image`.
/// The 9002 waits for the 39000 replacement lock the re-sign holds, commits
/// after it, and publishes one second past the re-sign's 39000
/// (`emit_addressable_discovery_event`: created_at = max(now, live + 1)),
/// so the owner's choice is what stays live.
/// Mutation: read the channel outside the replacement lock, or sign at
/// `now` without the live + 1 floor → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn background_resign_racing_an_edit_leaves_the_edit_live() {
    let state = state().await;
    let tenant = community(&state, "attachments-resign-race").await;
    let owner = Keys::generate();
    let channel_id = stale_channels(&state, &tenant, &owner, 1).await[0];

    let (arrived, release) =
        crate::nip_fi_test_hooks::group_state_read_hook::arm(tenant.community());
    let resign = tokio::spawn({
        let state = std::sync::Arc::clone(&state);
        async move {
            crate::handlers::side_effects::reconcile_channel_attachment_metadata(&state, 100_000)
                .await
        }
    });
    tokio::time::timeout(std::time::Duration::from_secs(30), arrived)
        .await
        .expect("the re-sign reads the stale channel")
        .expect("the hook stays armed until it does");

    let edit = tokio::spawn({
        let state = std::sync::Arc::clone(&state);
        let tenant = tenant.clone();
        let owner = owner.clone();
        async move {
            edit_channel(&state, &tenant, &owner, channel_id, &[&["attachments", "image"]])
                .await
        }
    });
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        let waiting: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM pg_locks WHERE locktype = 'advisory' AND NOT granted \
             AND database = (SELECT oid FROM pg_database WHERE datname = current_database()))",
        )
        .fetch_one(state.db.pool())
        .await
        .expect("read lock waiters");
        if waiting || edit.is_finished() {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the edit neither finished nor waited for the held re-sign"
        );
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    release.notify_one();

    let summary = resign
        .await
        .expect("re-sign task must not panic")
        .expect("re-sign");
    assert_eq!(summary.failed, 0);
    edit.await
        .expect("edit task must not panic")
        .expect("the owner sets image");
    assert_eq!(
        stored_types(&state, &tenant, channel_id).await,
        Some(vec!["image".to_string()])
    );
    assert_eq!(
        attachments_tag(&group_state_tags(&state, &tenant, channel_id, 39000).await),
        Some(vec!["attachments".to_string(), "image".to_string()]),
        "the re-sign's older read must not stay live"
    );
}

/// MAXPLAYER: an unknown, differently cased or repeated value, or a second
/// `attachments` tag, refuses the whole edit and changes nothing.
/// Mutation: accept unknown values, or let a second tag through → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn bad_attachment_types_are_refused() {
    let state = state().await;
    let tenant = community(&state, "edit-attachments-bad").await;
    let owner = Keys::generate();
    let channel_id = create_channel(&state, &tenant, &owner, &[]).await;
    edit_channel(&state, &tenant, &owner, channel_id, &[&["attachments", "image"]])
        .await
        .expect("set image");
    for tags in [
        &[&["attachments", "pdf"][..]][..],
        &[&["attachments", "Image"]],
        &[&["attachments", "image", "image"]],
        &[&["attachments", "image"], &["attachments", "file"]],
        &[&["attachments", "file"], &["name", "x"], &["attachments"]],
    ] {
        let refused = edit_channel(&state, &tenant, &owner, channel_id, tags)
            .await
            .expect_err("refused");
        assert!(refused.contains("attachments"), "{tags:?}: {refused}");
        let channel = state
            .db
            .get_channel(tenant.community(), channel_id)
            .await
            .expect("channel");
        assert_eq!(channel.attachment_types, Some(vec!["image".into()]), "{tags:?}");
    }
}


/// MAXPLAYER: the attachment check runs on real ingest, for a message and for
/// an edit: a new (unset) channel passes an image through the check and
/// refuses audio; once an owner sets none, a disabled type is refused with the
/// restricted text and nothing is stored; once the type is enabled the same
/// event passes the check and only fails the blob lookup (no blob was uploaded
/// here).
/// Mutation: pass `None` as the channel at either `validate_event_imeta` call
/// site, check after `verify_imeta_blobs`, or enforce the stored set instead
/// of the effective one → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn ingest_refuses_disabled_attachment_types() {
    let state = state().await;
    let tenant = community(&state, "ingest-attachments").await;
    let owner = Keys::generate();
    let channel_id = create_channel(&state, &tenant, &owner, &[]).await;
    let h = channel_id.to_string();
    let hash = "ab".repeat(32);
    let image = [
        "imeta".to_string(),
        format!("url /media/{hash}.png"),
        "m image/png".into(),
        format!("x {hash}"),
        "size 10".into(),
    ];
    let file = [
        "imeta".to_string(),
        format!("url /media/{hash}.pdf"),
        "m application/pdf".into(),
        format!("x {hash}"),
        "size 10".into(),
    ];
    let send = |kind: u16, tags: Vec<Vec<String>>| {
        let state = state.clone();
        let tenant = tenant.clone();
        let owner = owner.clone();
        async move {
            let event = EventBuilder::new(Kind::Custom(kind), "see attached")
                .tags(tags.into_iter().map(|t| Tag::parse(t).unwrap()))
                .sign_with_keys(&owner)
                .expect("sign");
            match ingest_event(&state, &tenant, event, http_auth(&owner)).await {
                Ok(result) if result.accepted => Ok(result.event_id),
                Ok(result) => Err(result.message),
                Err(error) => Err(format!("{error:?}")),
            }
        }
    };
    let audio = [
        "imeta".to_string(),
        format!("url /media/{hash}.mp3"),
        "m audio/mpeg".into(),
        format!("x {hash}"),
        "size 10".into(),
    ];
    let past_check = send(9, vec![vec!["h".into(), h.clone()], image.to_vec()])
        .await
        .expect_err("no blob was uploaded");
    assert!(!past_check.contains("restricted"), "the default allows images: {past_check}");
    let refused = send(9, vec![vec!["h".into(), h.clone()], audio.to_vec()])
        .await
        .expect_err("audio is not in the default");
    assert!(
        refused.contains("restricted: audio attachments are disabled in this team"),
        "{refused}"
    );
    edit_channel(&state, &tenant, &owner, channel_id, &[&["attachments"]])
        .await
        .expect("the owner turns everything off");

    let before = count_kind(&state, &tenant, channel_id, 9).await;
    let refused = send(9, vec![vec!["h".into(), h.clone()], image.to_vec()])
        .await
        .expect_err("images are off");
    assert!(
        refused.contains("restricted: image attachments are disabled in this team"),
        "{refused}"
    );
    assert_eq!(count_kind(&state, &tenant, channel_id, 9).await, before);

    let message = send(9, vec![vec!["h".into(), h.clone()]])
        .await
        .expect("a message without attachments is accepted");
    let refused = send(
        40003,
        vec![vec!["h".into(), h.clone()], vec!["e".into(), message.clone()], file.to_vec()],
    )
    .await
    .expect_err("files are off for edits too");
    assert!(
        refused.contains("restricted: file attachments are disabled in this team"),
        "{refused}"
    );

    edit_channel(&state, &tenant, &owner, channel_id, &[&["attachments", "image"]])
        .await
        .expect("enable images");
    let past_check = send(9, vec![vec!["h".into(), h.clone()], image.to_vec()])
        .await
        .expect_err("no blob was uploaded");
    assert!(!past_check.contains("restricted"), "{past_check}");
    assert!(past_check.contains("invalid"), "{past_check}");
    let refused = send(
        40003,
        vec![vec!["h".into(), h], vec!["e".into(), message], file.to_vec()],
    )
    .await
    .expect_err("files are still off");
    assert!(refused.contains("restricted: file attachments"), "{refused}");
}

