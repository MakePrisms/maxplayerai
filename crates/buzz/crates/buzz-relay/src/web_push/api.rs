//! Device registration is a two-phase proof: a signed request and receipt
//! of a random secret encrypted for that browser. Neither alone activates it.
use super::*;
use crate::{access::AccessSlot, api::bridge::authenticate_member_post};
use axum::{
    body::Bytes,
    extract::{DefaultBodyLimit, OriginalUri, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
    Json,
};
use hmac::{Hmac, KeyInit, Mac};
use serde_json::json;
use sqlx::Row;
use std::collections::BTreeMap;

pub(super) fn routes() -> Router<Arc<AppState>> {
    let mut r = Router::new().route("/v1/chat/push/key", get(key));
    for op in ["register", "confirm", "settings", "test", "revoke", "focus"] {
        r = r.route(&format!("/v1/chat/push/{op}"), post(handle));
    }
    r.layer(DefaultBodyLimit::max(32768))
}
async fn key() -> impl IntoResponse {
    let v = SERVICE
        .get()
        .map(|s| json!({"enabled":true,"previews":true,"key":s.current.public_key(),"key_id":key_id(&s.current)}))
        .unwrap_or(json!({"enabled":false}));
    ([("cache-control", "no-store")], Json(v))
}

#[derive(Deserialize)]
struct Registration {
    installation: Uuid,
    #[serde(flatten)]
    sub: Subscription,
    key_id: String,
    teams: Vec<Uuid>,
    // Older clients offered mentions & replies, not all messages.
    #[serde(default)]
    all_messages: bool,
    // Only upgraded clients show the lock-screen notice at registration.
    #[serde(default)]
    previews: bool,
}
#[derive(Deserialize)]
struct Device {
    generation: Uuid,
    challenge: Option<String>,
    team: Option<Uuid>,
    mode: Option<String>,
    default_mode: Option<String>,
    previews: Option<bool>,
    #[serde(default)]
    apply_all: bool,
    revision: Option<i64>,
    token: Option<String>,
}
type ApiResult<T> = Result<T, StatusCode>;
const BAD: StatusCode = StatusCode::BAD_REQUEST;
const STALE: StatusCode = StatusCode::CONFLICT;
const GONE: StatusCode = StatusCode::NOT_FOUND;
const BUSY: StatusCode = StatusCode::TOO_MANY_REQUESTS;
const OFF: StatusCode = StatusCode::SERVICE_UNAVAILABLE;
fn internal<E>(_: E) -> StatusCode {
    StatusCode::INTERNAL_SERVER_ERROR
}
fn digest(s: &str) -> Vec<u8> {
    Sha256::digest(s.as_bytes()).to_vec()
}
fn secret() -> String {
    B64.encode(rand::random::<[u8; 32]>())
}

// Bound DB work even for unauthenticated capability calls. A trusted reverse
// proxy must overwrite the configured client IP header. Do not log keys.
fn permit(key: String, limit: u32) -> bool {
    use std::sync::{
        atomic::{AtomicU32, Ordering},
        LazyLock,
    };
    static LIMITS: LazyLock<moka::sync::Cache<String, Arc<AtomicU32>>> = LazyLock::new(|| {
        moka::sync::Cache::builder()
            .max_capacity(32768)
            .time_to_live(std::time::Duration::from_secs(60))
            .build()
    });
    LIMITS
        .get_with(key, || Arc::new(AtomicU32::new(0)))
        .fetch_add(1, Ordering::Relaxed)
        < limit
}

async fn handle(
    State(state): State<Arc<AppState>>,
    slot: AccessSlot,
    OriginalUri(uri): OriginalUri,
    peer: Option<axum::Extension<axum::extract::ConnectInfo<std::net::SocketAddr>>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let path = uri.path();
    let Some(op) = path.strip_prefix("/v1/chat/push/") else {
        return BAD.into_response();
    };
    if !enabled() && op != "revoke" {
        return OFF.into_response();
    }
    let ip = crate::access::client_ip(&headers, state.config.client_ip_header.as_ref())
        .or_else(|| peer.map(|axum::Extension(axum::extract::ConnectInfo(addr))| addr.ip()));
    if !permit(
        format!("{op}:{ip:?}"),
        match op {
            "focus" => 1200,
            "register" | "test" => 60,
            _ => 240,
        },
    ) {
        return BUSY.into_response();
    }
    let pool = state.db.pool();
    let result = if matches!(op, "revoke" | "focus") {
        let Some(tenant) = crate::nip_fi_shadow::bind_tenant(&state, &headers).await else {
            return GONE.into_response();
        };
        capability(pool, *tenant.community().as_uuid(), op, &body).await
    } else {
        let (tenant, pk) =
            match authenticate_member_post(&state, &slot, &headers, path, &body).await {
                Ok(auth) => auth,
                Err(response) => return response,
            };
        let c = *tenant.community().as_uuid();
        if op == "register" {
            register(pool, c, pk.to_bytes(), &body).await
        } else {
            signed(pool, c, pk.to_bytes(), op, &body).await
        }
    };
    match result {
        Ok(v) => ([("cache-control", "no-store")], Json(v)).into_response(),
        Err(code) => (code, Json(json!({"error":code.canonical_reason()}))).into_response(),
    }
}

async fn capability(pool: &PgPool, c: Uuid, op: &str, body: &[u8]) -> ApiResult<Value> {
    let d: Device = serde_json::from_slice(body).map_err(|_| BAD)?;
    let g = d.generation;
    let token = digest(&d.token.ok_or(BAD)?);
    let revoke = op == "revoke";
    if !revoke && !permit(format!("focus:{g}"), 60) {
        return Err(BUSY);
    }
    let found=sqlx::query("SELECT 1 FROM web_push_devices WHERE community_id=$1 AND generation=$2 AND (CASE WHEN $3 THEN revoke_hash ELSE focus_hash END)=$4 AND active")
        .bind(c).bind(g).bind(revoke).bind(&token).fetch_optional(pool).await.map_err(internal)?.is_some();
    if found {
        if revoke {
            remove(pool, c, g).await.map_err(internal)?;
        } else {
            let mut tx = buzz_db::begin_web_push(pool, c).await.map_err(internal)?;
            sqlx::query("UPDATE web_push_devices SET focus_team=$3,focus_until=now()+interval '30 seconds' WHERE community_id=$1 AND generation=$2 AND focus_hash=$4 AND active")
                .bind(c).bind(g).bind(d.team).bind(token).execute(tx.conn()).await.map_err(internal)?;
            tx.commit().await.map_err(internal)?;
        }
    } else if !revoke {
        return Err(GONE);
    }
    Ok(json!({"ok":true}))
}

async fn register(pool: &PgPool, c: Uuid, owner: [u8; 32], body: &[u8]) -> ApiResult<Value> {
    let svc = SERVICE.get().ok_or(OFF)?;
    let r: Registration = serde_json::from_slice(body).map_err(|_| BAD)?;
    if r.key_id != key_id(&svc.current) || r.teams.len() > 256 {
        return Err(BAD);
    }
    transport::validate(&r.sub).map_err(|_| BAD)?;
    let mut mac = Hmac::<Sha256>::new_from_slice(svc.keys.secret_key().as_secret_bytes())
        .map_err(internal)?;
    mac.update(b"Maxplayer web push endpoint v1:");
    mac.update(r.sub.endpoint.as_bytes());
    let hash = mac.finalize().into_bytes().to_vec();
    if !permit(format!("endpoint:{}", hex::encode(&hash)), 5)
        || !permit(format!("register:{}", hex::encode(owner)), 10)
    {
        return Err(BUSY);
    }
    let g = Uuid::new_v4();
    let challenge = secret();
    let binding = Binding {
        generation: g,
        community: c,
        owner: hex::encode(owner),
        sub: r.sub,
        key_id: r.key_id,
    };
    let sealed = seal_secret(
        &svc.keys,
        &serde_json::to_string(&binding).map_err(internal)?,
    )
    .map_err(internal)?;
    let mut tx = buzz_db::begin_web_push(pool, c).await.map_err(internal)?;
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1,42))")
        .bind(hex::encode(owner))
        .execute(tx.conn())
        .await
        .map_err(internal)?;
    let existing=sqlx::query("SELECT generation,owner,installation,active,created_at>now()-interval '30 seconds' AS recent FROM web_push_devices WHERE community_id=$1 AND (endpoint_digest=$2 OR (owner=$3 AND installation=$4)) FOR UPDATE")
        .bind(c).bind(&hash).bind(owner.as_slice()).bind(r.installation).fetch_all(tx.conn()).await.map_err(internal)?;
    for row in existing {
        if row.get::<Vec<u8>, _>("owner") != owner || row.get::<bool, _>("active") {
            return Err(STALE);
        }
        if row.get::<bool, _>("recent") {
            return Err(BUSY);
        }
        clear(tx.conn(), c, row.get("generation"))
            .await
            .map_err(internal)?;
    }
    let count: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM web_push_devices WHERE community_id=$1 AND owner=$2",
    )
    .bind(c)
    .bind(owner.as_slice())
    .fetch_one(tx.conn())
    .await
    .map_err(internal)?;
    if count >= 10 {
        return Err(BUSY);
    }
    let inserted=sqlx::query("INSERT INTO web_push_devices(community_id,generation,installation,owner,endpoint_digest,sealed,challenge_hash,default_mode,previews) VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9) ON CONFLICT DO NOTHING")
        .bind(c).bind(g).bind(r.installation).bind(owner.as_slice()).bind(hash).bind(sealed).bind(digest(&challenge))
        .bind(if r.all_messages { "all" } else { "mentions" }).bind(r.previews)
        .execute(tx.conn()).await.map_err(internal)?;
    if inserted.rows_affected() != 1 {
        return Err(STALE);
    }
    seed_teams(tx.conn(), c, g, &owner, &r.teams, r.all_messages)
        .await
        .map_err(internal)?;
    tx.commit().await.map_err(internal)?;
    let msg = json!({"v":1,"reason":"confirm","generation":g,"installation":r.installation,"challenge":challenge});
    let sent = svc.current.send(&binding.sub, &msg, 300).await;
    confirmation_result(pool, c, g, sent).await
}

