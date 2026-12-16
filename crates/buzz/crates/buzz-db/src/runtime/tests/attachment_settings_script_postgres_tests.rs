//! MAXPLAYER: scripts/maintenance/mark_explicit_attachment_settings.sql
//! (docs/specs/team-attachment-setting.md §2.3) marks a channel's attachment
//! types as set exactly when an owner or admin chose them: a stored kind:9002
//! whose first-position tag is `attachments`, received once migration 100030
//! had run, in an active community. Everything else stays unset and so takes
//! the default. The script runs through `psql`, as the operator runs it.

use super::*;
use std::path::Path;
use std::process::Output;
use std::time::{Duration, Instant};

/// A migrated scratch database whose 100030 ran a day ago, so a 9002 can be
/// placed before or after it.
struct Fixture {
    pool: PgPool,
    scratch: ScratchDb,
}

impl Fixture {
    async fn new(prefix: &str) -> Self {
        let (pool, scratch) =
            ScratchDb::migrated(&crate::test_support::database_url(), prefix).await;
        sqlx::query(
            "UPDATE _sqlx_migrations SET installed_on = now() - interval '1 day' \
             WHERE version = 100030",
        )
        .execute(&pool)
        .await
        .expect("date 100030");
        Self { pool, scratch }
    }

    async fn community(&self, deletion_state: &str) -> Uuid {
        let community = Uuid::new_v4();
        sqlx::query("INSERT INTO communities (id, host, deletion_state) VALUES ($1, $2, $3)")
            .bind(community)
            .bind(format!("attach-script-{}.example", community.simple()))
            .bind(deletion_state)
            .execute(&self.pool)
            .await
            .expect("insert community");
        community
    }

    /// A channel holding `types`, unset, as 100032 leaves every existing row.
    async fn channel(&self, community: Uuid, types: &[&str]) -> Uuid {
        let channel = Uuid::new_v4();
        sqlx::query(
            "INSERT INTO channels (id, community_id, name, created_by, attachment_types) \
             VALUES ($1, $2, $3, $4, $5)",
        )
        .bind(channel)
        .bind(community)
        .bind(format!("attach-{}", channel.simple()))
        .bind(vec![7_u8; 32])
        .bind(types.iter().map(|t| t.to_string()).collect::<Vec<_>>())
        .execute(&self.pool)
        .await
        .expect("insert channel");
        channel
    }

    /// A stored kind:9002 in `channel` with `tags` (JSON), received `age` ago.
    async fn edit(&self, community: Uuid, channel: Uuid, tags: &str, age: &str) {
        sqlx::query(
            "INSERT INTO events (community_id, id, pubkey, created_at, kind, tags, content, sig, \
                                 received_at, channel_id) \
             VALUES ($1, $2, $3, now() - $4::interval, 9002, $5::jsonb, '', $6, \
                     now() - $4::interval, $7)",
        )
        .bind(community)
        .bind(Uuid::new_v4().as_bytes().repeat(2))
        .bind(vec![7_u8; 32])
        .bind(age)
        .bind(tags)
        .bind(vec![1_u8; 64])
        .bind(channel)
        .execute(&self.pool)
        .await
        .expect("insert 9002");
    }

    /// (attachment_types_set, attachment_types) of `channel`.
    async fn setting(&self, channel: Uuid) -> (bool, Vec<String>) {
        sqlx::query_as("SELECT attachment_types_set, attachment_types FROM channels WHERE id = $1")
            .bind(channel)
            .fetch_one(&self.pool)
            .await
            .expect("read setting")
    }

