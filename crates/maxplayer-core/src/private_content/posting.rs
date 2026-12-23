//! Private posting keeps all existing validation/budget gates. Repository setup
//! and complete pinned inputs precede publication; no later buyer-input phase.
use super::{
    Error, builders, channel::ContentContext, hosting, inputs, repositories, session, wire,
};
use crate::{
    gateway,
    home::MaxplayerHome,
    job_lifecycle::{PostJobOutcome, PostJobRequest},
};
use nostr_sdk::Keys;

/// Re-sign the offer when input preparation delayed publication this long. The
/// deployed relay refuses events older than 900 seconds; 600 leaves margin for the
/// provision round trip and the first flush.
const OFFER_RESIGN_AFTER_SECS: u64 = 600;

pub async fn post(
    home: &MaxplayerHome,
    keys: &Keys,
    request: &PostJobRequest,
    validated: &gateway::EventDraft,
    contribution: Option<&crate::contribution::ContributionOffer>,
) -> std::result::Result<PostJobOutcome, hosting::SendError> {
    let parsed = gateway::parse_offer(validated).map_err(|_| Error("invalid posting request"))?;
    let mut offer = gateway::OfferDraft {
        task: parsed.task,
        output: parsed.output,
        amount_sats: parsed.amount,
        deadline_unix: parsed.deadline_unix,
        seller_pubkey: parsed.seller_pubkey,
        requested_agent: parsed.requested_agent,
        requested_harness_family: parsed.requested_harness_family,
        requested_model: parsed.requested_model,
        required_capabilities: parsed.required_capabilities,
        payment_mode: parsed.payment_mode,
        accepts_delivery: parsed.accepts_delivery,
        checks_env: None,
    };
    let mut ctx = ContentContext::open(home, &keys.public_key().to_hex())?;
    let job = super::random_id()?;
    let staging = super::input_staging::Staging::new(&home.root)
        .map_err(|_| Error("input staging unavailable"))?;
    let repo = git2::Repository::init_bare(staging.path())
        .map_err(|_| Error("input staging unavailable"))?;
    let snapshot = if request.inputs.is_empty() {
        None
    } else {
        Some(inputs::prepare(&repo, &job, &request.inputs)?)
    };
    // Both discovery modes prepare the exact base before the offer becomes visible.
    // The base gets its OWN staging repository: input blobs written beside the
    // fetched pack would disqualify it from being forwarded unchanged (#1095).
    let imported_base =
        contribution.map(|c| (c.target.clone_url().to_owned(), c.base.oid().to_owned()));
    let base_staging = match imported_base {
        Some(_) => Some(
            super::input_staging::Staging::new(&home.root)
                .map_err(|_| Error("input staging unavailable"))?,
        ),
        None => None,
    };
    // #707: the checks environment the fetched base declares, stated on the offer below.
    let mut declared_env = None;
    let imported_ref =
        if let (Some((source, oid)), Some(base_staging)) = (&imported_base, &base_staging) {
            let base_repo = git2::Repository::init_bare(base_staging.path())
                .map_err(|_| Error("input staging unavailable"))?;
            let open_pool = offer.seller_pubkey.is_none();
            // An open-pool bidder signs only for the configured relay host and reads
            // every other source anonymously (seller preflight). Fetch the base with
            // that same identity, so a base only the BUYER can read fails the post
            // here instead of leaving an unservable job for the bidders.
            let buyer_signs = crate::delivery_transport::is_relay_git_locator(source)
                && (!open_pool || source.starts_with(&ctx.policy.host.git_prefix));
            let mint = if buyer_signs {
                let intended = source.clone();
                let signing = keys.clone();
                Some(std::sync::Arc::new(move |destination: &str| {
                    if !crate::git_transport::same_destination(&intended, destination) {
                        return Err("wrong base input source".into());
                    }
                    crate::git_transport::nip98_authorization_header_with_keys(
                        destination,
                        &signing,
                        None,
                        None,
                    )
                    .map_err(|e| e.to_string())
                }) as crate::git_transport::AuthMinter)
            } else {
                None
            };
            let (source, oid) = (source.clone(), oid.clone());
            let local_path = match &request.job {
                crate::job_lifecycle::JobKind::Contribution(spec) => spec.base_local_path.clone(),
                crate::job_lifecycle::JobKind::FromScratch => None,
            };
            let inputs_path = snapshot.as_ref().map(|_| staging.path().to_owned());
            let (base_repo, declared) = tokio::task::spawn_blocking(move || {
                crate::git_transport::prepare_private_input_base(
                    &base_repo,
                    local_path.as_deref(),
                    &source,
                    &oid,
                    mint,
                )
                .map_err(|error| match error {
                    crate::git_transport::TransportError::Auth(_) if open_pool => {
                        Error(crate::job_lifecycle::SELLER_UNREADABLE_BASE).into()
                    }
                    crate::git_transport::TransportError::Auth(_) => Error(
                        "pinned contribution base requires authentication and maxplayer never \
                         sends repository credentials; for a private source use base_local_path \
                         on a targeted private job",
                    )
                    .into(),
                    error => hosting::SendError::transport(
                        "pinned contribution base unavailable",
                        &error,
                    ),
                })?;
                let used = repositories::check_objects_after(&base_repo, Default::default())?;
                // Base and inputs land in one job repository: check their combined quota
                // before uploading either, not each staging repository alone.
                if let Some(path) = inputs_path {
                    let inputs = git2::Repository::open_bare(path)
                        .map_err(|_| Error("input staging unavailable"))?;
                    repositories::check_objects_after(&inputs, used)?;
                }
                // #707: pure git reads of the pinned base. An invalid declaration refuses the post
                // here, not after a seller's award.
                let declared = crate::checks::declared_env_kind(&base_repo, &oid).map_err(|_| {
                    Error(
                        "the pinned contribution base has an invalid .maxplayer/checks.toml; fix or \
                         remove it — the job was not posted",
                    )
                })?;
                Ok::<_, hosting::SendError>((base_repo, declared))
            })
            .await
            .map_err(|_| Error("base input worker unavailable"))??;
            declared_env = declared;
            let reference = format!("refs/heads/input/{}", super::random_id()?);
            base_repo
                .reference(
                    &reference,
                    git2::Oid::from_str(&imported_base.as_ref().unwrap().1)
                        .map_err(|_| Error("invalid base pin"))?,
                    false,
                    "pinned input",
                )
                .map_err(|_| Error("base input pin unavailable"))?;
            Some((base_repo, reference))
        } else {
            None
        };
    // After posting, the job's repository IS the relay copy the buyer uploads below. A targeted
    // job therefore names that copy, never the external source (which may be a private GitHub
    // URL nobody else can read): the chosen seller, the reviewer and the buyer's own verify all
    // read only the job repository. The external source stays buyer-local (`write_source_record`)
    // for porting the result back. An open-pool task is still public at discovery and every bidder
    // reads the source before claiming, so it keeps naming it there.
    let job_repo = ctx
        .policy
        .host
        .job_repo(&keys.public_key().to_hex(), &job)?;
    let pin = contribution.map(|c| super::Contribution {
        target_owner_pubkey: c.target.owner_pubkey().into(),
        target_clone_url: if offer.seller_pubkey.is_some() {
            job_repo.clone()
        } else {
            c.target.clone_url().into()
        },
        base_branch: c.base.branch().into(),
        base_oid: c.base.oid().into(),
        accepts: c.accepts.clone(),
        input: None,
    });
    offer = offer.declaring_checks_env(declared_env);
    let prepared = builders::prepare_offer(
        keys,
        &offer,
        builders::OfferOptions {
            visibility: wire::Visibility::Private,
            category: request
                .output_category
                .ok_or(Error("explicit output category required"))?,
            service: &ctx.policy.service,
            job_id: &job,
            attachments: snapshot
                .as_ref()
                .map(|s| s.manifest.clone())
                .unwrap_or_default(),
            contribution: pin,
        },
        &ctx.policy.host,
    )?;
    // Setup is authenticated storage, not an application ACK or a lifecycle event.
    {
        let provision =
            hosting::ProvisionRequest::new(&prepared.event, None, None, &ctx.policy.host)?;
        let auth = hosting::auth_header(keys, provision.url(), provision.body())?;
        provision.send(&auth).await?;
        // The fetched base goes first: its pack can be forwarded unchanged only
        // into a still-empty repository. Inputs are a separate root commit.
        if let Some((base_repo, reference)) = imported_ref {
            let remote = provision.repo().to_owned();
            let intended = remote.clone();
            let scope = reference.clone();
            let signing = keys.clone();
            let oid = imported_base
                .as_ref()
                .ok_or(Error("base input missing"))?
                .1
                .clone();
            let mint: crate::git_transport::AuthMinter = std::sync::Arc::new(move |destination| {
                if !crate::git_transport::same_destination(&intended, destination) {
                    return Err("wrong input destination".into());
                }
                crate::git_transport::nip98_authorization_header_with_keys(
                    destination,
                    &signing,
                    Some(&scope),
                    None,
                )
                .map_err(|e| e.to_string())
            });
            let store = crate::collect::delivery_store_path(home);
            tokio::task::spawn_blocking(move || {
                crate::git_transport::push_private_input(
                    &base_repo, &remote, &reference, &oid, mint,
                )
                .map_err(|e| repositories::upload_error(&e, "base input upload unavailable"))?;
                // Keep the fetched base for the buyer's later verify fetch (#1096 review
                // B2). Advisory: a failure only makes that fetch as slow as before.
                if let Err(e) = crate::store_seed::write(&store, base_repo.path(), &oid) {
                    crate::opline!("buyer base seed not kept ({e}); collect fetches unseeded");
                }
                Ok::<_, hosting::SendError>(())
            })
            .await
            .map_err(|_| Error("base input worker unavailable"))??;
        }
        if let (Some(snapshot), Some(task)) = (&snapshot, &prepared.task) {
            let intended = provision.repo().to_owned();
            let scope = snapshot.reference.clone();
            let signing = keys.clone();
            let mint: crate::git_transport::AuthMinter = std::sync::Arc::new(move |destination| {
                if !crate::git_transport::same_destination(&intended, destination) {
                    return Err("wrong private input destination".into());
                }
                crate::git_transport::nip98_authorization_header_with_keys(
                    destination,
                    &signing,
                    Some(&scope),
                    None,
                )
                .map_err(|e| e.to_string())
            });
            let (snapshot, task, path) =
                (snapshot.clone(), task.clone(), staging.path().to_owned());
            let host = wire::HostPolicy {
                git_prefix: ctx.policy.host.git_prefix.clone(),
                accepted_mints: ctx.policy.host.accepted_mints.clone(),
            };
            tokio::task::spawn_blocking(move || {
                let repo = git2::Repository::open_bare(path)
                    .map_err(|_| Error("input staging unavailable"))?;
                repositories::upload_inputs(&repo, &task, &snapshot, &host, mint)
            })
            .await
            .map_err(|_| Error("input upload worker unavailable"))??;
        }
    }
    // Base and input uploads can outlive the relay's ±15-minute event-timestamp
    // window (a 1 GiB base on a slow uplink takes longer than that). The original
    // signed offer would then be refused forever while every upload stays valid,
    // because nothing uploaded commits to the offer event id. Re-sign with a fresh
    // timestamp and move the repository binding to the new id. A relay without
    // rebind support refuses the re-provision; keep the original offer then — its
    // refusal is recorded and surfaced instead of silently retried (#1115).
    let prepared = {
        let age = nostr_sdk::Timestamp::now()
            .as_secs()
            .saturating_sub(prepared.event.created_at.as_secs());
        if age <= OFFER_RESIGN_AFTER_SECS {
            prepared
        } else {
            let fresh = builders::resign_offer(keys, &prepared, &ctx.policy.service, &ctx.policy.host)?;
            let provision =
                hosting::ProvisionRequest::new(&fresh.event, None, None, &ctx.policy.host)?;
            let auth = hosting::auth_header(keys, provision.url(), provision.body())?;
            match provision.send(&auth).await {
                Ok(_) => {
                    crate::opline!(
                        "buyer offer re-signed after {age}s of input preparation; job {} replaces {}",
                        fresh.event.id,
                        prepared.event.id
                    );
                    fresh
                }
                Err(error) => {
                    crate::opline!(
                        "buyer offer re-sign not applied (repository rebind refused: {error}); \
                         publishing the original offer"
                    );
                    prepared
                }
            }
        }
    };
    // From the enqueue on, the outbox may publish this offer even after a crash.
    crate::review::enrollment::enroll(home, &prepared.event.id.to_hex(), true)
        .map_err(|_| Error("delivery scan policy unavailable; offer not published"))?;
    crate::job_lifecycle::note_offer_before_publication(&prepared.event.id.to_hex())
        .map_err(|_| Error("preparation state unavailable; offer not published"))?;
    if let Some(task) = &prepared.task {
        ctx.enqueue(&prepared.event, &prepared.event, None, None, None, task)?;
    } else {
        ctx.store
            .enqueue_open_offer(&prepared.event, &ctx.policy.service, &ctx.policy.host)?;
    }
    // A failed relay attempt leaves a durable job, not an invitation to repost it.
    // The buyer tracks the returned OFFER id and retries its outbox before judging absence.
    if let Ok(mut transport) =
        session::AuthenticatedContentRelay::connect(keys, &home.config.relay_url).await
    {
        let _ = session::flush(&mut ctx.store, keys, &mut transport, 64).await;
        transport.disconnect().await;
    }
    let id = prepared.event.id.to_hex();
    if let Some(c) = contribution {
        write_source_record(home, &id, c, &job_repo);
    }
    // A terminal refusal recorded by that first flush goes to the caller now, not
    // only to a later get_job: the post succeeded locally but no seller can see it.
    let publish_refused = ctx.store.refusal_for_event(&id).ok().flatten();
    Ok(PostJobOutcome {
        job_id: id.clone(),
        job_hash: super::job_hash(&id)?,
        offer_kind: gateway::JOB_OFFER_KIND,
        targeted: offer.seller_pubkey.is_some(),
        seller_pubkey: offer.seller_pubkey,
        amount_sats: offer.amount_sats,
        relay_url: home.config.relay_url.clone(),
        task: offer.task,
        output: offer.output,
        publish_refused,
    })
}