async fn seed_teams(
    conn: &mut sqlx::PgConnection,
    c: Uuid,
    g: Uuid,
    owner: &[u8; 32],
    teams: &[Uuid],
    all_messages: bool,
) -> sqlx::Result<()> {
    sqlx::query("INSERT INTO web_push_teams(community_id,generation,owner,team,mode)
        SELECT $1,$2,$3,m.channel_id,$5 FROM channel_members m JOIN channels ch ON ch.community_id=m.community_id AND ch.id=m.channel_id
        WHERE m.community_id=$1 AND m.pubkey=$3 AND m.channel_id=ANY($4) AND m.removed_at IS NULL AND ch.channel_type='stream' AND ch.visibility='private' AND ch.deleted_at IS NULL AND ch.archived_at IS NULL AND ch.ttl_seconds IS NULL")
        .bind(c).bind(g).bind(owner.as_slice()).bind(teams).bind(if all_messages { "all" } else { "mentions" })
        .execute(conn).await?;
    Ok(())
}

async fn confirmation_result(
    pool: &PgPool,
    c: Uuid,
    g: Uuid,
    sent: anyhow::Result<Outcome>,
) -> ApiResult<Value> {
    if !matches!(sent, Ok(Outcome::Accepted)) {
        remove(pool, c, g).await.map_err(internal)?;
        return Err(StatusCode::BAD_GATEWAY);
    }
    Ok(json!({"generation":g}))
}

async fn signed(
    pool: &PgPool,
    c: Uuid,
    owner: [u8; 32],
    op: &str,
    body: &[u8],
) -> ApiResult<Value> {
    let d: Device = serde_json::from_slice(body).map_err(|_| BAD)?;
    let g = d.generation;
    let mut tx = buzz_db::begin_web_push(pool, c).await.map_err(internal)?;
    let row=sqlx::query("SELECT active,revision,default_mode,previews,sealed,last_test>now()-interval '30 seconds' AS recent FROM web_push_devices WHERE community_id=$1 AND generation=$2 AND owner=$3 FOR UPDATE")
        .bind(c).bind(g).bind(owner.as_slice()).fetch_optional(tx.conn()).await.map_err(internal)?.ok_or(GONE)?;
    let active = row.get::<bool, _>("active");
    let mut revision = row.get::<i64, _>("revision");
    let mut previews: bool = row.get("previews");
    let mut default_mode: String = row.get("default_mode");
    let mut response = json!({"generation":g});
    if op == "confirm" {
        let token = secret();
        let focus = secret();
        let activated=sqlx::query("UPDATE web_push_devices SET active=true,challenge_hash=NULL,revoke_hash=$4,focus_hash=$5 WHERE community_id=$1 AND generation=$2 AND NOT active AND challenge_hash=$3 AND created_at > clock_timestamp()-interval '5 minutes'")
            .bind(c).bind(g).bind(digest(&d.challenge.ok_or(BAD)?)).bind(digest(&token)).bind(digest(&focus))
            .execute(tx.conn()).await.map_err(internal)?;
        if activated.rows_affected() != 1 {
            return Err(GONE);
        }
        sqlx::query("UPDATE web_push_teams SET updated_at=clock_timestamp() WHERE community_id=$1 AND generation=$2").bind(c).bind(g).execute(tx.conn()).await.map_err(internal)?;
        response["token"] = json!(token);
        response["focus_token"] = json!(focus);
    } else if !active {
        return Err(GONE);
    } else if op == "test" {
        if row.get::<Option<bool>, _>("recent") == Some(true) {
            return Err(BUSY);
        }
        sqlx::query(
            "UPDATE web_push_devices SET last_test=now() WHERE community_id=$1 AND generation=$2",
        )
        .bind(c)
        .bind(g)
        .execute(tx.conn())
        .await
        .map_err(internal)?;
        tx.commit().await.map_err(internal)?;
        let msg = json!({"v":1,"reason":"test","generation":g});
        return match deliver(g, row.get("sealed"), &msg, 60).await {
            Ok(Outcome::Accepted) => Ok(json!({"ok":true})),
            Ok(Outcome::Gone) => {
                remove(pool, c, g).await.map_err(internal)?;
                Err(GONE)
            }
            _ => Err(StatusCode::BAD_GATEWAY),
        };
    } else if let Some(enabled) = d.previews {
        if d.revision != Some(revision) {
            return Err(STALE);
        }
        if d.team.is_some() || d.mode.is_some() || d.default_mode.is_some() || d.apply_all {
            return Err(BAD);
        }
        previews = enabled;
        revision = sqlx::query_scalar(
            "UPDATE web_push_devices SET previews=$3,revision=revision+1
             WHERE community_id=$1 AND generation=$2 RETURNING revision",
        )
        .bind(c)
        .bind(g)
        .bind(previews)
        .fetch_one(tx.conn())
        .await
        .map_err(internal)?;
    } else if d.default_mode.is_some() || d.apply_all {
        if d.revision != Some(revision) {
            return Err(STALE);
        }
        if d.team.is_some() || d.mode.is_some() {
            return Err(BAD);
        }
        if let Some(mode) = d.default_mode {
            if d.apply_all || !matches!(mode.as_str(), "all" | "mentions" | "muted") {
                return Err(BAD);
            }
            default_mode = mode;
        } else {
            // Apply the stored value, not a potentially stale client copy.
            sqlx::query(
                "INSERT INTO web_push_teams(community_id,generation,owner,team,mode)
                 SELECT $1,$2,$3,m.channel_id,$4 FROM channel_members m
                 JOIN channels ch ON ch.community_id=m.community_id AND ch.id=m.channel_id
                 WHERE m.community_id=$1 AND m.pubkey=$3 AND m.removed_at IS NULL
                   AND ch.channel_type='stream' AND ch.visibility='private'
                   AND ch.deleted_at IS NULL AND ch.archived_at IS NULL AND ch.ttl_seconds IS NULL
                 ON CONFLICT (community_id,generation,team) DO UPDATE
                 SET mode=excluded.mode,updated_at=clock_timestamp()",
            )
            .bind(c).bind(g).bind(owner.as_slice()).bind(&default_mode)
            .execute(tx.conn()).await.map_err(internal)?;
        }
        revision = sqlx::query_scalar(
            "UPDATE web_push_devices SET default_mode=$3,revision=revision+1
             WHERE community_id=$1 AND generation=$2 RETURNING revision",
        )
        .bind(c).bind(g).bind(&default_mode)
        .fetch_one(tx.conn()).await.map_err(internal)?;
    } else if let Some(team) = d.team {
        if d.revision != Some(revision) {
            return Err(STALE);
        }
        let mode = d.mode.ok_or(BAD)?;
        if !matches!(mode.as_str(), "all" | "mentions" | "muted") {
            return Err(BAD);
        }
        let changed=sqlx::query("INSERT INTO web_push_teams(community_id,generation,owner,team,mode)
            SELECT $1,$2,$3,$4,$5 FROM channel_members m JOIN channels ch ON ch.community_id=m.community_id AND ch.id=m.channel_id
            WHERE m.community_id=$1 AND m.pubkey=$3 AND m.channel_id=$4 AND m.removed_at IS NULL AND ch.channel_type='stream' AND ch.visibility='private' AND ch.deleted_at IS NULL AND ch.archived_at IS NULL AND ch.ttl_seconds IS NULL
            ON CONFLICT (community_id,generation,team) DO UPDATE SET mode=excluded.mode,updated_at=clock_timestamp()")
            .bind(c).bind(g).bind(owner.as_slice()).bind(team).bind(mode).execute(tx.conn()).await.map_err(internal)?;
        if changed.rows_affected() != 1 {
            return Err(GONE);
        }
        revision=sqlx::query_scalar("UPDATE web_push_devices SET revision=revision+1 WHERE community_id=$1 AND generation=$2 RETURNING revision")
            .bind(c).bind(g).fetch_one(tx.conn()).await.map_err(internal)?;
    }
    let modes:BTreeMap<Uuid,String>=sqlx::query_as::<_,(Uuid,String)>("SELECT t.team,t.mode FROM web_push_teams t JOIN channel_members m ON m.community_id=t.community_id AND m.channel_id=t.team AND m.pubkey=t.owner
        WHERE t.community_id=$1 AND t.generation=$2 AND m.removed_at IS NULL AND (m.last_rejoined_at IS NULL OR m.last_rejoined_at<=t.updated_at) AND m.joined_at<=t.updated_at")
        .bind(c).bind(g).fetch_all(tx.conn()).await.map_err(internal)?.into_iter().collect();
    tx.commit().await.map_err(internal)?;
    response["previews"] = json!(previews);
    response["default_mode"] = json!(default_mode);
    response["modes"] = json!(modes);
    response["revision"] = json!(revision);
    Ok(response)
}

#[cfg(test)]
mod postgres_tests {
    use super::*;
    use crate::handlers::group_state_postgres_tests::{community, create_channel, state};
    #[test]
    fn legacy_registration_keeps_mentions() {
        let mut body = json!({
            "installation": Uuid::new_v4(), "teams": [], "key_id": "key",
            "auth": "test", "p256dh": "test", "endpoint": "test"
        });
        let legacy: Registration = serde_json::from_value(body.clone()).unwrap();
        assert!(!legacy.all_messages);
        assert!(!legacy.previews);
        body["previews"] = json!(true);
        body["all_messages"] = json!(true);
        let current: Registration = serde_json::from_value(body).unwrap();
        assert!(current.all_messages);
        assert!(current.previews);
    }

    #[test]
    fn limits_are_independent() {
        let k = Uuid::new_v4().to_string();
        assert!(permit(k.clone(), 1));
        assert!(!permit(k.clone(), 1));
        assert!(permit(format!("other:{k}"), 1));
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn device_defaults_snapshot_on_join_and_apply_only_on_request() -> anyhow::Result<()> {
        let state = state().await;
        let tenant = community(&state, "push-defaults").await;
        let keys = nostr::Keys::generate();
        let owner = keys.public_key().to_bytes();
        let pool = state.db.pool();
        let c = *tenant.community().as_uuid();
        let phone = Uuid::new_v4();
        let laptop = Uuid::new_v4();
        let mut tx = buzz_db::begin_web_push(pool, c).await?;
        for g in [phone, laptop] {
            sqlx::query("INSERT INTO web_push_devices(community_id,generation,installation,owner,endpoint_digest,sealed,active) VALUES($1,$2,gen_random_uuid(),$3,$4,'test',true)")
                .bind(c).bind(g).bind(owner.as_slice()).bind(g.as_bytes().as_slice()).execute(tx.conn()).await?;
        }
        tx.commit().await?;
        let settings = |data: Value| async move {
            signed(pool, c, owner, "settings", data.to_string().as_bytes()).await
        };
        let first = create_channel(&state, &tenant, &keys, &[&["visibility", "private"]]).await;
        let saved = settings(json!({"generation":phone,"revision":1,"default_mode":"mentions"})).await.unwrap();
        assert_eq!(saved["modes"][first.to_string()], "all");
        assert_eq!(saved["default_mode"], "mentions");
        let next = create_channel(&state, &tenant, &keys, &[&["visibility", "private"]]).await;
        assert_eq!(settings(json!({"generation":phone,"revision":2,"team":next,"mode":"all"})).await, Err(STALE));
        let snapshot = settings(json!({"generation":phone})).await.unwrap();
        assert_eq!(snapshot["modes"][next.to_string()], "mentions");
        assert_eq!(snapshot["modes"][first.to_string()], "all");
        let applied = settings(json!({"generation":phone,"revision":3,"apply_all":true})).await.unwrap();
        assert_eq!(applied["modes"][first.to_string()], "mentions");
        let other = settings(json!({"generation":laptop})).await.unwrap();
        assert_eq!(other["previews"], false);
        let enable = json!({"generation":laptop,"revision":other["revision"],"previews":true});
        let enabled = settings(enable.clone()).await.unwrap();
        assert_eq!(enabled["previews"], true);
        assert_eq!(enabled["modes"], other["modes"]);
        assert_eq!(settings(enable).await, Err(STALE));
        assert_eq!(
            settings(json!({"generation":phone})).await.unwrap()["previews"],
            false
        );
        let off =
            settings(json!({"generation":laptop,"revision":enabled["revision"],"previews":false}))
                .await
                .unwrap();
        assert_eq!(off["previews"], false);
        assert_eq!(other["modes"][first.to_string()], "all");
        assert_eq!(other["modes"][next.to_string()], "all");

        for invalid in [
            json!({"generation":phone,"revision":4,"default_mode":"all","apply_all":true}),
            json!({"generation":phone,"revision":4,"default_mode":"muted","team":first,"mode":"all"}),
            json!({"generation":phone,"revision":4,"default_mode":"unknown"}),
        ] {
            assert_eq!(settings(invalid).await, Err(BAD));
        }

        use buzz_core::channel::MemberRole;
        let inviter = nostr::Keys::generate();
        let invited = create_channel(&state, &tenant, &inviter, &[&["visibility", "private"]]).await;
        let actor = inviter.public_key();
        let community = tenant.community();
        state.db.add_member(community, invited, &owner, MemberRole::Member, Some(actor.as_bytes())).await?;
        let joined = settings(json!({"generation":phone})).await.unwrap();
        assert_eq!(joined["revision"], 5);
        assert_eq!(joined["modes"][invited.to_string()], "mentions");
        let muted = settings(json!({"generation":phone,"revision":5,"team":invited,"mode":"muted"})).await.unwrap();
        state.db.add_member(community, invited, &owner, MemberRole::Admin, Some(actor.as_bytes())).await?;
        assert_eq!(settings(json!({"generation":phone})).await.unwrap(), muted);
        state.db.remove_member(community, invited, &owner, &owner).await?;
        state.db.add_member(community, invited, &owner, MemberRole::Member, Some(actor.as_bytes())).await?;
        let rejoined = settings(json!({"generation":phone})).await.unwrap();
        assert_eq!(rejoined["revision"], 7);
        assert_eq!(rejoined["modes"][invited.to_string()], "mentions");
        Ok(())
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn failed_confirmation_releases_endpoint_and_teams_for_retry() -> anyhow::Result<()> {
        let state = state().await;
        let tenant = community(&state, "failed-push").await;
        let pool = state.db.pool();
        let c = *tenant.community().as_uuid();
        for result in [
            Ok(Outcome::Retry(10)),
            Ok(Outcome::Gone),
            Err(anyhow::anyhow!("network")),
        ] {
            let g = Uuid::new_v4();
            let mut tx = buzz_db::begin_web_push(pool, c).await?;
            sqlx::query("INSERT INTO web_push_devices(community_id,generation,installation,owner,endpoint_digest,sealed) VALUES ($1,$2,gen_random_uuid(),$3,'same endpoint','sealed')")
                .bind(c).bind(g).bind([7u8;32].as_slice()).execute(tx.conn()).await?;
            sqlx::query("INSERT INTO web_push_teams(community_id,generation,owner,team) VALUES($1,$2,$3,gen_random_uuid())")
                .bind(c).bind(g).bind([7u8;32].as_slice()).execute(tx.conn()).await?;
            tx.commit().await?;
            assert_eq!(
                confirmation_result(pool, c, g, result).await,
                Err(StatusCode::BAD_GATEWAY)
            );
            assert_eq!(
                sqlx::query_scalar::<_, i64>(
                    "SELECT count(*) FROM web_push_teams WHERE community_id=$1"
                )
                .bind(c)
                .fetch_one(pool)
                .await?,
                0
            );
        }
        Ok(())
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn confirmation_settings_and_capability_isolation() -> anyhow::Result<()> {
        let state = state().await;
        let tenant = community(&state, "push-lifecycle").await;
        let keys = nostr::Keys::generate();
        let team = create_channel(&state, &tenant, &keys, &[&["visibility", "private"]]).await;
        let c = *tenant.community().as_uuid();
        let pool = state.db.pool();
        let owner = keys.public_key().to_bytes();
        let g = Uuid::new_v4();
        let mut tx = buzz_db::begin_web_push(pool, c).await?;
        sqlx::query("INSERT INTO web_push_devices(community_id,generation,installation,owner,endpoint_digest,sealed,challenge_hash) VALUES($1,$2,gen_random_uuid(),$3,'test','test',$4)")
            .bind(c).bind(g).bind(owner.as_slice()).bind(digest("proof")).execute(tx.conn()).await?;
        seed_teams(tx.conn(), c, g, &owner, &[team], true).await?;
        tx.commit().await?;
        let confirm = json!({"generation":g,"challenge":"proof"}).to_string();
        assert_eq!(
            signed(pool, c, [0; 32], "confirm", confirm.as_bytes()).await,
            Err(GONE)
        );
        assert_eq!(
            signed(
                pool,
                c,
                owner,
                "confirm",
                confirm.replace("proof", "wrong").as_bytes()
            )
            .await,
            Err(GONE)
        );
        let device = signed(pool, c, owner, "confirm", confirm.as_bytes())
            .await
            .unwrap();
        assert_eq!(
            signed(pool, c, owner, "confirm", confirm.as_bytes()).await,
            Err(GONE)
        );
        assert_eq!(device["modes"][team.to_string()], "all");
        let settings = json!({"generation":g,"team":team,"revision":0,"mode":"muted"}).to_string();
        let saved = signed(pool, c, owner, "settings", settings.as_bytes())
            .await
            .unwrap();
        assert_eq!(saved["modes"][team.to_string()], "muted");
        assert_eq!(
            signed(pool, c, owner, "settings", settings.as_bytes()).await,
            Err(STALE)
        );
        sqlx::query("UPDATE channel_members SET sync_modified_at=clock_timestamp() WHERE community_id=$1 AND channel_id=$2 AND pubkey=$3").bind(c).bind(team).bind(owner.as_slice()).execute(pool).await?;
        let read = json!({"generation":g}).to_string();
        assert_eq!(
            signed(pool, c, owner, "settings", read.as_bytes())
                .await
                .unwrap()["modes"][team.to_string()],
            "muted"
        );
        let focus = json!({"generation":g,"team":team,"token":device["focus_token"]}).to_string();
        capability(pool, c, "focus", focus.as_bytes())
            .await
            .unwrap();
        capability(pool, c, "revoke", focus.as_bytes())
            .await
            .unwrap();
        let revoke = json!({"generation":g,"token":device["token"]}).to_string();
        assert_eq!(
            capability(pool, c, "focus", revoke.as_bytes()).await,
            Err(GONE)
        );
        capability(pool, c, "focus", focus.as_bytes())
            .await
            .unwrap();
        for _ in 0..2 {
            capability(pool, c, "revoke", revoke.as_bytes())
                .await
                .unwrap();
        }
        assert_eq!(
            capability(pool, c, "focus", focus.as_bytes()).await,
            Err(GONE)
        );
        assert_eq!(
            sqlx::query_scalar::<_, i64>(
                "SELECT count(*) FROM web_push_teams WHERE community_id=$1 AND generation=$2"
            )
            .bind(c)
            .bind(g)
            .fetch_one(pool)
            .await?,
            0
        );
        Ok(())
    }
}
