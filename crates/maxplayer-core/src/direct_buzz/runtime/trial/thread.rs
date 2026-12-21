//! Requester activation in the actual stream. A signed reply to a fresh seller
//! notice binds consent to the original task without passing server logs to users.
use super::*;

pub(super) struct Request {
    pub question: Question,
    pub event: Event,
    pub previous: Option<String>,
    pub claimed: bool,
}

pub(super) struct Pending {
    request: Request,
    notice: String,
    since: Instant,
}

pub(super) fn init(db: &Connection) -> Result<()> {
    db.execute_batch(
        "CREATE TABLE IF NOT EXISTS buzz_sandbox_roots(root TEXT PRIMARY KEY NOT NULL)",
    )
    .map_err(|_| STORAGE)
}

// Do not pass a delayed follow-up from a sandbox workspace to a host hook after rollback.
pub(in crate::direct_buzz::runtime) fn reserved_thread(home: &Path, root: &str) -> Result<bool> {
    let path = home.join("buzz-claims.sqlite3");
    if !path.try_exists().map_err(|_| STORAGE)? {
        return Ok(false);
    }
    let db = Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
        .map_err(|_| STORAGE)?;
    db.busy_timeout(Duration::ZERO).map_err(|_| STORAGE)?;
    if !db
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master
             WHERE type='table' AND name='buzz_sandbox_roots')",
            [],
            |r| r.get::<_, bool>(0),
        )
        .map_err(|_| STORAGE)?
    {
        return Ok(false);
    }
    db.query_row(
        "SELECT EXISTS(SELECT 1 FROM buzz_sandbox_roots WHERE root=?1)",
        [root],
        |r| r.get(0),
    )
    .map_err(|_| STORAGE)
}

// Caller holds a screening permit and a durable claim for the triggering event.
pub(super) async fn notice<S: AsyncRead + AsyncWrite + Unpin>(
    s: &mut Session<S>,
    seller: &Seller,
    g: &Grant,
    gate: &impl Screening,
    q: &Question,
    text: &str,
) -> Result<Option<String>> {
    access(s, g).await?;
    let signer = s.signer.clone();
    let reply = identity::reply(&signer, q.channel, q, text).await?;
    if !pump(s, gate.allow(&signer, reply.clone())).await? {
        return Ok(None);
    }
    access(s, g).await?;
    if !g.current(&seller.home) {
        return Err(REFUSED);
    }
    let id = reply.id.to_hex();
    send(&mut s.ws, json!(["EVENT", reply])).await?;
    s.expect(Some(id.clone())).await?;
    Ok(Some(id))
}

impl Pending {
    pub(super) fn fresh(&self) -> bool {
        self.since.elapsed() < Duration::from_secs(120)
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn admit<S: AsyncRead + AsyncWrite + Unpin>(
    s: &mut Session<S>,
    seller: &Seller,
    g: &Grant,
    gate: &impl Screening,
    claims: &mut Connection,
    pending: &mut Option<Pending>,
    acknowledged: Option<&str>,
    q: Question,
    event: Event,
    previous: Option<String>,
) -> Result<Option<Request>> {
    let confirmation = matches!(q.prompt(), "confirm" | "confirm sandbox");
    if (!g.members && g.admin != g.buyer)
        || event.pubkey.to_hex() != g.buyer
        || envelope(q.prompt())
    {
        return Ok(None);
    }
    if let Some(parent) = previous {
        if let Some(latest) = acknowledged {
            if confirmation || (parent != q.root.to_hex() && parent != latest) {
                return Ok(None);
            }
            // The flat composer names the original root, not the most recent
            // answer. Bind to the last ACK from this exact live workspace.
            // The ledger still checks it atomically and deduplicates by source.
            return Ok(Some(Request {
                question: q,
                event,
                previous: Some(latest.to_owned()),
                claimed: false,
            }));
        }
        let Some(p) = pending.as_ref() else {
            return Ok(None);
        };
        if !p.fresh()
            || parent != p.notice
            || q.root != p.request.question.source
            || !confirmation
            || !reserve(claims, &q.source.to_hex(), &g.buyer, now())?
        {
            return Ok(None);
        }
        access(s, g).await?;
        let p = pending.take().ok_or(REFUSED)?;
        if !g.current(&seller.home)
            || now()
                .checked_sub(p.request.event.created_at.as_secs())
                .is_none_or(|t| t > 120)
        {
            return Ok(None);
        }
        return Ok(Some(p.request));
    }
    if confirmation {
        return Ok(None);
    }
    let Some(_review) = gate.capacity().try_acquire_owned().ok() else {
        return Ok(None);
    };
    let root = q.source.to_hex();
    if !reserve(claims, &root, &g.buyer, now())? {
        return Ok(None);
    }
    if claims
        .execute(
            "INSERT OR IGNORE INTO buzz_sandbox_roots(root) VALUES (?1)",
            [&root],
        )
        .map_err(|_| STORAGE)?
        != 1
    {
        return Ok(None);
    }
    if acknowledged.is_some() || pending.is_some() {
        return Ok(None);
    }
    // Unpredictable per connection/request even if the relay replays a root.
    // The client signs the notice's event id as parent, never types a token.
    let mut nonce = [0u8; 16];
    getrandom::fill(&mut nonce).map_err(|_| STORAGE)?;
    let text = format!(
        "Reply here with @{} confirm within two minutes to run this task. After that, your messages in this thread continue the task without a mention. Tasks and replies are screened externally. The model provider sees tasks and workspace context. Replies are visible here. No secrets. Free to you; the seller pays. Ref: {}",
        seller.handle,
        hex::encode(nonce)
    );
    let Some(id) = notice(s, seller, g, gate, &q, &text).await? else {
        return Ok(None);
    };
    *pending = Some(Pending {
        request: Request {
            question: q,
            event,
            previous: None,
            claimed: true,
        },
        notice: id,
        since: Instant::now(),
    });
    Ok(None)
}