/// Where a private contribution's EXTERNAL source is kept for the buyer: `<home>/contribution-sources/<job_id>.json`.
pub fn source_record_path(home: &MaxplayerHome, job_id: &str) -> std::path::PathBuf {
    home.root
        .join("contribution-sources")
        .join(format!("{job_id}.json"))
}

/// Buyer-local record of where a private contribution came from (the URL, branch and pinned
/// commit given at post), so the buyer's agent can port an accepted result back to the real
/// repository. No job leg reads it: from posting on, the job repository is the relay copy.
/// Advisory: a write failure is logged and never fails a post that is already queued.
fn write_source_record(
    home: &MaxplayerHome,
    job_id: &str,
    contribution: &crate::contribution::ContributionOffer,
    job_repo: &str,
) {
    let record = serde_json::json!({
        "job_id": job_id,
        "job_repo": job_repo,
        "target_repo_owner": contribution.target.owner_pubkey(),
        "target_repo_url": contribution.target.clone_url(),
        "base_branch": contribution.base.branch(),
        "base_oid": contribution.base.oid(),
    });
    let path = source_record_path(home, job_id);
    let written = path
        .parent()
        .map(std::fs::create_dir_all)
        .unwrap_or(Ok(()))
        .and_then(|_| std::fs::write(&path, format!("{record:#}\n")));
    if let Err(error) = written {
        crate::opline!("buyer contribution source record not kept ({error})");
    }
}

/// Called under the buyer daemon home lock; each live staging directory also has its own lease.
pub(crate) fn clean_stale_staging(home: &std::path::Path) -> std::io::Result<()> {
    super::input_staging::clean(home)
}