    /// Run the shipped script with `psql -At`, as the usage line runs it.
    async fn run_script(&self) -> Output {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        tokio::time::timeout(
            Duration::from_secs(60),
            tokio::process::Command::new("psql")
                .args(["-X", "-A", "-t", "-v", "ON_ERROR_STOP=1", "-f"])
                .arg(root.join("scripts/maintenance/mark_explicit_attachment_settings.sql"))
                .arg("--dbname")
                .arg(self.scratch.url())
                .kill_on_drop(true)
                .output(),
        )
        .await
        .expect("script finishes")
        .expect("run psql")
    }
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

/// Bare and non-empty `attachments` tags after 100030 mark the channel and
/// keep the chosen set (none included). A 9002 from before 100030, a tag
/// whose first element is not `attachments` (`["name","attachments"]`), a
/// channel without any 9002 and a channel of a community being deleted stay
/// unset. The validation query prints 0, and a rerun marks nothing.
/// Mutation: drop the `received_at >= cutoff` filter, match `attachments` at
/// any position, skip the community state check, or overwrite the types →
/// RED.
#[tokio::test]
#[ignore = "requires Postgres and psql"]
async fn script_marks_exactly_the_channels_whose_owner_chose() {
    let f = Fixture::new("attach_script").await;
    let active = f.community("active").await;
    let quiescing = f.community("quiescing").await;

    let bare = f.channel(active, &[]).await;
    f.edit(active, bare, r#"[["h","x"],["attachments"]]"#, "1 hour")
        .await;
    let image = f.channel(active, &["image"]).await;
    f.edit(active, image, r#"[["h","x"],["attachments","image"]]"#, "1 hour")
        .await;
    let before = f.channel(active, &[]).await;
    f.edit(active, before, r#"[["h","x"],["attachments","image"]]"#, "2 days")
        .await;
    let false_positive = f.channel(active, &[]).await;
    f.edit(active, false_positive, r#"[["h","x"],["name","attachments"]]"#, "1 hour")
        .await;
    let untouched = f.channel(active, &[]).await;
    let deleting = f.channel(quiescing, &["file"]).await;
    f.edit(quiescing, deleting, r#"[["h","x"],["attachments","file"]]"#, "1 hour")
        .await;

    let first = f.run_script().await;
    assert!(
        first.status.success(),
        "{} {}",
        text(&first.stdout),
        text(&first.stderr)
    );
    assert!(
        text(&first.stderr).contains("marked 2 channel(s) as set"),
        "{}",
        text(&first.stderr)
    );
    assert_eq!(
        text(&first.stdout).lines().last().map(str::trim),
        Some("0"),
        "validation: {}",
        text(&first.stdout)
    );
    assert_eq!(f.setting(bare).await, (true, vec![]), "explicit none stays none");
    assert_eq!(f.setting(image).await, (true, vec!["image".to_string()]));
    assert_eq!(f.setting(before).await, (false, vec![]), "before 100030");
    assert_eq!(f.setting(false_positive).await, (false, vec![]), "not an attachments tag");
    assert_eq!(f.setting(untouched).await, (false, vec![]));
    assert_eq!(
        f.setting(deleting).await,
        (false, vec!["file".to_string()]),
        "a community being deleted is not touched"
    );

    let rerun = f.run_script().await;
    assert!(rerun.status.success(), "{}", text(&rerun.stderr));
    assert!(
        text(&rerun.stderr).contains("marked 0 channels"),
        "{}",
        text(&rerun.stderr)
    );
    assert_eq!(text(&rerun.stdout).lines().last().map(str::trim), Some("0"));
    assert_eq!(f.setting(bare).await, (true, vec![]));
    assert_eq!(f.setting(image).await, (true, vec!["image".to_string()]));
}

/// A community whose deletion lock is held stops the script after the 5 s
/// lock_timeout with an error naming the community, instead of waiting
/// forever; nothing in that batch changes, and a rerun once the lock is free
/// marks the channel.
/// Mutation: drop `SET lock_timeout` (the script then waits for the lock
/// until the 60 s harness timeout) → RED.
#[tokio::test]
#[ignore = "requires Postgres and psql"]
async fn script_fails_fast_and_clearly_on_a_held_deletion_lock() {
    let f = Fixture::new("attach_script_lock").await;
    let community = f.community("active").await;
    let chosen = f.channel(community, &["video"]).await;
    f.edit(community, chosen, r#"[["h","x"],["attachments","video"]]"#, "1 hour")
        .await;

    let mut deletion = f.pool.acquire().await.expect("deletion session");
    sqlx::query("SELECT pg_advisory_lock(hashtextextended('buzz-community-deletion:' || $1::text, 0))")
        .bind(community)
        .execute(&mut *deletion)
        .await
        .expect("hold the deletion lock");

    let started = Instant::now();
    let blocked = f.run_script().await;
    let waited = started.elapsed();
    assert!(!blocked.status.success(), "{}", text(&blocked.stdout));
    let stderr = text(&blocked.stderr);
    assert!(
        stderr.contains(&format!("could not lock community {community}")),
        "{stderr}"
    );
    assert!(stderr.contains("rerun the script"), "{stderr}");
    assert!(waited >= Duration::from_secs(5), "{waited:?}");
    assert!(waited < Duration::from_secs(30), "{waited:?}");
    assert_eq!(f.setting(chosen).await, (false, vec!["video".to_string()]));

    sqlx::query("SELECT pg_advisory_unlock(hashtextextended('buzz-community-deletion:' || $1::text, 0))")
        .bind(community)
        .execute(&mut *deletion)
        .await
        .expect("release the deletion lock");
    let rerun = f.run_script().await;
    assert!(rerun.status.success(), "{}", text(&rerun.stderr));
    assert_eq!(f.setting(chosen).await, (true, vec!["video".to_string()]));
}
