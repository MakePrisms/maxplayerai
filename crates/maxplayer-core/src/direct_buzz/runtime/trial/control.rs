use super::*;
use crate::seller_node::{LOCK_FILE, lock::HomeLock};
use std::fs;

#[derive(Clone, Copy, PartialEq)]
pub enum SandboxAction {
    Enable,
    Status,
    Revoke,
    Disable,
}

pub(in crate::direct_buzz) struct Binding {
    pub approval: Vec<u8>,
    pub seller: String,
    pub relay_key: String,
    pub channel: String,
    pub policy_version: String,
    pub owner: String,
    pub handle: String,
}

fn install(home: &Path, name: &str, bytes: &[u8]) -> Result<()> {
    if bytes.len() > 32768 {
        return Err(STORAGE);
    }
    let mut tmp = tempfile::NamedTempFile::new_in(home).map_err(|_| STORAGE)?;
    tmp.write_all(bytes)
        .and_then(|_| tmp.as_file().sync_all())
        .map_err(|_| STORAGE)?;
    tmp.persist_noclobber(home.join(name)).map_err(
        |_| "cannot install private sandbox settings without overwriting existing files",
    )?;
    sync(home)
}
fn sync(home: &Path) -> Result<()> {
    fs::File::open(home)
        .and_then(|dir| dir.sync_all())
        .map_err(|_| STORAGE)
}

pub(in crate::direct_buzz) fn configure(
    home: &Path,
    slug: &str,
    action: SandboxAction,
    out: &mut dyn Write,
    binding: impl FnOnce() -> Result<Binding>,
) -> Result<()> {
    use SandboxAction::*;
    let name = marker(slug)?;
    let switch = matches!(action, Enable | Disable);
    let _home = if switch {
        Some(
            HomeLock::acquire(home.join(LOCK_FILE))
                .map_err(|_| "drain and stop this seller before switching Buzz routes")?,
        )
    } else {
        None
    };
    let _route = if switch {
        Some(
            lease(home, slug, true)
                .map_err(|_| "stop other Buzz listeners before switching routes")?,
        )
    } else {
        None
    };
    // Revoke must serialize with both route changes but not with the running daemon.
    let _control = if action != Status {
        Some(
            HomeLock::acquire(home.join("buzz-control.lock"))
                .map_err(|_| "another Buzz configuration change is in progress")?,
        )
    } else {
        None
    };
    let latched = selected(home, slug)?;
    if action == Enable {
        if latched || home.join(FILE).try_exists().map_err(|_| STORAGE)? {
            return Err("sandbox settings exist; disable the previous route first");
        }
        let b = binding()?;
        let cfg =
            crate::home::resolve_config_read_only(home).map_err(|_| "invalid seller config")?;
        let [provider] = cfg
            .sandbox
            .as_ref()
            .ok_or(REFUSED)?
            .file_credentials
            .as_slice()
        else {
            return Err("expected one contained OpenCode provider");
        };
        if seller_exec::job_identity().0 == 0 || policy(&cfg, &b.owner, Some(provider)).is_none() {
            return Err(
                "requires a non-root free OpenCode seller, screening, sessions and isolated runsc provider proxy",
            );
        }
        let issued = now();
        let mut id = [0u8; 16];
        getrandom::fill(&mut id).map_err(|_| STORAGE)?;
        let g = Grant {
            seller: b.seller,
            community: slug.to_owned(),
            relay_key: b.relay_key,
            channel: b.channel,
            policy_version: b.policy_version,
            buyer: b.owner.clone(),
            admin: b.owner,
            trial: hex::encode(id),
            issued,
            expires: issued + 1800,
            allow_free_sandbox_and_screening: true,
            opencode_file_credential: Some(provider.clone()),
            bytes: vec![],
            pilot: None,
        };
        if !g.valid(issued) {
            return Err(REFUSED);
        }
        let grant = serde_json::to_vec(&g).map_err(|_| STORAGE)?;
        let pin = Pilot {
            approval_sha256: digest(&b.approval),
            grant_sha256: digest(&grant),
            allow_owner_pilot: true,
            thread_consent: true,
            slot: String::new(),
            marker: vec![],
            lease: None,
        };
        // Latch first: a crash between writes pauses this community, never falls back.
        install(home, &name, &serde_json::to_vec(&pin).map_err(|_| STORAGE)?)?;
        install(home, FILE, &grant)?;
        writeln!(out,"Owner-only sandbox configured for 30 minutes, three turns total. Start the seller, then mention @{} in the approved stream.",b.handle).map_err(|_|STORAGE)?;
        return Ok(());
    }
    if !latched {
        if action != Status {
            return Err("no owner sandbox selected for this community");
        }
        return writeln!(out, "Owner sandbox not selected.").map_err(|_| STORAGE);
    }
    let pin: Pilot = serde_json::from_slice(&private_file(home, &name)?).map_err(|_| REFUSED)?;
    if !pin.allow_owner_pilot || !pin.thread_consent {
        return Err(REFUSED);
    }
    let grant = if home.join(FILE).try_exists().map_err(|_| STORAGE)? {
        let bytes = private_file(home, FILE)?;
        let g: Grant = serde_json::from_slice(&bytes).map_err(|_| REFUSED)?;
        if g.community != slug || digest(&bytes) != pin.grant_sha256 {
            return Err("sandbox configuration mismatch; refusing to change files");
        }
        Some(g)
    } else {
        None
    };
    if action == Status {
        if let Some(g)=grant.filter(|g|g.valid(now())) {
            if digest(&binding()?.approval)!=pin.approval_sha256 {return Err("original approval changed; sandbox paused");}
            let path=home.join("buzz-connector.sqlite3");
            let left=if path.try_exists().map_err(|_|STORAGE)? {
                let db=Connection::open_with_flags(path,rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).map_err(|_|STORAGE)?;
                thread::remaining(&db,&g)?
            }else{MAX_TURNS};
            writeln!(out,"Owner sandbox selected; {} seconds left, {left} turns remaining. Local settings only; connection and consent not verified.",g.expires.saturating_sub(now()))
        } else {
            writeln!(out,"Paused: revoked or expired. No hook fallback.")
        }.map_err(|_|STORAGE)?;
        return Ok(());
    }
    if grant.is_some() {
        fs::remove_file(home.join(FILE)).map_err(|_| STORAGE)?;
        sync(home)?;
    }
    if action == Disable {
        if digest(&binding()?.approval) != pin.approval_sha256 {
            return Err("original approval changed; route remains paused");
        }
        fs::remove_file(home.join(name)).map_err(|_| STORAGE)?;
        sync(home)?;
        writeln!(
            out,
            "Sandbox disabled. Start the seller to resume the existing hook."
        )
    } else {
        writeln!(
            out,
            "Grant revoked. The community stays paused until explicitly switched."
        )
    }
    .map_err(|_| STORAGE)
}
