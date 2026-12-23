//! Browser Web Push. No dependency on the native gateway or its leases.
mod api;
pub(crate) mod events;
mod transport;

use crate::{
    maxplayer_webhooks::{open_secret, seal_secret},
    state::AppState,
};
use axum::Router;
use base64::{engine::general_purpose::URL_SAFE_NO_PAD as B64, Engine};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use sqlx::PgPool;
use std::sync::{Arc, OnceLock};
use transport::{Outcome, Transport};
use uuid::Uuid;

#[derive(Serialize, Deserialize)]
struct Subscription {
    endpoint: String,
    p256dh: String,
    auth: String,
}
#[derive(Serialize, Deserialize)]
struct Binding {
    generation: Uuid,
    owner: String,
    community: Uuid,
    key_id: String,
    sub: Subscription,
}
struct Service {
    keys: nostr::Keys,
    current: Transport,
    previous: Option<Transport>,
}
static SERVICE: OnceLock<Service> = OnceLock::new();

fn key_id(t: &Transport) -> String {
    B64.encode(Sha256::digest(t.public_key().as_bytes()))
}
pub(crate) fn enabled() -> bool {
    SERVICE.get().is_some()
}
pub(crate) fn routes() -> Router<Arc<AppState>> {
    api::routes()
}

/// Called once by the relay binary. Reject incomplete configuration on opt-in.
pub fn start(state: Arc<AppState>) -> anyhow::Result<()> {
    if std::env::var("WEB_CHAT_PUSH").as_deref() != Ok("1") {
        tokio::spawn(events::run(state));
        return Ok(());
    }
    let subject = std::env::var("WEB_CHAT_PUSH_SUBJECT")?;
    let load = |path: String| -> anyhow::Result<Transport> {
        Transport::new(&std::fs::read(path)?, &subject)
    };
    let current = load(std::env::var("WEB_CHAT_PUSH_KEY_FILE")?)?;
    let previous = std::env::var("WEB_CHAT_PUSH_PREVIOUS_KEY_FILE")
        .ok()
        .map(load)
        .transpose()?;
    SERVICE
        .set(Service {
            keys: state.relay_keypair.clone(),
            current,
            previous,
        })
        .map_err(|_| anyhow::anyhow!("Web Push already started"))?;
    let db = state.db.clone();
    tokio::spawn(async move {
        loop {
            if let Ok(rows)=sqlx::query_as::<_,(Uuid,Uuid)>("SELECT community_id,generation FROM web_push_devices WHERE NOT active AND created_at < now()-interval '5 minutes' LIMIT 100").fetch_all(db.pool()).await {
                for (community,generation) in rows {
                    let _=purge(db.pool(),community,generation,true).await;
                }
            }
            tokio::time::sleep(std::time::Duration::from_secs(30)).await;
        }
    });
    tokio::spawn(events::run(state));
    Ok(())
}

async fn deliver(
    generation: Uuid,
    sealed: &str,
    payload: &Value,
    ttl: u32,
) -> anyhow::Result<Outcome> {
    let svc = SERVICE.get().ok_or_else(|| anyhow::anyhow!("disabled"))?;
    let plaintext =
        open_secret(&svc.keys, sealed).map_err(|_| anyhow::anyhow!("invalid subscription"))?;
    let b: Binding = serde_json::from_str(&plaintext)?;
    anyhow::ensure!(b.generation == generation);
    let Some(t) = std::iter::once(&svc.current)
        .chain(svc.previous.iter())
        .find(|t| key_id(t) == b.key_id)
    else {
        return Ok(Outcome::Gone);
    };
    t.send(&b.sub, payload, ttl).await
}

async fn remove(pool: &PgPool, c: Uuid, g: Uuid) -> anyhow::Result<()> {
    purge(pool, c, g, false).await
}
async fn purge(pool: &PgPool, c: Uuid, g: Uuid, expired: bool) -> anyhow::Result<()> {
    let mut tx = buzz_db::begin_web_push(pool, c).await?;
    if sqlx::query("SELECT generation FROM web_push_devices WHERE community_id=$1 AND generation=$2 AND (NOT $3 OR (NOT active AND created_at < now()-interval '5 minutes')) FOR UPDATE")
        .bind(c).bind(g).bind(expired).fetch_optional(tx.conn()).await?.is_some() {
        clear(tx.conn(),c,g).await?;
    }
    tx.commit().await?;
    Ok(())
}
async fn clear(conn: &mut sqlx::PgConnection, c: Uuid, g: Uuid) -> sqlx::Result<()> {
    for sql in [
        "DELETE FROM web_push_outbox WHERE community_id=$1 AND generation=$2",
        "DELETE FROM web_push_teams WHERE community_id=$1 AND generation=$2",
        "DELETE FROM web_push_devices WHERE community_id=$1 AND generation=$2",
    ] {
        sqlx::query(sql).bind(c).bind(g).execute(&mut *conn).await?;
    }
    Ok(())
}
