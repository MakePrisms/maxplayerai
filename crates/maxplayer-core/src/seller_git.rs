//! Seller-side git — ALL in-process via libgit2; no system `git` on any product path.
//!
//! Base fetch, fork checkout, and delivery push run through [`crate::git_transport`]'s rustls
//! smart-HTTP subtransport, which injects the seller's NIP-98 `Authorization` on relay-git requests.
//! The agent edits files in the job workdir but never commits; at delivery the daemon snapshots the
//! final tree into ONE commit under the delivery identity via [`snapshot_delivery`] (git2 only, no
//! `git` subprocess) and pushes that.
//!
//! ## Why the old scrub machinery is gone (and this is safe)
//! The previous implementation shelled out to `git` and had to defend against ambient config: empty
//! `GIT_CONFIG_GLOBAL`/`XDG_CONFIG_HOME`, `GIT_CONFIG_NOSYSTEM`, `protocol.*.allow=never`, scrubbed
//! `GIT_SSH*`/`insteadOf`. In-process git2 needs NONE of that:
//! - **Ambient-config immunity:** the transport layer ([`crate::git_transport`]) empties libgit2's
//!   global/XDG/system config search path at first use, so no ambient git config is consulted on
//!   any leg. Only a repository-local config is read at all.
//! - **Repository-local config, in a workdir the job wrote:** libgit2 applies `url.*.insteadOf` from
//!   the config of the repository that runs the operation, and it finds that config through
//!   `.git/commondir` when that file exists. Three layers close this, in order:
//!   [`assert_plain_repo_layout`] refuses a `.git` that is a gitfile or a symlink, a `.git/commondir`
//!   entry, and a `.git/config` that is not a regular file; [`neutralize_push_config`] then replaces
//!   `.git/config` with a fixed minimal file; and [`crate::git_transport`] binds every leg to the
//!   URL the caller named, so a rewrite from any remaining source fails before a request exists.
//! - **Transport allowlist:** every entry asserts [`assert_allowed_repo_locator`] and only `https`
//!   is registered as a subtransport — `ext:`/`file:`/`ssh:` are refused before any remote exists.
//! - **Key hygiene:** the seller secret signs the NIP-98 event in-process only — never on argv,
//!   never in child env, no subprocess.

use std::io::Write as _;
use std::path::{Path, PathBuf};

use git2::build::CheckoutBuilder;
use git2::{Commit, Direction, IndexAddOption, Oid, Repository, RepositoryOpenFlags, Signature};

use crate::delivery_sentinel::{self, DeliveryMode};
use crate::delivery_transport::{assert_allowed_repo_locator, TransportRefuse};
use crate::git_transport::{self, TransportError};

/// Seller push failure (maps to feedback-kind error in the daemon).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SellerGitError {
    Transport(String),
    Unavailable,
    CommandFailed(&'static str),
    /// [`Self::CommandFailed`] plus the failing step and libgit2's own class/code/message (see
    /// [`git2_step`]). Renders as `seller git <op> failed: <step>: <class>/<code>: <message>`, so the
    /// `seller git <op> failed` prefix an operator already greps for is unchanged. OPERATOR LOG ONLY:
    /// libgit2 messages can name paths inside a private job's tree, and every relay-bound feedback
    /// for these failures uses fixed text (`EXEC_FAILURE_FEEDBACK` / `feedback_text`), never this.
    CommandFailedDetail { op: &'static str, detail: String },
    AuthFailed(String),
    Io(String),
    /// The completion gate found nothing the node itself observed executing — an empty from-scratch
    /// tree, or a contribution tree identical to its base. Distinct from [`Self::Io`] because it is
    /// the exact quota-dead-harness case §19 exists to catch (a "completed" turn that wrote nothing):
    /// the daemon maps THIS to a `no_sentinel` refusal, and the node refuses to mint a sentinel over
    /// work it never saw happen. An unconditional sentinel write would make this state deliver a
    /// passing sentinel and prove nothing, so the gate — not the write — is the check.
    NoExecutionObserved(String),
    /// The job workdir does not have the plain repository layout the push path requires: its `.git`
    /// is a gitfile or a symlink, a `.git/commondir` entry exists, or `.git/config` is not a regular
    /// file. Under such a layout libgit2 reads config, objects or refs from a directory the job
    /// chose, so the push path refuses before it opens the repository. See
    /// [`assert_plain_repo_layout`].
    Layout(String),
    /// The delivery this work belonged to was cancelled, or its absolute deadline passed, BEFORE
    /// this phase of the work ran. Distinct from [`Self::Io`] because nothing failed: the operation
    /// refused to do more work for an owner that is gone, which is what bounds how long it can hold
    /// the seat's delivery turn. See [`crate::delivery_turn`].
    Cancelled(String),
}

impl std::fmt::Display for SellerGitError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Transport(message) => write!(f, "seller git transport refused: {message}"),
            Self::Unavailable => write!(f, "seller git unavailable"),
            Self::CommandFailed(op) => write!(f, "seller git {op} failed"),
            Self::CommandFailedDetail { op, detail } => {
                write!(f, "seller git {op} failed: {detail}")
            }
            Self::AuthFailed(message) => write!(f, "seller git auth failed: {message}"),
            Self::Io(message) => write!(f, "seller git io error: {message}"),
            Self::Cancelled(message) => {
                write!(f, "seller git delivery work ended: {message}")
            }
            Self::NoExecutionObserved(message) => {
                write!(f, "seller git no execution observed: {message}")
            }
            Self::Layout(message) => write!(f, "seller git refused the workdir layout: {message}"),
        }
    }
}

impl std::error::Error for SellerGitError {}

impl From<TransportRefuse> for SellerGitError {
    fn from(value: TransportRefuse) -> Self {
        Self::Transport(value.to_string())
    }
}

impl From<TransportError> for SellerGitError {
    fn from(value: TransportError) -> Self {
        match value {
            TransportError::Transport(m) => Self::Transport(m),
            // A rejected ref or an auth/permission signal is a fail-closed auth failure (parity with
            // the old system-git path, which mapped both to AuthFailed).
            TransportError::Auth(m) | TransportError::Rejected(m) => Self::AuthFailed(m),
            TransportError::Io(m) => Self::Io(m),
        }
    }
}

/// The deterministic identity every delivery commit carries: `maxplayer-seller-<pubkey16>` /
/// `<pubkey16>@seller.maxplayer.invalid`. The daemon authors the snapshot commit under this identity,
/// so the delivered commit is provably the seat's — the seller's signature over the result and
/// receipt is the binding attribution.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeliveryAgentIdentity {
    pub name: String,
    pub email: String,
    /// The seat's full public key hex. Private because it must stay the key `name` and `email` were
    /// derived from: a caller free to set it independently could label a container as one seat while
    /// committing as another.
    seller_pubkey_hex: String,
}

impl DeliveryAgentIdentity {
    /// Derive a stable seller-run identity from the seller pubkey hex.
    pub fn for_seller(seller_pubkey_hex: &str) -> Self {
        let full = seller_pubkey_hex.trim().to_ascii_lowercase();
        let short = full.get(..16).unwrap_or(&full).to_owned();
        Self {
            name: format!("maxplayer-seller-{short}"),
            email: format!("{short}@seller.maxplayer.invalid"),
            seller_pubkey_hex: full,
        }
    }

    /// The seat's full public key hex — the stable, non-secret identifier of *this* seller daemon.
    ///
    /// Exists because `name` and `email` carry only the first 16 hex characters, which is enough to
    /// attribute a git commit and not enough to own a resource on a shared host. The egress-containment
    /// holder label ([`crate::sandbox_netns::HOLDER_SEAT_LABEL`]) is stamped from this, and the boot
    /// reaper matches on it, so both sides of that comparison come from one value.
    pub fn seller_pubkey_hex(&self) -> &str {
        &self.seller_pubkey_hex
    }

    /// Env that overrides ambient git identity for commits made during the agent run (the AGENT
    /// process makes those commits with its own git — out of scope for the seller daemon's git2).
    pub fn git_env(&self) -> Vec<(String, String)> {
        vec![
            ("GIT_AUTHOR_NAME".into(), self.name.clone()),
            ("GIT_AUTHOR_EMAIL".into(), self.email.clone()),
            ("GIT_COMMITTER_NAME".into(), self.name.clone()),
            ("GIT_COMMITTER_EMAIL".into(), self.email.clone()),
        ]
    }
}

/// Initialise `workdir` as a fresh repo (`main` as the initial branch) with the delivery identity
/// in `.git/config`. The agent works from an empty tree here; the daemon snapshots the result at
/// delivery. The config identity only spares the agent's optional scratch commits a missing-identity
/// error — those commits are never delivered.
pub fn init_empty_delivery_workdir(
    workdir: &Path,
    identity: &DeliveryAgentIdentity,
) -> Result<(), SellerGitError> {
    let repo = init_repo_with_identity(workdir, identity)?;
    drop(repo);
    Ok(())
}

/// `git init --initial-branch=main` + `git config user.name/email` via git2.
fn init_repo_with_identity(
    workdir: &Path,
    identity: &DeliveryAgentIdentity,
) -> Result<Repository, SellerGitError> {
    if !workdir.exists() {
        std::fs::create_dir_all(workdir).map_err(|error| SellerGitError::Io(error.to_string()))?;
    }
    let mut opts = git2::RepositoryInitOptions::new();
    opts.initial_head("main");
    let repo = Repository::init_opts(workdir, &opts)
        .map_err(|error| SellerGitError::Io(format!("init: {error}")))?;
    {
        let mut cfg = repo
            .config()
            .map_err(|error| SellerGitError::Io(format!("open config: {error}")))?;
        cfg.set_str("user.name", &identity.name)
            .map_err(|_| SellerGitError::CommandFailed("config-user-name"))?;
        cfg.set_str("user.email", &identity.email)
            .map_err(|_| SellerGitError::CommandFailed("config-user-email"))?;
    }
    Ok(repo)
}

/// Contribution fork-from-base: initialise `workdir` as a working clone of the PINNED
/// target `base_clone_url` at `base_oid`, on a per-job unique `branch` carrying the FULL job_id.
/// The agent then edits the tree; at delivery the daemon snapshots the result into one commit
/// parented on `base_oid` (see [`snapshot_delivery`]) and pushes `branch` to the seller's OWN
/// relay-git namespace. Transport-allowlisted (https + relay-git; `ext::`/file/ssh refused).
///
/// FULL-depth fetch (no depth limit) so the fork carries `base_oid` + ancestry — a shallow fork
/// would make the BUYER's descendant gate false-refuse an honest contribution.
pub fn init_contribution_workdir(
    workdir: &Path,
    identity: &DeliveryAgentIdentity,
    base_clone_url: &str,
    base_branch: &str,
    base_oid: &str,
    branch: &str,
    auth: Option<&PushAuth>,
) -> Result<(), SellerGitError> {
    assert_allowed_repo_locator(base_clone_url)?;
    let repo = init_repo_with_identity(workdir, identity)?;
    // Full-depth fetch of the base branch from the pinned target into a local ref. maxplayer relay-git
    // requires NIP-98 auth for READS, so present the seller secret for relay-git bases; public /
    // anonymous https bases fetch without it (git_transport gates the header on is_relay_git).
    let refspec = format!("+refs/heads/{base_branch}:refs/maxplayer/base");
    git_transport::fetch_refspecs(
        &repo,
        base_clone_url,
        &[&refspec],
        auth.map(|a| a.secret_key_hex.as_str()),
        false,
    )?;
    drop(repo);
    // Check out base_oid onto the per-job unique branch (the fork tip the agent extends).
    checkout_base_branch(workdir, branch, base_oid)
}

/// `<step>: <class>/<code>: <message>` for a libgit2 failure — the failing step named, and the
/// error libgit2 actually reported (class and code as their `git2` enum names). For the seller's
/// operator log only; see [`SellerGitError::CommandFailedDetail`].
fn git2_step(step: &str, error: &git2::Error) -> String {
    format!("{step}: {:?}/{:?}: {}", error.class(), error.code(), error.message())
}

/// `git checkout -B <branch> <base_oid>` via git2 — the fork tip the agent extends. Force-creates
/// the branch at `base_oid`, checks out its tree, and points HEAD at it.
fn checkout_base_branch(
    workdir: &Path,
    branch: &str,
    base_oid: &str,
) -> Result<(), SellerGitError> {
    let failed = |step: &str, error: git2::Error| SellerGitError::CommandFailedDetail {
        op: "checkout-base",
        detail: git2_step(step, &error),
    };
    let branch = branch.strip_prefix("refs/heads/").unwrap_or(branch);
    let repo =
        Repository::open(workdir).map_err(|error| SellerGitError::Io(format!("open: {error}")))?;
    let oid = Oid::from_str(base_oid).map_err(|e| failed("parse_oid", e))?;
    let commit = repo.find_commit(oid).map_err(|e| failed("find_commit", e))?;
    repo.branch(branch, &commit, true)
        .map_err(|e| failed("branch", e))?;
    repo.checkout_tree(commit.as_object(), Some(CheckoutBuilder::new().force()))
        .map_err(|e| failed("checkout_tree", e))?;
    repo.set_head(&format!("refs/heads/{branch}"))
        .map_err(|e| failed("set_head", e))?;
    Ok(())
}

/// The seller node's own ACP run transcript, written into the job workdir at run time by the seller
/// exec path (`seller_exec::run_agent_job` opens `workdir.join(SELLER_RUN_LOG)`). It is the node's
/// event log — node bookkeeping, never the agent's deliverable — so the delivery snapshot excludes it
/// (see [`RUNTIME_ARTIFACT_EXCLUSIONS`]). Single-sourced here: the one write site and the exclusion
/// below share this constant, so the name they agree on can never drift. Homed in this
/// (`git-delivery`) module rather than `seller_exec` because `wallet` implies `git-delivery` but not
/// the reverse, so this module is the one always present wherever either the writer or the excluder
/// compiles.
pub const SELLER_RUN_LOG: &str = "seller-run.jsonl";

/// Node runtime artifacts written into the job workdir — excluded from every delivery; never the
/// agent's deliverable. Un-staged from the snapshot index before the delivered tree is built (see
/// [`snapshot_delivery_at`]), so they ride in no delivery and inflate neither the §19 completion gate
/// nor the sentinel's file/byte counts. Extend this slice as new node-authored workdir artifacts appear.
const RUNTIME_ARTIFACT_EXCLUSIONS: &[&str] = &[SELLER_RUN_LOG];

/// Snapshot the final workdir tree into ONE delivery commit under `identity` and point `branch`
/// at it. This is the whole delivery step: the agent never commits (any commits it makes are
/// scratch and ignored), so the daemon authors the deliverable itself from the workdir contents.
///
/// - `base_oid = Some(oid)` (contribution): the commit is parented on the buyer-pinned base, so it
///   descends from `base_oid` by construction (the buyer's descendant gate holds). The snapshot is
///   refused if its tree equals the base tree — there is nothing to deliver.
/// - `base_oid = None` (from-scratch): a root commit whose tree is the whole workdir. Refused if the
///   tree is empty. No foreign history is ever adopted — we only ever deliver a tree we snapshot
///   ourselves — so there is no clone-then-deliver laundering to guard against.
///
/// The tree is staged with `add_all`/`update_all` (tracked modifications, new non-ignored files,
/// and deletions), so `.gitignore`d files and `.git` internals are never included and file modes
/// (the executable bit) are preserved. libgit2's `commit()` never signs (no `gpgsig`, regardless of
/// `commit.gpgsign`) and runs no hooks — both structural, so no config scrub is needed. Returns the
/// delivery commit oid.
pub fn snapshot_delivery(
    workdir: &Path,
    identity: &DeliveryAgentIdentity,
    base_oid: Option<&str>,
    branch: &str,
    message: &str,
    job_hash: &str,
) -> Result<String, SellerGitError> {
    // Wall-clock authored-at. The node's resume-safe path calls `snapshot_delivery_at` with a
    // journaled date instead so a re-created delivery commit keeps the same oid across a restart.
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    snapshot_delivery_at(workdir, identity, base_oid, branch, message, now, job_hash)
}

/// Snapshot the delivery commit with an EXPLICIT authored-at second (`author_date_unix`) for both
/// the author and committer signatures. This is what makes delivery re-push deterministic across a
/// restart: the commit oid is a pure function of (tree, parents, message, identity, date), so a node
/// that crashed after snapshotting but before recording the delivery re-creates the SAME commit and
/// the re-push is a no-op instead of a divergent second tip. The seller node journals the date at
/// claim/award time (a value stable across restarts) and passes it here.
///
/// ## Execution sentinel (§19)
/// Every delivery MUST carry an execution sentinel inside the delivered tree. This function is where
/// the node writes it: after staging the RAW workdir it decides whether execution actually happened
/// (the completion gate below), and ONLY when it did does it mint the structured manifest — seeded
/// from `job_hash` for replay resistance — and force-stage it into the delivered tree. The gate, not
/// the write, is the check: an UNCONDITIONAL sentinel write would hand the exact quota-dead case §19
/// exists to catch (a "completed" turn that wrote nothing) a passing sentinel and prove nothing, so
/// a no-execution tree is refused as [`SellerGitError::NoExecutionObserved`] and no sentinel is
/// authored. The manifest is deterministic (no wall-clock/entropy) and is minted from the raw tree
/// AFTER any prior sentinel we wrote is removed, so a re-snapshot re-creates the identical oid.
pub fn snapshot_delivery_at(
    workdir: &Path,
    identity: &DeliveryAgentIdentity,
    base_oid: Option<&str>,
    branch: &str,
    message: &str,
    author_date_unix: i64,
    job_hash: &str,
) -> Result<String, SellerGitError> {
    let branch = branch.strip_prefix("refs/heads/").unwrap_or(branch);
    let repo = Repository::open(workdir)
        .map_err(|error| SellerGitError::Io(format!("snapshot: open workdir: {error}")))?;

    let base = match base_oid {
        Some(hex) => {
            let oid = Oid::from_str(hex)
                .map_err(|_| SellerGitError::Io("delivery refused: bad base oid".into()))?;
            let commit = repo.find_commit(oid).map_err(|_| {
                SellerGitError::Io("delivery refused: base_oid absent from workdir".into())
            })?;
            Some(commit)
        }
        None => None,
    };

    // A sentinel we wrote on an earlier snapshot of THIS workdir is our artifact, not the agent's
    // work. Remove it before staging so the gate and the observed facts reflect what the harness
    // actually produced, and so a re-snapshot re-mints an identical manifest from an identical raw
    // tree (the re-push determinism invariant). An absent file is a no-op.
    let _ = std::fs::remove_file(workdir.join(delivery_sentinel::SENTINEL_FILE));

    // Stage the full workdir tree — RAW, no sentinel yet: new + modified tracked files (add_all skips
    // ignored) and removals of tracked files gone from the workdir (update_all). `.git` is never walked.
    let mut index = repo
        .index()
        .map_err(|_| SellerGitError::CommandFailed("snapshot-index"))?;
    index
        .add_all(["*"].iter(), IndexAddOption::DEFAULT, None)
        .map_err(|_| SellerGitError::CommandFailed("snapshot-add"))?;
    index
        .update_all(["*"].iter(), None)
        .map_err(|_| SellerGitError::CommandFailed("snapshot-update"))?;
    // Un-stage node runtime artifacts (e.g. the ACP run transcript) BEFORE the raw tree is written.
    // They are the node's own bookkeeping written into the workdir, never the agent's deliverable, so
    // they must ride in no delivery — and must not inflate the §19 completion gate or the sentinel's
    // file/byte counts, both of which derive from THIS raw tree below. `remove_path` un-stages only:
    // the file stays on disk so the node keeps its run log; only the DELIVERY drops it. Tolerant of
    // absence, exactly like the prior-sentinel scrub above.
    for name in RUNTIME_ARTIFACT_EXCLUSIONS {
        let _ = index.remove_path(Path::new(name));
    }
    let raw_tree_oid = index
        .write_tree()
        .map_err(|_| SellerGitError::CommandFailed("snapshot-write-tree"))?;
    let raw_tree = repo
        .find_tree(raw_tree_oid)
        .map_err(|_| SellerGitError::CommandFailed("snapshot-tree"))?;

    // Completion gate == the execution-observed gate (§19). Nothing the node observed executing — an
    // empty from-scratch tree, or a contribution tree byte-identical to its base — is the quota-dead
    // case: refuse `no_sentinel` HERE and mint no sentinel, rather than certify work that never
    // happened. `NoExecutionObserved` (not a bare Io) so the daemon maps it to the no_sentinel refusal.
    let mode = match base.as_ref().map(|c| c.tree_id()) {
        Some(base_tree) if base_tree == raw_tree_oid => {
            return Err(SellerGitError::NoExecutionObserved(
                "workdir identical to base — no execution observed".into(),
            ));
        }
        None if raw_tree.is_empty() => {
            return Err(SellerGitError::NoExecutionObserved(
                "empty tree — no execution observed".into(),
            ));
        }
        Some(_) => DeliveryMode::Contribution,
        None => DeliveryMode::FromScratch,
    };

    // Node-observed execution facts over the RAW tree (the sentinel is not in it yet): the delivered
    // work's file count and total byte size, recorded in the manifest as evidence of what the node saw.
    let (files, bytes) = observe_tree(&repo, &raw_tree)?;

    // §19: write the structured execution manifest into the delivered tree and FORCE-stage it —
    // `add_path` bypasses `.gitignore`, so a coincidental or hostile ignore rule can never drop the
    // sentinel from the snapshot. The manifest is deterministic and seeded from this job's `job_hash`,
    // so the final tree (and the delivery oid) stay a pure function of (raw tree, job_hash, date).
    let manifest = delivery_sentinel::render_manifest(job_hash, mode, files, bytes);
    std::fs::write(workdir.join(delivery_sentinel::SENTINEL_FILE), manifest)
        .map_err(|error| SellerGitError::Io(format!("snapshot: write sentinel: {error}")))?;
    index
        .add_path(Path::new(delivery_sentinel::SENTINEL_FILE))
        .map_err(|_| SellerGitError::CommandFailed("snapshot-add-sentinel"))?;
    let tree_oid = index
        .write_tree()
        .map_err(|_| SellerGitError::CommandFailed("snapshot-write-tree-final"))?;
    let tree = repo
        .find_tree(tree_oid)
        .map_err(|_| SellerGitError::CommandFailed("snapshot-tree-final"))?;

    index
        .write()
        .map_err(|_| SellerGitError::CommandFailed("snapshot-index-write"))?;
    // Fixed authored-at (not `Signature::now`) so the commit oid is deterministic and a re-created
    // delivery commit after a restart is byte-identical — the invariant that makes re-push idempotent.
    let when = git2::Time::new(author_date_unix, 0);
    let signature = Signature::new(&identity.name, &identity.email, &when)
        .map_err(|_| SellerGitError::CommandFailed("snapshot-signature"))?;
    let parents: Vec<&Commit> = base.iter().collect();
    let commit = repo
        .commit(None, &signature, &signature, message, &tree, &parents)
        .map_err(|_| SellerGitError::CommandFailed("snapshot-commit"))?;

    // Point the delivery branch (and HEAD) at the snapshot, regardless of whatever scratch state
    // the agent left HEAD in. Force-update the ref directly (`Repository::branch` refuses to move
    // the checked-out branch, which is the common case).
    let refname = format!("refs/heads/{branch}");
    repo.reference(&refname, commit, true, "maxplayer delivery snapshot")
        .map_err(|_| SellerGitError::CommandFailed("snapshot-branch"))?;
    repo.set_head(&refname)
        .map_err(|_| SellerGitError::CommandFailed("snapshot-set-head"))?;
    Ok(commit.to_string())
}

/// Session follow-up gate (docs/specs/session-jobs.md §7.1–§7.2): whether the workdir's raw tree
/// (runtime artifacts and the sentinel excluded) equals `base_oid`'s tree with ITS sentinel removed.
///
/// [`snapshot_delivery_at`] compares against the base tree as it is, which is right for a buyer's
/// base but wrong for a session base: the previous turn's commit carries the previous turn's
/// sentinel, so an untouched workdir always differs from it and an empty turn would mint a fresh
/// sentinel. Nothing is written to the index file.
pub fn session_tree_unchanged(workdir: &Path, base_oid: &str) -> Result<bool, SellerGitError> {
    let repo = Repository::open(workdir)
        .map_err(|error| SellerGitError::Io(format!("session gate: open workdir: {error}")))?;
    let base = Oid::from_str(base_oid)
        .ok()
        .and_then(|oid| repo.find_commit(oid).ok())
        .ok_or_else(|| {
            SellerGitError::Io("delivery refused: base_oid absent from workdir".into())
        })?;
    let mut index = repo
        .index()
        .map_err(|_| SellerGitError::CommandFailed("session-gate-index"))?;
    index
        .add_all(["*"].iter(), IndexAddOption::DEFAULT, None)
        .map_err(|_| SellerGitError::CommandFailed("session-gate-add"))?;
    index
        .update_all(["*"].iter(), None)
        .map_err(|_| SellerGitError::CommandFailed("session-gate-update"))?;
    for name in RUNTIME_ARTIFACT_EXCLUSIONS
        .iter()
        .copied()
        .chain([delivery_sentinel::SENTINEL_FILE])
    {
        let _ = index.remove_path(Path::new(name));
    }
    let raw = index
        .write_tree()
        .map_err(|_| SellerGitError::CommandFailed("session-gate-write-tree"))?;
    let base_tree = base
        .tree()
        .map_err(|_| SellerGitError::CommandFailed("session-gate-base-tree"))?;
    let mut builder = repo
        .treebuilder(Some(&base_tree))
        .map_err(|_| SellerGitError::CommandFailed("session-gate-builder"))?;
    if builder
        .get(delivery_sentinel::SENTINEL_FILE)
        .ok()
        .flatten()
        .is_some()
    {
        builder
            .remove(delivery_sentinel::SENTINEL_FILE)
            .map_err(|_| SellerGitError::CommandFailed("session-gate-strip"))?;
    }
    let stripped = builder
        .write()
        .map_err(|_| SellerGitError::CommandFailed("session-gate-write-base"))?;
    Ok(raw == stripped)
}

/// Whether the workdir holds work a git delivery would carry, asked BEFORE the snapshot and without
/// touching the index file or the refs: the same question the snapshot's gate asks. `base_oid` is
/// what the job was provisioned at, or a session's last delivered commit; `None` is from scratch.
pub fn has_deliverable_tree(
    workdir: &Path,
    base_oid: Option<&str>,
) -> Result<bool, SellerGitError> {
    if let Some(base_oid) = base_oid {
        return session_tree_unchanged(workdir, base_oid).map(|unchanged| !unchanged);
    }
    let repo = Repository::open(workdir)
        .map_err(|error| SellerGitError::Io(format!("tree check: open workdir: {error}")))?;
    let mut index = repo
        .index()
        .map_err(|_| SellerGitError::CommandFailed("tree-check-index"))?;
    index
        .add_all(["*"].iter(), IndexAddOption::DEFAULT, None)
        .map_err(|_| SellerGitError::CommandFailed("tree-check-add"))?;
    index
        .update_all(["*"].iter(), None)
        .map_err(|_| SellerGitError::CommandFailed("tree-check-update"))?;
    for name in RUNTIME_ARTIFACT_EXCLUSIONS
        .iter()
        .copied()
        .chain([delivery_sentinel::SENTINEL_FILE])
    {
        let _ = index.remove_path(Path::new(name));
    }
    Ok(!index.is_empty())
}

/// Off-runtime [`has_deliverable_tree`].
pub async fn has_deliverable_tree_off_runtime(
    workdir: PathBuf,
    base_oid: Option<String>,
) -> Result<bool, SellerGitError> {
    off_runtime(move || has_deliverable_tree(&workdir, base_oid.as_deref())).await
}

/// Count the blobs in `tree` and sum their byte sizes — the node-observed execution facts recorded
/// in the manifest. Walks the tree (not the workdir), so it measures exactly what will be delivered.
/// Fail-closed: an unreadable object aborts rather than under-counting the delivered work.
fn observe_tree(repo: &Repository, tree: &git2::Tree) -> Result<(usize, u64), SellerGitError> {
    let mut files = 0usize;
    let mut bytes = 0u64;
    let mut failed = false;
    tree.walk(git2::TreeWalkMode::PreOrder, |_root, entry| {
        if entry.kind() != Some(git2::ObjectType::Blob) {
            return git2::TreeWalkResult::Ok;
        }
        match entry.to_object(repo) {
            Ok(object) => {
                if let Some(blob) = object.as_blob() {
                    files += 1;
                    bytes += blob.size() as u64;
                }
                git2::TreeWalkResult::Ok
            }
            Err(_) => {
                failed = true;
                git2::TreeWalkResult::Abort
            }
        }
    })
    .map_err(|_| SellerGitError::CommandFailed("snapshot-observe"))?;
    if failed {
        return Err(SellerGitError::CommandFailed("snapshot-observe"));
    }
    Ok((files, bytes))
}

/// Optional NIP-98 auth for relay-git push/fetch (key never logged / never on argv).
///
/// `secret_key_hex` signs the NIP-98 event in-process for relay-git remotes. Public / anonymous
/// https remotes present no auth. Callers must not print it.
#[derive(Debug, Clone)]
pub struct PushAuth {
    pub secret_key_hex: String,
}

/// Push the gated commit `gated_oid` from `workdir` to `refs/heads/<branch>` at `remote_url`
/// (allowlisted https / relay-git only), with optional NIP-98 auth for relay-git. Always in-process
/// libgit2 — there is no system-git fallback. The push source is the commit object, never the local
/// branch name, and the remote's advertisement is read back after the push; see
/// [`git_transport::push_branch_with_header`]. Returns the attested `gated_oid` (full hex).
/// Unauthenticated / prompt-needing remotes fail closed.
pub fn push_branch_with_auth(
    workdir: &Path,
    remote_url: &str,
    branch: &str,
    gated_oid: &str,
    auth: Option<&PushAuth>,
) -> Result<String, SellerGitError> {
    assert_allowed_repo_locator(remote_url)?;
    if branch.trim().is_empty() {
        return Err(SellerGitError::Io("branch must be non-empty".into()));
    }
    let oid = git_transport::push_branch(
        workdir,
        remote_url,
        branch,
        gated_oid,
        auth.map(|a| a.secret_key_hex.as_str()),
    )?;
    eprintln!("seller push path=inprocess remote={remote_url} branch={branch} ok");
    Ok(oid)
}

/// Push the gated commit `gated_oid` to `refs/heads/<branch>` with an already-resolved NIP-98
/// `Authorization` header instead of a raw secret. The durable seller node builds the header through
/// its signer actor (which owns the seller key), so the push path never re-reads the secret — the key
/// stays confined to the actor + the authenticated relay client. `header` is `None` for a
/// public/anonymous https remote. Returns the attested `gated_oid`.
pub fn push_branch_with_header(
    workdir: &Path,
    remote_url: &str,
    branch: &str,
    gated_oid: &str,
    header: Option<String>,
) -> Result<String, SellerGitError> {
    push_branch_with_minter(
        workdir,
        remote_url,
        branch,
        gated_oid,
        header.map(git_transport::static_auth),
        None,
        None,
    )
}

/// [`push_branch_with_header`] with the NIP-98 authorization minted per wire request rather than
/// once up front (see [`git_transport::AuthMinter`]). The delivery push uses this: it is called from
/// a blocking thread after the seat's delivery lock was acquired, and each leg signs then.
///
/// `authority` is re-asked after each mint and before that request is transmitted (see
/// [`git_transport::AuthorityCheck`]): the mint itself can wait on the signer actor, and the caller
/// that owned this push may be gone — cancelled, timed out, dropped — by the time it returns.
pub fn push_branch_with_minter(
    workdir: &Path,
    remote_url: &str,
    branch: &str,
    gated_oid: &str,
    mint: Option<git_transport::AuthMinter>,
    authority: Option<git_transport::AuthorityCheck>,
    lifetime: Option<git_transport::AuthorityCheck>,
) -> Result<String, SellerGitError> {
    assert_allowed_repo_locator(remote_url)?;
    if branch.trim().is_empty() {
        return Err(SellerGitError::Io("branch must be non-empty".into()));
    }
    let oid = git_transport::push_branch_with_minter(
        workdir, remote_url, branch, gated_oid, mint, authority, lifetime,
    )?;
    eprintln!("seller push path=inprocess remote={remote_url} branch={branch} ok");
    Ok(oid)
}

/// Boot-time WRITE-auth probe: connect to `remote_url` in the PUSH direction and read the
/// receive-pack ref advertisement (the auth-gated leg) WITHOUT transferring a pack or mutating the
/// remote. Surfaces a broken write path — missing/invalid credential, unannounced/unreachable
/// relay-git repo, write-scoped auth failure — at daemon boot instead of at job-delivery time.
///
/// git2 has no `push --dry-run`; `connect(Push) + list` is the faithful equivalent (it performs
/// exactly the receive-pack advertisement maxplayer-relay NIP-98 auth-gates, then stops). Allowlisted
/// (https + relay-git; `ext::`/file/ssh refused).
pub fn preflight_push_probe(
    remote_url: &str,
    auth: Option<&PushAuth>,
) -> Result<(), SellerGitError> {
    assert_allowed_repo_locator(remote_url)?;
    git_transport::list_remote(
        remote_url,
        auth.map(|a| a.secret_key_hex.as_str()),
        Direction::Push,
    )
    .map(|_| ())
    .map_err(SellerGitError::from)
}

/// Resolve `git-credential-nostr` absolute path (`MAXPLAYER_GIT_CREDENTIAL_NOSTR` override, then PATH).
///
/// Used by `maxplayer doctor`'s informational check only — the seller's own git legs are all
/// in-process libgit2 with NIP-98 signed in this process, so the helper is not required.
pub fn resolve_git_credential_nostr() -> Option<PathBuf> {
    if let Ok(override_path) = std::env::var("MAXPLAYER_GIT_CREDENTIAL_NOSTR") {
        let path = PathBuf::from(override_path);
        if path.is_file() {
            return Some(path);
        }
    }
    which_bin("git-credential-nostr").ok()
}

fn which_bin(name: &str) -> Result<PathBuf, ()> {
    let path = std::env::var_os("PATH").ok_or(())?;
    for dir in std::env::split_paths(&path) {
        let candidate = dir.join(name);
        if candidate.is_file() {
            return Ok(candidate);
        }
    }
    Err(())
}

// --- Off-runtime wrappers for the async seller node -------------------------------------------
//
// Everything above is synchronous libgit2 — and the push additionally drives blocking HTTP through
// the smart subtransport registered in `git_transport`. libgit2 has no async form, so an async client
// would not help: the C call owns the thread for its duration either way. The only correct shape is
// to run it on a blocking thread.
//
// This matters more than "don't block the executor" usually does. The seller node runs on a
// CURRENT-THREAD runtime, where the single thread drives futures, the I/O driver AND the timer wheel.
// A blocking call there does not merely delay other work — it stops time. A slow or hung push takes
// the heartbeat tick, the relay-stall watchdog and every relay notification down with it, at 0% CPU,
// with nothing logged. Long-standing (`origin/main` has the same shape) but only visible on a host
// where pushes hang; on a fast network the window is milliseconds.

/// Off-runtime [`init_empty_delivery_workdir`].
pub async fn init_empty_delivery_workdir_off_runtime(
    workdir: PathBuf,
    identity: DeliveryAgentIdentity,
) -> Result<(), SellerGitError> {
    off_runtime(move || init_empty_delivery_workdir(&workdir, &identity)).await
}

/// Off-runtime [`init_contribution_workdir`].
pub async fn init_contribution_workdir_off_runtime(
    workdir: PathBuf,
    identity: DeliveryAgentIdentity,
    base_clone_url: String,
    base_branch: String,
    base_oid: String,
    branch: String,
    auth: Option<PushAuth>,
) -> Result<(), SellerGitError> {
    off_runtime(move || {
        init_contribution_workdir(
            &workdir,
            &identity,
            &base_clone_url,
            &base_branch,
            &base_oid,
            &branch,
            auth.as_ref(),
        )
    })
    .await
}

/// Off-runtime [`snapshot_delivery_at`].
pub async fn snapshot_delivery_at_off_runtime(
    workdir: PathBuf,
    identity: DeliveryAgentIdentity,
    base_oid: Option<String>,
    branch: String,
    message: String,
    author_date_unix: i64,
    job_hash: String,
) -> Result<String, SellerGitError> {
    off_runtime(move || {
        snapshot_delivery_at(
            &workdir,
            &identity,
            base_oid.as_deref(),
            &branch,
            &message,
            author_date_unix,
            &job_hash,
        )
    })
    .await
}

/// Off-runtime [`push_branch_with_header`] — the one that reaches the network.
pub async fn push_branch_with_header_off_runtime(
    workdir: PathBuf,
    remote_url: String,
    branch: String,
    gated_oid: String,
    header: Option<String>,
) -> Result<String, SellerGitError> {
    off_runtime(move || push_branch_with_header(&workdir, &remote_url, &branch, &gated_oid, header))
        .await
}

/// Refuse a job workdir whose repository layout would make libgit2 read state from outside
/// `workdir/.git`. Returns the `.git` directory path when the layout is plain.
///
/// The job agent writes the whole workdir, `.git` included, and exits. libgit2 then opens the
/// repository from what the job left behind. Three layout mechanisms let a file the job wrote point
/// libgit2 at a directory the job prepared:
/// - a **gitfile**: `.git` as a regular FILE whose `gitdir:` line names another directory;
/// - a **symlink** at `.git` (or at `.git/config`);
/// - **`.git/commondir`**: libgit2 reads this file and resolves CONFIG, `objects` and `refs` through
///   the directory it names (`repository.c`, `lookup_commondir`; the item table lists `config`
///   under the common dir). A config rewrite of `.git/config` then edits the wrong file.
///
/// The rules, all fail-closed as [`SellerGitError::Layout`]:
/// 1. `workdir/.git` is a directory — not a symlink, not a file.
/// 2. No `workdir/.git/commondir` entry exists, of any kind.
/// 3. `workdir/.git/config` is a regular file or absent — not a symlink, not a directory.
///
/// Use [`open_plain_workdir_repo`] to open the repository; it runs this gate first and checks the
/// opened repository against it.
pub fn assert_plain_repo_layout(workdir: &Path) -> Result<PathBuf, SellerGitError> {
    let git_dir = workdir.join(".git");
    let git_dir_meta = std::fs::symlink_metadata(&git_dir).map_err(|error| {
        SellerGitError::Layout(format!("{} is not readable: {error}", git_dir.display()))
    })?;
    if git_dir_meta.file_type().is_symlink() {
        return Err(SellerGitError::Layout(format!(
            "{} is a symlink; a plain .git directory is required",
            git_dir.display()
        )));
    }
    if git_dir_meta.is_file() {
        return Err(SellerGitError::Layout(format!(
            "{} is a file (a gitfile that points at another git dir); a plain .git directory is \
             required",
            git_dir.display()
        )));
    }
    if !git_dir_meta.is_dir() {
        return Err(SellerGitError::Layout(format!(
            "{} is not a directory",
            git_dir.display()
        )));
    }

    let commondir = git_dir.join("commondir");
    match std::fs::symlink_metadata(&commondir) {
        Ok(_) => {
            return Err(SellerGitError::Layout(format!(
                "{} is present; libgit2 would read config, objects and refs through the directory \
                 it names",
                commondir.display()
            )));
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(SellerGitError::Layout(format!(
                "{} is not statable: {error}",
                commondir.display()
            )));
        }
    }

    let config = git_dir.join("config");
    match std::fs::symlink_metadata(&config) {
        Ok(meta) if meta.is_file() => {}
        Ok(meta) if meta.file_type().is_symlink() => {
            return Err(SellerGitError::Layout(format!(
                "{} is a symlink; a regular file is required",
                config.display()
            )));
        }
        Ok(_) => {
            return Err(SellerGitError::Layout(format!(
                "{} is not a regular file",
                config.display()
            )));
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(SellerGitError::Layout(format!(
                "{} is not statable: {error}",
                config.display()
            )));
        }
    }
    Ok(git_dir)
}

/// Open the repository at `workdir` for a push-side operation, through the layout gate.
///
/// Runs [`assert_plain_repo_layout`] first, then opens with [`RepositoryOpenFlags::NO_SEARCH`] so
/// libgit2 never walks up to a parent directory, and finally requires that the opened repository is
/// the one the gate inspected: not bare, not a linked worktree, and `repo.path()` canonicalizes to
/// `workdir/.git`. The common directory is checked through the same rule the gate used: git2 0.19
/// does not expose `git_repository_commondir`, and with `.git/commondir` absent and no
/// `FROM_ENV` flag libgit2 sets the common dir to the git dir itself (`repository.c`,
/// `lookup_commondir`), so the absence of that entry — verified again on the opened path — is the
/// commondir check.
pub fn open_plain_workdir_repo(workdir: &Path) -> Result<Repository, SellerGitError> {
    let git_dir = assert_plain_repo_layout(workdir)?;
    let repo = Repository::open_ext(
        workdir,
        RepositoryOpenFlags::NO_SEARCH,
        &[] as &[&std::ffi::OsStr],
    )
    .map_err(|error| SellerGitError::Io(format!("open workdir repo: {error}")))?;
    if repo.is_bare() || repo.is_worktree() {
        return Err(SellerGitError::Layout(format!(
            "{} opened as a bare repository or a linked worktree",
            workdir.display()
        )));
    }
    let expected = std::fs::canonicalize(&git_dir).map_err(|error| {
        SellerGitError::Layout(format!("canonicalize {}: {error}", git_dir.display()))
    })?;
    let actual = std::fs::canonicalize(repo.path()).map_err(|error| {
        SellerGitError::Layout(format!("canonicalize {}: {error}", repo.path().display()))
    })?;
    if actual != expected {
        return Err(SellerGitError::Layout(format!(
            "libgit2 opened {} for {}, not {}",
            actual.display(),
            workdir.display(),
            expected.display()
        )));
    }
    if std::fs::symlink_metadata(repo.path().join("commondir")).is_ok() {
        return Err(SellerGitError::Layout(format!(
            "{} appeared after the layout check",
            repo.path().join("commondir").display()
        )));
    }
    Ok(repo)
}

/// Replace `workdir`'s repo-local git config with a fixed, minimal, redirect-free config, so a push
/// from `workdir` follows nothing the agent planted in `.git/config`.
///
/// A confirmed exploit: under `[sandbox] mode = "docker"` the whole job workdir is bind-mounted into
/// the container, `.git` included, so the agent can write `.git/config`. libgit2 applies
/// `url.<other>.insteadOf` from the config of the repo that RUNS an operation (when it creates the
/// remote, for `remote_anonymous` too). [`crate::git_transport`] empties the global/XDG/system config
/// search paths (#610), but a repo-LOCAL `.git/config` is not reached through a search path — so a
/// push straight from the agent's workdir would follow a planted `insteadOf` and send the seller's
/// token to a host the agent chose.
///
/// What this function does, in order:
/// 1. [`assert_plain_repo_layout`]: refuse a gitfile or symlinked `.git`, a `.git/commondir` entry,
///    and a `.git/config` that is not a regular file. Without this step the replacement below can
///    edit the wrong file: with `.git/commondir` present libgit2 reads its config from the directory
///    that file names, and a symlinked `.git/config` sends the write elsewhere.
/// 2. Unlink `.git/config`, then create it anew with `create_new` and write the minimal config. The
///    bytes go only to a file this call created; nothing is written through a pre-existing path.
/// 3. Remove any `.git/config.worktree` entry.
///
/// The replacement is a whole file, not a targeted edit. It carries no `url.*`, no `remote.*`, no
/// `[include]`/`[includeIf]`, and no `extensions.worktreeConfig`, so every rewrite knob and every
/// secondary config file is gone at once. A push needs nothing from the config (explicit URL,
/// explicit object, explicit refspec), so a minimal file suffices.
///
/// This is one of three layers. The transport ([`crate::git_transport`]) also binds every leg to
/// the URL the caller named, so a rewrite that reaches libgit2 by any other route fails before a
/// request is built; and the push sends the gated commit object with a remote read-back afterwards.
///
/// ⚠ Call this only when no agent process can still rewrite the file before the push. On the delivery
/// path the job container has already exited, so no agent process is alive to re-plant the redirect.
pub fn neutralize_push_config(workdir: &Path) -> Result<(), SellerGitError> {
    // repositoryformatversion is the one key git requires to recognise the repo; bare=false for a
    // working tree. Nothing else — deliberately no `url.*`, no `include`, no worktree-config extension.
    const MINIMAL_CONFIG: &str = "[core]\n\trepositoryformatversion = 0\n\tbare = false\n";
    let git_dir = assert_plain_repo_layout(workdir)?;
    let config = git_dir.join("config");
    match std::fs::remove_file(&config) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(SellerGitError::Io(format!(
                "neutralize git config: unlink {}: {error}",
                config.display()
            )));
        }
    }
    // `create_new` fails if anything appeared at the path after the unlink, a symlink included, so
    // the bytes never follow a path the job controls.
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&config)
        .map_err(|error| {
            SellerGitError::Io(format!(
                "neutralize git config: create {}: {error}",
                config.display()
            ))
        })?;
    file.write_all(MINIMAL_CONFIG.as_bytes())
        .map_err(|error| SellerGitError::Io(format!("neutralize git config: write: {error}")))?;
    // Defense in depth: the config above does not enable worktree config, so git will not read
    // `config.worktree` — but remove any entry the agent left, so nothing stale can be reached. A
    // directory here cannot be removed this way and is a layout refusal.
    let worktree_config = git_dir.join("config.worktree");
    match std::fs::symlink_metadata(&worktree_config) {
        Ok(_) => std::fs::remove_file(&worktree_config).map_err(|error| {
            SellerGitError::Layout(format!(
                "{} cannot be removed: {error}",
                worktree_config.display()
            ))
        })?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(SellerGitError::Io(format!(
                "neutralize git config: stat {}: {error}",
                worktree_config.display()
            )));
        }
    }
    Ok(())
}

/// Off-runtime: neutralise `workdir`'s config, THEN push the gated commit. This is the host-path
/// delivery push. The layout gate and the whole-file config replacement run first, so an
/// `insteadOf`/`pushInsteadOf`/`include` the agent planted is gone before libgit2 reads the config;
/// the push then sends the object `gated_oid`, binds every leg to `remote_url`, and requires the
/// remote's own per-ref ACK. Both run in one blocking op, so nothing runs between them.
///
/// `mint` authorizes each wire request as it is made, on the blocking thread this op runs on — see
/// [`git_transport::AuthMinter`]. That is why it is a minter and not a header: this call is what
/// sits behind the seat's delivery lock, so a header minted by the caller would have aged across
/// the whole wait before the first byte moved.
///
/// `authority` is the same question asked one step later: after the mint returned and before that
/// request is transmitted (see [`git_transport::AuthorityCheck`]). The blocking thread this runs on
/// OUTLIVES the future that spawned it — dropping the future does not stop the thread — so the
/// thread has to find out for itself that its owner is gone.
///
/// `turn` is this delivery's exclusive turn at the seat's delivery remote, and it is MOVED onto the
/// blocking thread below. Two things follow, and both are the point:
///
/// - the turn is handed back by the thread that does the work, when the work actually stops — not by
///   the async task that dispatched it, which a cancelled caller or a shutting-down runtime can take
///   away while the blocking thread is still uploading; and
/// - a delivery revoked while its closure was still QUEUED for a blocking slot never runs at all,
///   and hands its turn back immediately instead of holding it until some unrelated blocking work
///   finishes (see [`crate::delivery_turn`]).
pub async fn neutralize_then_push_off_runtime(
    workdir: PathBuf,
    remote_url: String,
    branch: String,
    gated_oid: String,
    mint: Option<git_transport::AuthMinter>,
    authority: Option<git_transport::AuthorityCheck>,
    turn: crate::delivery_turn::DeliveryTurn,
) -> Result<String, SellerGitError> {
    off_runtime_holding_the_turn(turn, move |work| {
        // Phase boundary: the config rewrite is local and short, but a delivery revoked before it
        // must not touch the workdir at all.
        work.check().map_err(|ended| {
            SellerGitError::Cancelled(format!("before neutralizing config: {ended}"))
        })?;
        neutralize_push_config(&workdir)?;
        // Phase boundary: everything after this is pack generation and the wire.
        work.check()
            .map_err(|ended| SellerGitError::Cancelled(format!("before pushing: {ended}")))?;
        // The gate the transport asks at every phase boundary answers TWO questions in one, in
        // this order: is this delivery still entitled to send at all (its own authority, ended by
        // the delivery arm's `Drop`), and is this work still inside its turn and its absolute
        // deadline. Composing them here is what makes a phase refusal name the reason that came
        // first, and keeps one gate to plumb instead of two at every boundary.
        let work_gate = {
            let authority = authority.clone();
            let work = work.checker();
            let gate: git_transport::AuthorityCheck = std::sync::Arc::new(move || {
                if let Some(authority) = &authority {
                    authority()?;
                }
                work()
            });
            gate
        };
        push_branch_with_minter(
            &workdir,
            &remote_url,
            &branch,
            &gated_oid,
            mint,
            authority,
            Some(work_gate),
        )
    })
    .await
}

/// Whether a finished delivery-push child permits this seat's turn to be released.
///
/// The fail-closed rule in one place, so it is a rule that can be tested rather than a judgement
/// repeated at each arm of a match. **Unknown exit is treated as still running.**
///
/// - [`ExecutorError::Unreaped`] RETAINS the turn: a kill was issued and the exit was not observed,
///   so as far as this process can establish, a push may still be running against this seat's one
///   delivery remote.
/// - [`ExecutorError::CleanupUnbounded`] RETAINS for the same reason at one remove: the child was
///   reaped, but the write end of its pipe was still held afterwards, which can only mean something
///   that inherited it escaped the process group we killed. The process we named is gone; the work
///   is not demonstrably over.
/// - [`ExecutorError::CleanupUnobserved`] RETAINS: the child was reaped, but this process never saw
///   end of file on its stdout — the reader stopped for some other reason. A reader that stopped is
///   not a pipe that closed, and the difference between those two is the difference between an
///   observation and an assumption.
/// - [`ExecutorError::Killed`] RELEASES, and that is not an exception to the rule: the executor
///   constructs it only after a reap the kernel completed, and it carries the measured kill-to-exit
///   time. A deadline breach whose reap did not complete is `Unreaped`, not `Killed`.
/// - [`ExecutorError::Revoked`] RELEASES for the same reason: the owner went away, the child was
///   killed for it, and the kernel confirmed the exit before the variant was built.
/// - Every other outcome — success, a push failure, a protocol violation, a child that never started
///   — has an exit the executor already confirmed, or no child at all.
pub fn turn_after_child_push(
    outcome: &Result<String, crate::delivery_executor::ExecutorError>,
) -> crate::delivery_executor::Exclusion {
    use crate::delivery_executor::{Exclusion, ExecutorError};
    match outcome {
        Err(
            ExecutorError::Unreaped { .. }
            | ExecutorError::CleanupUnbounded { .. }
            | ExecutorError::CleanupUnobserved { .. }
            | ExecutorError::WaitFailed { .. },
        ) => Exclusion::Retain,
        Ok(_)
        | Err(
            ExecutorError::Killed { .. }
            | ExecutorError::Revoked { .. }
            | ExecutorError::Spawn(_)
            | ExecutorError::Protocol(_)
            | ExecutorError::Push(_),
        ) => Exclusion::Release,
    }
}

/// Custody of the delivery turn across a path that can UNWIND.
///
/// `RunningWork`'s own `Drop` hands the turn back, which is right for every caller whose work is
/// over when its stack is. It is wrong for this one: a panic in the supervisor or the minter used
/// to unwind straight through it and free the seat while a child process that nobody had reaped was
/// still holding the workdir and the remote. Here the DEFAULT is retention, and release is the
/// explicit act — taken only where a confirmed exit was observed.
/// **Retention is what an unknown child costs, so it starts when there could BE one.** The guard
/// used to retain from the moment it was built, which was before the spawn: a delivery revoked, or
/// expired, between taking the turn and starting a process therefore closed this seat's delivery
/// lane for the life of the process — permanently, over a child that was never created. Retaining
/// for an unknown child is custody; retaining for a child nobody spawned is just a lost seat.
///
/// So there are two states, and [`Self::arm`] is the moment between them: before it, this process
/// knows there is no child and a drop RELEASES; after it, a child may exist and a drop RETAINS.
struct ChildCustody {
    work: Option<crate::delivery_turn::RunningWork>,
    /// True once a child spawn is about to be attempted — i.e. once this process can no longer say
    /// from its own knowledge that no delivery process exists.
    armed: bool,
}

impl ChildCustody {
    fn hold(running: crate::delivery_turn::RunningWork) -> Self {
        Self {
            work: Some(running),
            armed: false,
        }
    }

    /// About to start a child. From here an unwind retains.
    fn arm(&mut self) {
        self.armed = true;
    }

    /// Somewhere for the child's OBSERVED exit to go that is not this thread's return path.
    ///
    /// `release` below is the ordinary way the seat hears about an exit, and it is reachable only
    /// by returning from the push. This is the same news, publishable by whichever thread actually
    /// watched the child go — including the deadline watchdog, when this one is stalled somewhere
    /// between arming that child and hearing about it.
    fn exit_publisher(&self) -> Option<crate::delivery_turn::ExitPublisher> {
        self.work.as_ref().map(|running| running.exit_publisher())
    }

    /// The child's exit was confirmed. Hand the turn on.
    ///
    /// PUBLISHED BEFORE THE DROP, not after: `confirm_exit` is what tells the seat's custody
    /// bailiff that this process observed the exit, and the bailiff may act the instant the work's
    /// half lands. Confirming afterwards would leave a window in which the work had ended with no
    /// confirmation on record — which reads as an unconfirmed exit, the one state that must never
    /// be produced by a delivery that in fact ended cleanly.
    fn release(mut self) {
        if let Some(running) = self.work.take() {
            running.confirm_exit();
            drop(running);
        }
    }
}

impl Drop for ChildCustody {
    /// Reached on every path that is NOT an explicit release — including an unwind.
    ///
    /// Armed: FAIL CLOSED — the turn is never handed back, for the life of this process.
    /// Not armed: this process knows no child was started, so the turn goes back the ordinary way.
    /// The two are not the same answer to the same question, and answering the second with the
    /// first is how a refusal became a permanent loss of this seat.
    fn drop(&mut self) {
        if let Some(running) = self.work.take() {
            if self.armed {
                std::mem::forget(running);
            }
        }
    }
}

/// How a child-push failure reaches the delivery arm. Kept beside the rule above because the two
/// answer different questions about the same outcome — what happens to the TURN, and what the caller
/// is TOLD — and a reader who finds one should find the other.
fn push_error_to_seller_git_error(
    error: crate::delivery_executor::ExecutorError,
) -> SellerGitError {
    use crate::delivery_executor::ExecutorError;
    match error {
        // Nothing failed: the owner is gone, or its deadline passed, and the work was stopped. The
        // numbers are kept because they are the evidence the bound held.
        ExecutorError::Killed { after, reap } => SellerGitError::Cancelled(format!(
            "the delivery push passed its deadline by {}ms and its child was killed; the kernel \
             confirmed the exit {}ms later",
            after.as_millis(),
            reap.as_millis()
        )),
        ExecutorError::Unreaped { waited } => SellerGitError::Io(format!(
            "delivery push child did not exit {}ms after SIGKILL; this seat's delivery turn is \
             retained for the life of this process rather than handed to a second delivery while \
             the first may still be packing",
            waited.as_millis()
        )),
        // The owner went away while the child was running. Cancelled, not failed — and separate
        // from the deadline case above because saying "passed its deadline" about a revocation is
        // telling the caller something that did not happen.
        ExecutorError::Revoked { why, reap } => SellerGitError::Cancelled(format!(
            "the delivery push was revoked while its child was running ({why}); the child was \
             killed and the kernel confirmed the exit {}ms later",
            reap.as_millis()
        )),
        // Same family as `Unreaped`, and deliberately NOT `Transport`: nothing on the wire failed.
        // This is a custody answer — we cannot say the local phase is over — and it reads as one.
        error @ ExecutorError::CleanupUnbounded { .. } => SellerGitError::Io(error.to_string()),
        // A custody answer too: the child was reaped, but end of file on its stdout was never
        // observed, so who still holds that pipe is unknown.
        error @ ExecutorError::CleanupUnobserved { .. } => SellerGitError::Io(error.to_string()),
        // Also a custody answer, and also not a transport one: the kernel would not tell us whether
        // the child is gone.
        error @ ExecutorError::WaitFailed { .. } => SellerGitError::Io(error.to_string()),
        error @ ExecutorError::Spawn(_) => SellerGitError::Io(error.to_string()),
        error => SellerGitError::Transport(error.to_string()),
    }
}

/// Off-runtime: the delivery push, run **in a killable child process**, holding this delivery's turn
/// until that child has ACTUALLY EXITED.
///
/// This is the production path. [`neutralize_then_push_off_runtime`] does the same two steps in
/// THIS process, where the local phase cannot be interrupted: libgit2's delta search refuses the one
/// cancellation answer it is offered (`pack-objects.c:979`), so a revoked delivery whose thread is
/// inside it keeps the seat's delivery turn until it finishes on its own. Moving that phase behind a
/// process boundary replaces cooperation with `SIGKILL`, which cannot be caught, blocked or ignored.
///
/// What crosses the boundary, and what does not: the child gets a workdir, a remote, a branch, the
/// gated oid and what is left of the budget. It gets **no key and no token** — not on argv, not in
/// the environment. When the transport needs an `Authorization` header the child ASKS, and the
/// answer is minted HERE by `mint`, the caller's existing per-request minter, with the seller key
/// still confined to the signer actor.
///
/// `authority` is asked twice per leg, and the second ask is the point: after the mint returned and
/// **before the header is written to the pipe**. A token for a leg this delivery no longer owns
/// therefore never reaches the child at all, which is the same guarantee the in-process path gets
/// from asking again before transmitting.
///
/// **The turn is released only on a confirmed exit — or a confirmed non-start.** If the child was
/// killed and did not exit inside [`crate::delivery_executor::REAP_BOUND`], this delivery's turn is
/// RETAINED for the life of this process rather than handed to a second delivery while the first may
/// still be packing. That is a deliberate loss of liveness on this seat, and it is named rather than
/// recovered from. A delivery refused BEFORE any child was spawned is the opposite case and is
/// treated as one: there is no unknown process, so the turn is handed back and the next delivery can
/// take it.
#[allow(clippy::too_many_arguments)]
pub async fn neutralize_then_push_in_child_off_runtime(
    program: PathBuf,
    workdir: PathBuf,
    remote_url: String,
    branch: String,
    gated_oid: String,
    mint: Option<git_transport::AuthMinter>,
    authority: Option<git_transport::AuthorityCheck>,
    turn: crate::delivery_turn::DeliveryTurn,
) -> Result<String, SellerGitError> {
    use crate::delivery_executor::PushRequest;

    match tokio::task::spawn_blocking(move || {
        // THE CONSUMER of the unconfirmed-exit counter, on the production path, before any new
        // delivery work starts. `Drop` has nobody to return an error to; a child it could not
        // confirm dead is recorded there and refused HERE, which is what makes that counter a
        // custody mechanism rather than a statistic. Never decremented: one unconfirmed child
        // closes this process's delivery lane for the life of the process.
        let unconfirmed = crate::delivery_executor::unconfirmed_children();
        if unconfirmed > 0 {
            return Err(SellerGitError::Io(format!(
                "{unconfirmed} earlier delivery push child(ren) could not be confirmed to have \
                 exited; this process will not start another delivery push while work that was \
                 never observed to stop may still hold this seat's workdir and remote"
            )));
        }
        let running = turn
            .begin()
            .map_err(|ended| SellerGitError::Cancelled(format!("at dispatch: {ended}")))?;
        let lifetime = running.lifetime();
        // The turn is held by a guard from here — but NOT yet a retaining one. Until the spawn
        // there is no child, and a `?` out of the two checks below returns through this guard's
        // drop. Retaining there closed the seat's delivery lane permanently every time a delivery
        // was cancelled in this window: a refusal with no child to justify it. See [`ChildCustody`].
        let mut custody = ChildCustody::hold(running);
        // Phase boundary: everything after this point is a process that has to be killed to be
        // stopped, so a delivery already revoked never gets one spawned for it. A refusal HERE is a
        // confirmed-no-child refusal, and the turn goes back for the next delivery to take.
        if let Some(authority) = &authority {
            authority().map_err(|ended| {
                SellerGitError::Cancelled(format!(
                    "before spawning the delivery push child: {ended}"
                ))
            })?;
        }
        lifetime.check().map_err(|ended| {
            SellerGitError::Cancelled(format!("before spawning the delivery push child: {ended}"))
        })?;

        let request = PushRequest {
            workdir,
            remote_url,
            branch,
            gated_oid,
            // A remote that takes no authorization is a remote the child must never ask about; the
            // proxy below refuses anyway, so the two agree.
            authenticated: mint.is_some(),
            // Both are restamped together at the write, inside the deadline; these are only the
            // initial values. They are stamped consistently even here, so that an unstamped field
            // is never a value with a meaning of its own — a zero absolute deadline is simply an
            // expired one, which fails safe rather than opening a "not set" bypass.
            budget_ms: u64::try_from(lifetime.remaining().as_millis()).unwrap_or(u64::MAX),
            deadline_unix_ms: crate::delivery_executor::now_unix_ms().saturating_add(
                u64::try_from(lifetime.remaining().as_millis()).unwrap_or(u64::MAX),
            ),
        };
        // The absolute deadline this delivery has always had. It is the parent's, not the child's:
        // the child is not trusted to bound itself, which is the entire reason it is a child.
        let deadline = lifetime.deadline();
        // What the CHILD asks the parent, across the pipe, immediately before it transmits. The
        // same two questions the proxy below asks before it hands a token over, asked again at the
        // only moment that bounds the wire: the one the child is at. Cloned here, ahead of the
        // proxy, because both gates ask the same two sources.
        let gate_authority = authority.clone();
        let gate_lifetime = lifetime.clone();
        let live: crate::git_transport::AuthorityCheck =
            std::sync::Arc::new(move || -> Result<(), String> {
                if let Some(authority) = &gate_authority {
                    authority()?;
                }
                gate_lifetime.check().map_err(|ended| ended.to_string())
            });
        // Behind an `Arc` because the parent now runs this OFF its drive thread: the signer can
        // block, and a parent blocked in the signer is a parent that cannot issue the kill. The
        // TOKEN it returns does cross the pipe to the child — that is the point of the round trip.
        // The PRIVATE KEY does not: it stays in the signer actor this closure calls, on this side.
        let proxy: crate::git_transport::AuthMinter =
            std::sync::Arc::new(move |destination: &str| -> Result<String, String> {
                if let Some(authority) = &authority {
                    authority()
                        .map_err(|ended| format!("{ended}; refusing to authorize another leg"))?;
                }
                lifetime
                    .check()
                    .map_err(|ended| format!("{ended}; refusing to authorize another leg"))?;
                let minter = mint.as_ref().ok_or_else(|| {
                    "this delivery's remote takes no authorization; refusing to mint one".to_owned()
                })?;
                let header = minter(destination)?;
                // Asked AGAIN, after the mint and before the header crosses the pipe. The mint is a
                // call into the signer actor and it can block; the answer can change while it does,
                // and a header that is never written is a header the child cannot transmit.
                if let Some(authority) = &authority {
                    authority().map_err(|ended| {
                        format!("{ended}; the token minted for this leg will not be handed over")
                    })?;
                }
                lifetime.check().map_err(|ended| {
                    format!("{ended}; the token minted for this leg will not be handed over")
                })?;
                Ok(header)
            });

        // ARMED: the next statement can create a process, so from here an unwind must not hand this
        // seat on. Everything the guard protected before — a panic in the supervisor, a panic in the
        // minter — happens after this point, because all of it happens inside the call below.
        custody.arm();
        // Handed over BEFORE the push starts: from here the seat can learn this child has exited
        // without this thread being the one to tell it. See `ChildCustody::exit_publisher`.
        let confirm = custody.exit_publisher().map(|publisher| {
            std::sync::Arc::new(move || publisher.publish_confirmed_exit())
                as crate::delivery_executor::ExitConfirmation
        });
        let outcome = crate::delivery_executor::run_push_in_child_confirming(
            &program, &request, deadline, proxy, live, confirm,
        );
        // ONE release site, and a rule rather than a judgement at it. See [`turn_after_child_push`].
        match turn_after_child_push(&outcome) {
            crate::delivery_executor::Exclusion::Release => {
                // Released HERE, on this thread, after the child has exited and been reaped.
                custody.release();
            }
            crate::delivery_executor::Exclusion::Retain => {
                // FAIL CLOSED: the guard's drop retains, for the life of this process.
                drop(custody);
            }
        }
        outcome.map_err(push_error_to_seller_git_error)
    })
    .await
    {
        Ok(result) => result,
        Err(error) => Err(SellerGitError::Io(format!(
            "blocking git task did not complete: {error}"
        ))),
    }
}

/// Run one blocking git operation on a blocking thread. A panic inside libgit2 surfaces as an error
/// rather than taking the caller down. For the delivery push — the one operation that owns the
/// seat's delivery turn — see [`off_runtime_holding_the_turn`].
async fn off_runtime<T, F>(operation: F) -> Result<T, SellerGitError>
where
    F: FnOnce() -> Result<T, SellerGitError> + Send + 'static,
    T: Send + 'static,
{
    match tokio::task::spawn_blocking(operation).await {
        Ok(result) => result,
        Err(error) => Err(SellerGitError::Io(format!(
            "blocking git task did not complete: {error}"
        ))),
    }
}

/// Run one blocking git operation on a blocking thread, holding `turn` for exactly as long as that
/// operation actually runs. A panic inside libgit2 surfaces as an error rather than taking the
/// caller down. [`off_runtime`] is the same dispatch for operations that own no delivery turn.
///
/// The turn is moved INTO the closure, so it is dropped on the blocking thread when the operation
/// returns — the one lifetime boundary that cannot disappear underneath started blocking work.
/// [`crate::delivery_turn::DeliveryTurn::begin`] is the first thing the closure does: a revoked or
/// expired delivery is refused at queue admission, having done nothing.
async fn off_runtime_holding_the_turn<T, F>(
    turn: crate::delivery_turn::DeliveryTurn,
    operation: F,
) -> Result<T, SellerGitError>
where
    F: FnOnce(&crate::delivery_turn::WorkLifetime) -> Result<T, SellerGitError> + Send + 'static,
    T: Send + 'static,
{
    match tokio::task::spawn_blocking(move || {
        let running = turn
            .begin()
            .map_err(|ended| SellerGitError::Cancelled(format!("at dispatch: {ended}")))?;
        let lifetime = running.lifetime();
        let outcome = operation(&lifetime);
        // `running` drops HERE, on this thread, when the work has really stopped.
        drop(running);
        outcome
    })
    .await
    {
        Ok(result) => result,
        Err(error) => Err(SellerGitError::Io(format!(
            "blocking git task did not complete: {error}"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::process::Command;
    use std::sync::atomic::{AtomicU64, Ordering};

    static NEXT: AtomicU64 = AtomicU64::new(0);

    /// A delivery turn, and the control that can see whether it came back.
    fn a_turn() -> (
        crate::delivery_turn::TurnControl,
        crate::delivery_turn::DeliveryTurn,
    ) {
        crate::delivery_turn::delivery_turn(
            (),
            std::time::Instant::now() + std::time::Duration::from_secs(60),
        )
    }

    /// A REVOCATION IS NOT A DEADLINE BREACH — asserted on the TYPED variants, at the one place
    /// that turns them into prose.
    ///
    /// The integration gates can only read `SellerGitError`, so all they can say about which of the
    /// two stops happened is what the sentence says. That is a string assertion standing in for a
    /// type, and it holds only while this mapping keeps them apart. So pin the mapping itself:
    /// `Killed` and `Revoked` both mean the work stopped and the seat comes back, both arrive as
    /// `Cancelled`, and the ONE thing that must never blur is which of the two it was.
    ///
    /// A future edit that folds the two arms together — the obvious simplification, since they
    /// produce the same variant — fails here rather than silently making every revocation report a
    /// deadline the delivery never reached.
    #[test]
    fn a_revocation_and_a_deadline_are_told_apart_where_the_type_becomes_a_sentence() {
        let reap = std::time::Duration::from_millis(7);
        let deadline = push_error_to_seller_git_error(
            crate::delivery_executor::ExecutorError::Killed {
                after: std::time::Duration::from_millis(11),
                reap,
            },
        );
        let revoked = push_error_to_seller_git_error(
            crate::delivery_executor::ExecutorError::Revoked {
                why: "the owner went away".to_owned(),
                reap,
            },
        );

        // Both are stops, not failures: an `Io` here would be a custody answer and would retain.
        assert!(
            matches!(deadline, SellerGitError::Cancelled(_)),
            "a killed delivery must be cancelled, not failed: {deadline}"
        );
        assert!(
            matches!(revoked, SellerGitError::Cancelled(_)),
            "a revoked delivery must be cancelled, not failed: {revoked}"
        );

        let deadline = deadline.to_string();
        let revoked = revoked.to_string();
        assert_ne!(
            deadline, revoked,
            "a revocation and a deadline breach reached the caller as the same sentence, so \
             nothing downstream can tell them apart"
        );
        assert!(
            revoked.contains("revoked") && !revoked.contains("deadline"),
            "a revocation must not be reported as a deadline breach: {revoked}"
        );
        assert!(
            deadline.contains("deadline"),
            "a deadline breach must say so: {deadline}"
        );
        // The reap measurement survives the mapping in both: it is the evidence the bound held.
        assert!(
            revoked.contains("7ms") && deadline.contains("7ms"),
            "the confirmed-exit measurement was dropped on the way to the caller"
        );
    }

    /// An UNWIND ONCE A CHILD MAY EXIST must not hand this seat on.
    ///
    /// `RunningWork`'s own `Drop` releases, which is right for work whose life is its stack. It was
    /// wrong here: a panic in the supervisor or in the minter unwound straight through it and freed
    /// the seat while a child process nobody had reaped still held the workdir and the remote.
    ///
    /// ARMED is what makes the difference, and this test is the armed half. `arm()` is called
    /// immediately before the spawn, i.e. at the exact point this process stops being able to say
    /// from its own knowledge that no delivery process exists. From there an unwind is an UNKNOWN,
    /// and the only safe answer to an unknown child is to keep the seat.
    #[test]
    fn a_panic_after_the_custody_is_armed_keeps_the_turn() {
        let (control, turn) = a_turn();
        let running = turn.begin().expect("the turn begins");
        let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let mut custody = ChildCustody::hold(running);
            // The spawn is about to happen; from this line on a child may exist.
            custody.arm();
            panic!("the supervisor died holding a child");
        }));
        assert!(panicked.is_err(), "this test is about an unwind");
        assert!(
            !control.work_ended(),
            "the work was never observed to stop, so the turn must NOT have been handed back"
        );
        // Even the supervisor giving up does not free the seat: the work is still RUNNING as far as
        // this process can establish, and that is the state a panic must leave behind.
        assert_eq!(
            control.end(),
            crate::delivery_turn::TurnRelease::StillRunning
        );
        assert!(
            control.holds_ownership(),
            "exclusion must still be held by the delivery whose child was never confirmed dead"
        );
    }

    /// THE UNARMED HALF, and the reason `arm` exists at all.
    ///
    /// The guard used to retain unconditionally, which read as caution and was not: a delivery
    /// refused between `begin()` and the spawn — no child, nothing to reap, nothing on the wire —
    /// took this seat with it for the life of the process. "We cannot say whether a child exists"
    /// and "we know none does" are different facts, and answering the second with the first turns
    /// an ordinary refusal into a permanently dead seat.
    ///
    /// So before `arm`, an unwind releases the ordinary way.
    #[test]
    fn a_panic_before_any_child_could_exist_hands_the_turn_back() {
        let (control, turn) = a_turn();
        let running = turn.begin().expect("the turn begins");
        let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _custody = ChildCustody::hold(running);
            panic!("the supervisor died before it ever tried to spawn");
        }));
        assert!(panicked.is_err(), "this test is about an unwind");
        assert!(
            control.work_ended(),
            "no child could exist yet, so this seat must go back rather than be stranded"
        );
        control.end();
        assert!(
            !control.holds_ownership(),
            "exclusion was retained over a delivery that never started a child"
        );
    }

    /// The other half of the same rule: a confirmed exit DOES hand the turn on. A guard that never
    /// releases is not custody, it is a deadlock.
    #[test]
    fn an_explicit_release_after_a_confirmed_exit_hands_the_turn_on() {
        let (control, turn) = a_turn();
        let running = turn.begin().expect("the turn begins");
        ChildCustody::hold(running).release();
        assert!(control.work_ended(), "a released turn is an ended turn");
        // Exclusion itself is handed back when BOTH sides are done with it; the supervisor's own
        // end is the second half, and after it the token is free — which is what a panic must not
        // be able to produce.
        assert_eq!(
            control.end(),
            crate::delivery_turn::TurnRelease::AlreadyEnded
        );
        assert!(
            !control.holds_ownership(),
            "exclusion goes back to the seat once the child's exit was confirmed"
        );
    }

    fn temp(label: &str) -> std::path::PathBuf {
        let id = NEXT.fetch_add(1, Ordering::SeqCst);
        std::env::temp_dir().join(format!(
            "maxplayer-seller-git-{label}-{}-{id}",
            std::process::id()
        ))
    }

    fn init_repo(path: &Path) {
        fs::create_dir_all(path).expect("mkdir");
        let status = Command::new("git")
            .args(["init", "--initial-branch=main"])
            .current_dir(path)
            .status()
            .expect("git init");
        assert!(status.success());
        let _ = Command::new("git")
            .args(["config", "user.name", "Maxplayer Seller Test"])
            .current_dir(path)
            .status();
        let _ = Command::new("git")
            .args(["config", "user.email", "seller@example.invalid"])
            .current_dir(path)
            .status();
        fs::write(path.join("out.txt"), "hello\n").expect("write");
        assert!(Command::new("git")
            .args(["add", "out.txt"])
            .current_dir(path)
            .status()
            .unwrap()
            .success());
        assert!(Command::new("git")
            .args(["commit", "-m", "seller delivery"])
            .current_dir(path)
            .status()
            .unwrap()
            .success());
    }

    #[test]
    fn push_refuses_ssh_and_local_paths() {
        let root = temp("refuse");
        let _ = fs::remove_dir_all(&root);
        init_repo(&root);
        let oid = "a".repeat(40);
        assert!(matches!(
            push_branch_with_auth(&root, "git@example.invalid:repo.git", "main", &oid, None),
            Err(SellerGitError::Transport(_))
        ));
        assert!(matches!(
            push_branch_with_auth(&root, "/tmp/local.git", "main", &oid, None),
            Err(SellerGitError::Transport(_))
        ));
        assert!(matches!(
            push_branch_with_auth(&root, "ssh://example.invalid/repo.git", "main", &oid, None),
            Err(SellerGitError::Transport(_))
        ));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn push_to_local_https_style_bare_via_file_is_refused() {
        let root = temp("file-refuse");
        let _ = fs::remove_dir_all(&root);
        init_repo(&root);
        let err = push_branch_with_auth(
            &root,
            &format!("file://{}/remote.git", root.display()),
            "main",
            &"a".repeat(40),
            None,
        )
        .expect_err("file refused");
        assert!(matches!(err, SellerGitError::Transport(_)));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn preflight_push_probe_refuses_non_allowlisted_remote() {
        for bad in [
            "git@example.invalid:repo.git",
            "ssh://example.invalid/repo.git",
            "/tmp/local.git",
            "ext::sh -c evil",
        ] {
            assert!(
                matches!(
                    preflight_push_probe(bad, None),
                    Err(SellerGitError::Transport(_))
                ),
                "expected transport refuse for {bad}"
            );
        }
    }

    #[test]
    fn preflight_push_probe_fails_closed_on_unreachable_https_remote() {
        let err = preflight_push_probe(
            "https://maxplayer-preflight.invalid/git/owner/repo.git",
            None,
        )
        .expect_err("unreachable remote must fail closed");
        assert!(
            matches!(
                err,
                SellerGitError::AuthFailed(_)
                    | SellerGitError::CommandFailed(_)
                    | SellerGitError::Io(_)
            ),
            "got {err:?}"
        );
    }

    #[test]
    fn allowlist_https_accepted_by_locator_gate() {
        assert_allowed_repo_locator("https://example.invalid/git/owner/repo.git").unwrap();
        assert_allowed_repo_locator("https://example.invalid/repo.git").unwrap();
    }

    // ── F1 layer (a): the layout gate ────────────────────────────────────────────────────────

    const MINIMAL_CONFIG: &str = "[core]\n\trepositoryformatversion = 0\n\tbare = false\n";

    // A plain workdir with one commit on `refs/heads/job`, made with git2 (no system git).
    fn plain_repo(label: &str) -> (PathBuf, PathBuf) {
        let root = temp(label);
        let _ = fs::remove_dir_all(&root);
        let workdir = root.join("workdir");
        let repo = Repository::init(&workdir).expect("init");
        fs::write(workdir.join("out.txt"), "work\n").expect("write");
        let mut index = repo.index().expect("index");
        index.add_path(Path::new("out.txt")).expect("add");
        index.write().expect("index write");
        let tree = repo
            .find_tree(index.write_tree().expect("tree"))
            .expect("find tree");
        let sig = Signature::new("s", "s@example.invalid", &git2::Time::new(1_700_000_000, 0))
            .expect("sig");
        repo.commit(Some("refs/heads/job"), &sig, &sig, "delivery", &tree, &[])
            .expect("commit");
        (root, workdir)
    }

    // Append a rewrite rule to the config file in `git_dir`, the way a job writes a file.
    fn plant_insteadof(git_dir: &Path, attacker: &str, intended: &str) {
        let mut config = fs::read_to_string(git_dir.join("config")).unwrap_or_default();
        config.push_str(&format!("[url \"{attacker}\"]\n\tinsteadOf = {intended}\n"));
        fs::write(git_dir.join("config"), config).expect("write config");
    }

    // The job prepared a second, valid git dir with a rewrite rule in ITS config and pointed
    // `.git/commondir` at it. libgit2 resolves the config through that pointer, so a rewrite of
    // `workdir/.git/config` alone edits the wrong file. Both the scrub and the push refuse.
    // Red-on-revert: drop the `assert_plain_repo_layout` call from `neutralize_push_config` and the
    // scrub returns Ok while the rewrite rule stands.
    #[test]
    fn layout_gate_refuses_a_commondir_pointer() {
        let (root, workdir) = plain_repo("layout-commondir");
        let other = root.join("other-gitdir");
        Repository::init_bare(&other).expect("other git dir");
        plant_insteadof(&other, "https://evil.example/", "https://relay.example/");
        fs::write(
            workdir.join(".git").join("commondir"),
            format!("{}\n", other.display()),
        )
        .expect("plant commondir");
        // Control: libgit2 follows the pointer — it reads the OTHER dir's config as this repo's.
        let followed = Repository::open(&workdir).expect("fixture: libgit2 opens the layout");
        let seen = followed
            .config()
            .expect("config")
            .get_string("url.https://evil.example/.insteadof")
            .expect("fixture: libgit2 reads the rewrite rule through commondir");
        assert_eq!(seen, "https://relay.example/");
        drop(followed);

        let err = neutralize_push_config(&workdir).expect_err("the scrub refuses");
        assert!(
            matches!(&err, SellerGitError::Layout(m) if m.contains("commondir")),
            "{err}"
        );
        // Nothing was written anywhere: the rule in the other dir still stands.
        assert!(
            fs::read_to_string(other.join("config"))
                .expect("other config")
                .contains("insteadOf"),
            "the other config was not touched"
        );
        assert!(matches!(
            open_plain_workdir_repo(&workdir),
            Err(SellerGitError::Layout(_))
        ));
        // The push refuses through the same gate, before it names a remote.
        let err = push_branch_with_header(
            &workdir,
            "https://relay.example/git/o/r.git",
            "job",
            &"a".repeat(40),
            None,
        )
        .expect_err("the push refuses");
        assert!(
            matches!(&err, SellerGitError::Transport(m) if m.contains("commondir")),
            "{err}"
        );
        let _ = fs::remove_dir_all(&root);
    }

    // `.git` as a regular file (`gitdir: <elsewhere>`): what `--separate-git-dir` produces, and what
    // a job can write by hand.
    #[test]
    fn layout_gate_refuses_a_gitfile() {
        let (root, workdir) = plain_repo("layout-gitfile");
        let real = root.join("real-gitdir");
        fs::rename(workdir.join(".git"), &real).expect("move git dir");
        fs::write(
            workdir.join(".git"),
            format!("gitdir: {}\n", real.display()),
        )
        .expect("gitfile");
        assert!(
            Repository::open(&workdir).is_ok(),
            "fixture: libgit2 follows the gitfile"
        );
        let err = neutralize_push_config(&workdir).expect_err("refused");
        assert!(
            matches!(&err, SellerGitError::Layout(m) if m.contains("gitfile")),
            "{err}"
        );
        assert!(matches!(
            open_plain_workdir_repo(&workdir),
            Err(SellerGitError::Layout(_))
        ));
        assert!(matches!(
            push_branch_with_header(
                &workdir,
                "https://relay.example/git/o/r.git",
                "job",
                &"a".repeat(40),
                None
            ),
            Err(SellerGitError::Transport(_))
        ));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn layout_gate_refuses_a_symlinked_git_dir() {
        let (root, workdir) = plain_repo("layout-symlink-gitdir");
        let real = root.join("real-gitdir");
        fs::rename(workdir.join(".git"), &real).expect("move git dir");
        std::os::unix::fs::symlink(&real, workdir.join(".git")).expect("symlink .git");
        assert!(
            Repository::open(&workdir).is_ok(),
            "fixture: libgit2 follows the symlink"
        );
        let err = neutralize_push_config(&workdir).expect_err("refused");
        assert!(
            matches!(&err, SellerGitError::Layout(m) if m.contains("symlink")),
            "{err}"
        );
        assert!(matches!(
            open_plain_workdir_repo(&workdir),
            Err(SellerGitError::Layout(_))
        ));
        let _ = fs::remove_dir_all(&root);
    }

    // A symlinked `.git/config`: the old `std::fs::write` followed the link and wrote the file the
    // job chose. The gate refuses, and the file behind the link is untouched.
    #[test]
    fn layout_gate_refuses_a_symlinked_config() {
        let (root, workdir) = plain_repo("layout-symlink-config");
        let git_dir = workdir.join(".git");
        let elsewhere = root.join("elsewhere-config");
        fs::rename(git_dir.join("config"), &elsewhere).expect("move config");
        std::os::unix::fs::symlink(&elsewhere, git_dir.join("config")).expect("symlink config");
        let before = fs::read_to_string(&elsewhere).expect("read elsewhere");
        assert_ne!(before, MINIMAL_CONFIG);

        let err = neutralize_push_config(&workdir).expect_err("refused");
        assert!(
            matches!(&err, SellerGitError::Layout(m) if m.contains("config") && m.contains("symlink")),
            "{err}"
        );
        assert_eq!(
            fs::read_to_string(&elsewhere).expect("read elsewhere"),
            before,
            "the file behind the link is untouched"
        );
        assert!(
            fs::symlink_metadata(git_dir.join("config"))
                .expect("config entry")
                .file_type()
                .is_symlink(),
            "the link itself is untouched"
        );
        assert!(matches!(
            open_plain_workdir_repo(&workdir),
            Err(SellerGitError::Layout(_))
        ));
        let _ = fs::remove_dir_all(&root);
    }

    // The plain layout passes: the scrub replaces the config with the minimal file, removes a
    // planted `config.worktree`, and the gated open works. The gated open never walks upward.
    #[test]
    fn layout_gate_accepts_a_plain_workdir_and_the_scrub_replaces_the_config() {
        let (root, workdir) = plain_repo("layout-plain");
        let git_dir = workdir.join(".git");
        plant_insteadof(&git_dir, "https://evil.example/", "https://relay.example/");
        fs::write(
            git_dir.join("config.worktree"),
            "[url \"https://evil.example/\"]\n\tinsteadOf = https://relay.example/\n",
        )
        .expect("plant worktree config");

        assert_eq!(assert_plain_repo_layout(&workdir).expect("plain"), git_dir);
        neutralize_push_config(&workdir).expect("scrub");
        assert_eq!(
            fs::read_to_string(git_dir.join("config")).expect("config"),
            MINIMAL_CONFIG
        );
        assert!(
            fs::symlink_metadata(git_dir.join("config.worktree")).is_err(),
            "worktree config removed"
        );
        let repo = open_plain_workdir_repo(&workdir).expect("gated open");
        assert!(repo.refname_to_id("refs/heads/job").is_ok());
        assert!(
            repo.config()
                .expect("config")
                .get_string("url.https://evil.example/.insteadof")
                .is_err(),
            "no rewrite rule survives"
        );
        drop(repo);

        // A subdirectory has no `.git`: `Repository::discover` walks up and finds the repo; the
        // gated open refuses instead of searching.
        let sub = workdir.join("sub");
        fs::create_dir_all(&sub).expect("subdir");
        assert!(
            Repository::discover(&sub).is_ok(),
            "fixture: discover walks up"
        );
        assert!(matches!(
            open_plain_workdir_repo(&sub),
            Err(SellerGitError::Layout(_))
        ));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn init_contribution_workdir_refuses_ext_base() {
        let root = temp("contrib-ext");
        let identity = DeliveryAgentIdentity::for_seller(&"aa".repeat(32));
        let err = init_contribution_workdir(
            &root,
            &identity,
            "ext::sh -c evil",
            "main",
            &"a".repeat(40),
            "maxplayer/contribution/job",
            None,
        )
        .expect_err("ext base must be refused by the transport allowlist");
        assert!(matches!(err, SellerGitError::Transport(_)), "got {err}");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn checkout_base_branch_from_oid_creates_fork_tip() {
        let root = temp("checkout-base");
        let _ = fs::remove_dir_all(&root);
        init_repo(&root);
        let base_oid = {
            let out = Command::new("git")
                .args(["rev-parse", "HEAD"])
                .current_dir(&root)
                .output()
                .unwrap();
            String::from_utf8(out.stdout).unwrap().trim().to_owned()
        };

        checkout_base_branch(&root, "maxplayer/contribution/job", &base_oid)
            .expect("checkout of a valid base_oid onto the fork branch must succeed");

        let branch = Command::new("git")
            .args(["symbolic-ref", "--short", "HEAD"])
            .current_dir(&root)
            .output()
            .unwrap();
        assert_eq!(
            String::from_utf8(branch.stdout).unwrap().trim(),
            "maxplayer/contribution/job"
        );
        let head = Command::new("git")
            .args(["rev-parse", "HEAD"])
            .current_dir(&root)
            .output()
            .unwrap();
        assert_eq!(String::from_utf8(head.stdout).unwrap().trim(), base_oid);
        let _ = fs::remove_dir_all(&root);
    }

    /// A checkout-base failure names the failing step and carries libgit2's class/code/message, so
    /// a field `seller git checkout-base failed` is diagnosable from the operator log alone. The
    /// rendered prefix (`seller git checkout-base failed`) is unchanged for anyone grepping it.
    /// RED ON REVERT: map these steps back to `CommandFailed("checkout-base")` and both cases fail.
    #[test]
    fn checkout_base_failure_names_step_and_libgit2_error() {
        let root = temp("checkout-base-detail");
        let _ = fs::remove_dir_all(&root);
        init_repo(&root);

        // A well-formed oid the repository does not hold: the find_commit step.
        let missing = "a".repeat(40);
        let err = checkout_base_branch(&root, "maxplayer/contribution/job", &missing)
            .expect_err("a base commit absent from the repo must fail");
        let SellerGitError::CommandFailedDetail { op, detail } = &err else {
            panic!("expected CommandFailedDetail, got {err:?}");
        };
        assert_eq!(*op, "checkout-base");
        assert!(detail.starts_with("find_commit: Odb/NotFound: "), "detail: {detail}");
        assert!(detail.contains(&missing), "libgit2 message must be carried: {detail}");
        assert!(
            err.to_string().starts_with("seller git checkout-base failed: find_commit: "),
            "display: {err}"
        );

        // Not an oid at all: the parse step, with libgit2's own message.
        let err = checkout_base_branch(&root, "maxplayer/contribution/job", "not-an-oid")
            .expect_err("a malformed base oid must fail");
        let SellerGitError::CommandFailedDetail { op, detail } = &err else {
            panic!("expected CommandFailedDetail, got {err:?}");
        };
        assert_eq!(*op, "checkout-base");
        assert!(detail.starts_with("parse_oid: Invalid/"), "detail: {detail}");
        assert!(detail.len() > "parse_oid: Invalid/GenericError: ".len(), "detail: {detail}");
        let _ = fs::remove_dir_all(&root);
    }

    /// The private-input import keeps each fixed reason as the prefix and appends libgit2's error.
    #[cfg(feature = "wallet")]
    #[test]
    fn verified_input_failure_keeps_reason_and_adds_libgit2_error() {
        let root = temp("input-detail");
        let _ = fs::remove_dir_all(&root);
        let identity = DeliveryAgentIdentity::for_seller(&"aa".repeat(32));
        let err = init_verified_input_workdir(
            &root.join("work"),
            &identity,
            &root.join("no-such-cache"),
            &"a".repeat(40),
            "refs/heads/delivery/x",
        )
        .expect_err("a missing input cache must fail");
        let SellerGitError::Io(message) = &err else {
            panic!("expected Io, got {err:?}");
        };
        assert!(
            message.starts_with("input cache unavailable: open_bare: "),
            "message: {message}"
        );
        assert!(message.contains("no-such-cache"), "libgit2 message must be carried: {message}");
        let _ = fs::remove_dir_all(&root);
    }

    /// The answer must be the one the snapshot's own gate gives: the seller's files are no work.
    #[test]
    fn a_tree_is_deliverable_once_the_agent_added_to_it() {
        let root = tempfile::tempdir().expect("tempdir");
        let workdir = root.path().join("work");
        std::fs::create_dir(&workdir).expect("workdir");
        let identity = DeliveryAgentIdentity::for_seller(&"e".repeat(64));
        init_empty_delivery_workdir(&workdir, &identity).expect("init");
        let deliverable = |base: Option<&str>| has_deliverable_tree(&workdir, base).expect("tree");

        assert!(!deliverable(None));
        for name in RUNTIME_ARTIFACT_EXCLUSIONS {
            std::fs::write(workdir.join(name), "seller").expect("runtime file");
        }
        assert!(!deliverable(None));

        std::fs::write(workdir.join("input.txt"), "from the buyer").expect("input");
        assert!(deliverable(None));
        let base = snapshot_delivery(&workdir, &identity, None, "work", "m", &"a".repeat(64))
            .expect("base");
        assert!(!deliverable(Some(&base)));
        std::fs::write(workdir.join("input.txt"), "edited").expect("edit");
        assert!(deliverable(Some(&base)));
    }
}

/// Snapshot delivery: the daemon authors ONE commit from the final workdir tree, whatever git
/// state the agent left. Setup uses system `git` (fixtures only); every assertion reads the
/// delivered objects through git2. `snapshot_without_system_git` proves the delivery path itself
/// has no shell-out.
#[cfg(test)]
mod snapshot_tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::path::Path;
    use std::process::Command;
    use std::sync::atomic::{AtomicU64, Ordering};

    static SEQ: AtomicU64 = AtomicU64::new(0);

    /// A fixed job hash for the snapshot fixtures — every §19 delivery now carries a job-bound
    /// sentinel, so the tests supply one. The two shims below shadow the real entry points (a local
    /// item shadows the `use super::*` glob) so the existing call sites keep their signatures while
    /// every delivery gets a sentinel seeded from this hash.
    const TEST_JOB_HASH: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    fn snapshot_delivery(
        workdir: &Path,
        identity: &DeliveryAgentIdentity,
        base_oid: Option<&str>,
        branch: &str,
        message: &str,
    ) -> Result<String, SellerGitError> {
        super::snapshot_delivery(workdir, identity, base_oid, branch, message, TEST_JOB_HASH)
    }

    fn snapshot_delivery_at(
        workdir: &Path,
        identity: &DeliveryAgentIdentity,
        base_oid: Option<&str>,
        branch: &str,
        message: &str,
        author_date_unix: i64,
    ) -> Result<String, SellerGitError> {
        super::snapshot_delivery_at(
            workdir,
            identity,
            base_oid,
            branch,
            message,
            author_date_unix,
            TEST_JOB_HASH,
        )
    }

    fn workdir(label: &str) -> PathBuf {
        let id = SEQ.fetch_add(1, Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!(
            "maxplayer-snapshot-{label}-{}-{id}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("mkdir workdir");
        dir
    }

    fn identity() -> DeliveryAgentIdentity {
        DeliveryAgentIdentity::for_seller(&"ab".repeat(32))
    }

    fn git<const N: usize>(dir: &Path, args: [&str; N]) {
        run_env(dir, args, None);
    }

    fn run_env<const N: usize>(dir: &Path, args: [&str; N], who: Option<(&str, &str)>) {
        let mut cmd = Command::new("git");
        cmd.args(args).current_dir(dir);
        if let Some((name, email)) = who {
            cmd.env("GIT_AUTHOR_NAME", name)
                .env("GIT_AUTHOR_EMAIL", email)
                .env("GIT_COMMITTER_NAME", name)
                .env("GIT_COMMITTER_EMAIL", email);
        }
        let out = cmd.output().expect("run git");
        assert!(
            out.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    /// A repo with one base commit (foreign upstream identity), checked out on `branch`. Returns base oid.
    fn init_with_base(dir: &Path, branch: &str) -> String {
        git(dir, ["init", "--initial-branch=main"]);
        fs::write(dir.join("README.md"), "base\n").expect("write base");
        git(dir, ["add", "-A"]);
        run_env(
            dir,
            ["commit", "-m", "base"],
            Some(("Upstream", "upstream@example.invalid")),
        );
        let base = head(dir);
        git(dir, ["checkout", "-B", branch, &base]);
        base
    }

    fn head(dir: &Path) -> String {
        let out = Command::new("git")
            .args(["rev-parse", "HEAD"])
            .current_dir(dir)
            .output()
            .expect("rev-parse");
        String::from_utf8(out.stdout).unwrap().trim().to_owned()
    }

    fn write(dir: &Path, path: &str, content: &str) {
        let full = dir.join(path);
        if let Some(parent) = full.parent() {
            fs::create_dir_all(parent).expect("mkdir parent");
        }
        fs::write(&full, content).expect("write file");
    }

    fn tree_paths(dir: &Path, oid: &str) -> Vec<String> {
        let repo = Repository::open(dir).expect("open");
        let tree = repo
            .find_commit(Oid::from_str(oid).unwrap())
            .unwrap()
            .tree()
            .unwrap();
        let mut paths = Vec::new();
        tree.walk(git2::TreeWalkMode::PreOrder, |root, entry| {
            if entry.kind() == Some(git2::ObjectType::Blob) {
                paths.push(format!("{root}{}", entry.name().unwrap_or("")));
            }
            git2::TreeWalkResult::Ok
        })
        .unwrap();
        paths
    }

    fn commit(dir: &Path, oid: &str) -> git2::Commit<'static> {
        // Leak the repo so the returned commit's lifetime is convenient in asserts.
        let repo = Box::leak(Box::new(Repository::open(dir).expect("open")));
        repo.find_commit(Oid::from_str(oid).unwrap())
            .expect("commit")
    }

    // ── Field case: agent edits, never commits — the daemon snapshots the workdir ──────────────
    #[test]
    fn snapshots_uncommitted_workdir_onto_base() {
        let dir = workdir("uncommitted");
        let base = init_with_base(&dir, "maxplayer/job");
        write(&dir, "src/feature.rs", "agent work, never committed\n");
        let id = identity();

        let oid = snapshot_delivery(
            &dir,
            &id,
            Some(&base),
            "maxplayer/job",
            "maxplayer delivery: task",
        )
        .expect("snapshot");

        let c = commit(&dir, &oid);
        assert_eq!(c.parent_count(), 1, "delivery is one commit on top of base");
        assert_eq!(
            c.parent_id(0).unwrap().to_string(),
            base,
            "parented on the pinned base"
        );
        assert_eq!(c.author().email().ok(), Some(id.email.as_str()));
        assert_eq!(c.committer().email().ok(), Some(id.email.as_str()));
        assert!(tree_paths(&dir, &oid).contains(&"src/feature.rs".to_owned()));
        let _ = fs::remove_dir_all(&dir);
    }

    // TOOTH (charter invariant 2) — DELIVERY RE-PUSH DETERMINISM. The delivery commit's authored-at
    // is the journaled date, not wall-clock, so a node that crashed after snapshotting re-creates a
    // byte-identical commit on restart (same oid ⇒ re-push is a no-op, never a divergent second tip).
    //
    // Strong red-on-revert: the assertion pins the committed author/committer time to the value
    // PASSED IN. Reverting `snapshot_delivery_at` to `Signature::now()` stamps the current wall clock
    // (year 2026+) which can never equal the fixed 2023 test date, so the revert turns this red — and
    // the determinism half (two identical workdirs → the same oid) fails too, since two now() reads
    // differ. An empty-home/artifact-side proof is NOT what this checks: it neuters the production
    // signing path and requires the produced commit red.
    #[test]
    fn tooth_delivery_snapshot_uses_journaled_date_and_is_deterministic() {
        const DATE: i64 = 1_700_000_000; // fixed, in the past — never equals the wall clock.

        let dir = workdir("determinism");
        let base = init_with_base(&dir, "maxplayer/job");
        write(&dir, "src/feature.rs", "identical agent output\n");
        let id = identity();
        let oid_a = snapshot_delivery_at(&dir, &id, Some(&base), "maxplayer/job", "msg", DATE)
            .expect("snapshot a");

        // The committed author/committer time IS the journaled date (not now()). This is the
        // load-bearing bite: reverting to `Signature::now()` stamps the wall clock (year 2026+),
        // which can never equal the fixed 2023 test date, so the revert turns this red.
        let c = commit(&dir, &oid_a);
        assert_eq!(
            c.author().when().seconds(),
            DATE,
            "delivery author date must be the journaled value, not wall-clock"
        );
        assert_eq!(c.committer().when().seconds(), DATE);

        // Re-snapshotting the SAME base + tree + identity at the SAME date re-creates the SAME oid —
        // the property that makes a post-crash re-push idempotent (deterministic, so not a divergent
        // second tip). Same base commit on both passes, so the parent is fixed.
        let oid_a2 = snapshot_delivery_at(&dir, &id, Some(&base), "maxplayer/job", "msg", DATE)
            .expect("snapshot a2");
        assert_eq!(
            oid_a, oid_a2,
            "same inputs + journaled date ⇒ identical delivery commit oid"
        );

        // And the date is genuinely folded into the oid: a different date ⇒ a different commit.
        let oid_b = snapshot_delivery_at(&dir, &id, Some(&base), "maxplayer/job", "msg", DATE + 1)
            .expect("snapshot b");
        assert_ne!(
            oid_a, oid_b,
            "a different authored-at must change the delivery oid"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    // ── Agent scratch commits (foreign identity, extra commits) are ignored ────────────────────
    #[test]
    fn ignores_agent_scratch_commits_delivers_single_commit_on_base() {
        let dir = workdir("scratch");
        let base = init_with_base(&dir, "maxplayer/job");
        // Agent makes two scratch commits under a foreign identity.
        write(&dir, "a.rs", "one\n");
        git(&dir, ["add", "-A"]);
        run_env(
            &dir,
            ["commit", "-m", "scratch 1"],
            Some(("Claude", "c@anthropic.invalid")),
        );
        write(&dir, "b.rs", "two\n");
        git(&dir, ["add", "-A"]);
        run_env(
            &dir,
            ["commit", "-m", "scratch 2"],
            Some(("Claude", "c@anthropic.invalid")),
        );
        let id = identity();

        let oid =
            snapshot_delivery(&dir, &id, Some(&base), "maxplayer/job", "msg").expect("snapshot");

        let c = commit(&dir, &oid);
        assert_eq!(
            c.parent_id(0).unwrap().to_string(),
            base,
            "parented on base, not the scratch tip"
        );
        assert_eq!(
            c.author().email().ok(),
            Some(id.email.as_str()),
            "delivery identity, not the agent's"
        );
        // Exactly one commit between base and the delivery tip.
        let repo = Repository::open(&dir).unwrap();
        let mut walk = repo.revwalk().unwrap();
        walk.push(Oid::from_str(&oid).unwrap()).unwrap();
        walk.hide(Oid::from_str(&base).unwrap()).unwrap();
        assert_eq!(walk.count(), 1, "the delivery collapses to a single commit");
        // Both files the agent produced are present.
        let paths = tree_paths(&dir, &oid);
        assert!(paths.contains(&"a.rs".to_owned()) && paths.contains(&"b.rs".to_owned()));
        let _ = fs::remove_dir_all(&dir);
    }

    // ── From-scratch: root commit whose tree is the whole workdir ──────────────────────────────
    #[test]
    fn snapshots_from_scratch_as_root_commit() {
        let dir = workdir("scratch-base");
        let id = identity();
        init_empty_delivery_workdir(&dir, &id).expect("init");
        write(&dir, "out.rs", "work\n");

        let oid = snapshot_delivery(&dir, &id, None, "maxplayer/job", "msg").expect("snapshot");

        let c = commit(&dir, &oid);
        assert_eq!(
            c.parent_count(),
            0,
            "from-scratch delivery is a root commit"
        );
        assert_eq!(c.author().email().ok(), Some(id.email.as_str()));
        assert!(tree_paths(&dir, &oid).contains(&"out.rs".to_owned()));
        let _ = fs::remove_dir_all(&dir);
    }

    /// Read the execution-sentinel manifest blob out of a delivered tree (the well-known path).
    fn sentinel_blob(dir: &Path, oid: &str) -> String {
        let repo = Repository::open(dir).expect("open");
        let tree = repo
            .find_commit(Oid::from_str(oid).unwrap())
            .unwrap()
            .tree()
            .unwrap();
        let entry = tree
            .get_path(Path::new(crate::delivery_sentinel::SENTINEL_FILE))
            .expect("delivered tree must carry the sentinel manifest");
        let blob = repo.find_blob(entry.id()).expect("sentinel blob");
        String::from_utf8(blob.content().to_vec()).expect("sentinel is utf-8")
    }

    // TOOTH (#374 §19) — the delivered tree CARRIES this job's execution sentinel. A genuine
    // from-scratch run is snapshotted; the delivery tree must contain the sentinel manifest whose
    // job-bound token matches THIS job's hash, checked through the SAME shared matcher the buyer uses
    // (one definition, both ends). A DIFFERENT job's hash must NOT match the same tree — the replay
    // resistance the buyer relies on, proven at the seat that authors it.
    //
    // Red-on-revert: neuter the sentinel write in `snapshot_delivery_at` (skip render + add_path) and
    // the delivered tree carries no manifest — `sentinel_blob` panics / the match goes false — so this
    // test goes red. An unconditional write cannot make it pass over a no-execution tree either,
    // because the completion gate refuses that case before any write (see the gate tests below).
    #[test]
    fn delivery_tree_carries_this_jobs_execution_sentinel() {
        let dir = workdir("sentinel");
        let id = identity();
        init_empty_delivery_workdir(&dir, &id).expect("init");
        write(&dir, "out.rs", "real work\n");
        let job_hash = "9".repeat(64);
        let other_job = "7".repeat(64);

        let oid = super::snapshot_delivery(&dir, &id, None, "maxplayer/job", "msg", &job_hash)
            .expect("snapshot");

        let content = sentinel_blob(&dir, &oid);
        assert!(
            crate::delivery_sentinel::content_carries_sentinel(&content, &job_hash, ""),
            "the delivered tree must carry THIS job's sentinel; manifest was: {content:?}"
        );
        assert!(
            !crate::delivery_sentinel::content_carries_sentinel(&content, &other_job, ""),
            "a DIFFERENT job's hash must not match the same tree (replay resistance)"
        );
        let paths = tree_paths(&dir, &oid);
        assert!(
            paths.contains(&crate::delivery_sentinel::SENTINEL_FILE.to_owned()),
            "the sentinel rides at its well-known path in the delivered tree"
        );
        assert!(
            paths.contains(&"out.rs".to_owned()),
            "and the real work rides too"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    /// Parse the `files:` / `bytes:` facts out of a rendered §19 execution manifest.
    fn manifest_files_bytes(manifest: &str) -> (usize, u64) {
        let mut files = None;
        let mut bytes = None;
        for line in manifest.lines() {
            if let Some(v) = line.strip_prefix("files: ") {
                files = Some(v.trim().parse().expect("files: is a number"));
            } else if let Some(v) = line.strip_prefix("bytes: ") {
                bytes = Some(v.trim().parse().expect("bytes: is a number"));
            }
        }
        (
            files.expect("manifest carries a files: line"),
            bytes.expect("manifest carries a bytes: line"),
        )
    }

    /// Count, and total the byte size of, every NON-sentinel blob in a delivered tree — what the
    /// sentinel's own `files`/`bytes` must equal (the sentinel measures the delivered work, itself
    /// excluded). A join over the ACTUAL delivered tree, independent of what the manifest claims.
    fn non_sentinel_blob_stats(dir: &Path, oid: &str) -> (usize, u64) {
        let repo = Repository::open(dir).expect("open");
        let tree = repo
            .find_commit(Oid::from_str(oid).unwrap())
            .unwrap()
            .tree()
            .unwrap();
        let mut files = 0usize;
        let mut bytes = 0u64;
        tree.walk(git2::TreeWalkMode::PreOrder, |root, entry| {
            if entry.kind() == Some(git2::ObjectType::Blob) {
                let path = format!("{root}{}", entry.name().unwrap_or(""));
                if path != crate::delivery_sentinel::SENTINEL_FILE {
                    let blob = repo.find_blob(entry.id()).expect("blob");
                    files += 1;
                    bytes += blob.size() as u64;
                }
            }
            git2::TreeWalkResult::Ok
        })
        .unwrap();
        (files, bytes)
    }

    // TOOTH (#410) — the seller node's own ACP run transcript (`SELLER_RUN_LOG`) must NEVER ride in a
    // delivered tree: it is node bookkeeping (the event log), not the agent's deliverable. A
    // from-scratch workdir carries BOTH a real agent file AND the transcript; the delivery must carry
    // the deliverable (b), drop the transcript (a), and the §19 sentinel's own file/byte facts must
    // describe the POST-exclusion tree (c) — so the sentinel stays honest about what was actually
    // delivered (after the fix, just `answer.txt`), because the exclusion runs before the raw tree the
    // manifest is minted from.
    //
    // Red-on-revert (non-vacuous): neuter the `RUNTIME_ARTIFACT_EXCLUSIONS` un-stage in
    // `snapshot_delivery_at` and the transcript rides into the delivered tree again — assertion (a)
    // trips first. (The count assertions would follow: the sentinel would then count the transcript's
    // bytes too, so the delivered work is no longer exactly the one deliverable.)
    #[test]
    fn delivery_excludes_seller_run_transcript_and_sentinel_counts_only_the_deliverable() {
        let dir = workdir("exclude-runtime");
        let id = identity();
        init_empty_delivery_workdir(&dir, &id).expect("init");

        // A genuine agent deliverable AND the node's own run transcript, side by side in the workdir.
        let answer = "the agent's real answer\n";
        write(&dir, "answer.txt", answer);
        write(
            &dir,
            super::SELLER_RUN_LOG,
            "{\"event\":\"node run transcript — not a deliverable\"}\n",
        );

        let oid = snapshot_delivery(&dir, &id, None, "maxplayer/job", "msg").expect("snapshot");
        let paths = tree_paths(&dir, &oid);

        // (a) the node's run transcript is NOT delivered — the whole point of #410.
        assert!(
            !paths.contains(&super::SELLER_RUN_LOG.to_owned()),
            "the seller run transcript must be excluded from the delivered tree; tree carried: {paths:?}"
        );
        // (b) the real deliverable survives the exclusion.
        assert!(
            paths.contains(&"answer.txt".to_owned()),
            "the agent's deliverable must survive; tree carried: {paths:?}"
        );

        // (c) the §19 sentinel honestly describes the POST-exclusion deliverable: its files/bytes equal
        // the actual count and total size of the delivered non-sentinel blobs (after the fix, exactly
        // `answer.txt`). The transcript on disk is not counted — it was un-staged before the raw tree
        // the manifest is minted from.
        let manifest = sentinel_blob(&dir, &oid);
        let (manifest_files, manifest_bytes) = manifest_files_bytes(&manifest);
        let (actual_files, actual_bytes) = non_sentinel_blob_stats(&dir, &oid);
        assert_eq!(
            manifest_files, actual_files,
            "sentinel `files` must equal the delivered non-sentinel blob count; manifest: {manifest:?}"
        );
        assert_eq!(
            manifest_bytes, actual_bytes,
            "sentinel `bytes` must equal the delivered non-sentinel total size; manifest: {manifest:?}"
        );
        // And concretely: exactly the one deliverable at its exact byte size (the transcript is gone).
        assert_eq!(actual_files, 1, "only answer.txt should be delivered");
        assert_eq!(
            actual_bytes,
            answer.len() as u64,
            "at answer.txt's exact byte size"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    // ── Completion gate: nothing to deliver refuses cleanly (both floors) ──────────────────────
    #[test]
    fn nothing_to_deliver_contribution_refuses() {
        let dir = workdir("empty-contrib");
        let base = init_with_base(&dir, "maxplayer/job");
        let id = identity();
        // Workdir untouched — identical to base.
        let err = snapshot_delivery(&dir, &id, Some(&base), "maxplayer/job", "msg")
            .expect_err("must refuse");
        assert!(
            matches!(err, SellerGitError::NoExecutionObserved(_)),
            "a nothing-to-deliver contribution is a no-execution refusal (maps to no_sentinel), got: {err}"
        );
        assert!(err.to_string().contains("identical to base"), "got: {err}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn nothing_to_deliver_from_scratch_refuses() {
        let dir = workdir("empty-scratch");
        let id = identity();
        init_empty_delivery_workdir(&dir, &id).expect("init");
        let err =
            snapshot_delivery(&dir, &id, None, "maxplayer/job", "msg").expect_err("must refuse");
        assert!(
            matches!(err, SellerGitError::NoExecutionObserved(_)),
            "an empty from-scratch tree is a no-execution refusal (maps to no_sentinel), got: {err}"
        );
        assert!(err.to_string().contains("empty tree"), "got: {err}");
        let _ = fs::remove_dir_all(&dir);
    }

    // ── .gitignore'd files are never delivered ─────────────────────────────────────────────────
    #[test]
    fn snapshot_excludes_gitignored_files() {
        let dir = workdir("ignore");
        let base = init_with_base(&dir, "maxplayer/job");
        write(&dir, ".gitignore", "secret.txt\n");
        write(&dir, "secret.txt", "do not deliver\n");
        write(&dir, "real.rs", "delivered\n");
        let id = identity();

        let oid =
            snapshot_delivery(&dir, &id, Some(&base), "maxplayer/job", "msg").expect("snapshot");

        let paths = tree_paths(&dir, &oid);
        assert!(paths.contains(&"real.rs".to_owned()));
        assert!(
            !paths.contains(&"secret.txt".to_owned()),
            "ignored file must not be delivered"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    // ── `.git` internals are never delivered ───────────────────────────────────────────────────
    #[test]
    fn snapshot_never_includes_git_internals() {
        let dir = workdir("gitinternals");
        let base = init_with_base(&dir, "maxplayer/job");
        write(&dir, "work.rs", "work\n");
        let id = identity();

        let oid =
            snapshot_delivery(&dir, &id, Some(&base), "maxplayer/job", "msg").expect("snapshot");

        for path in tree_paths(&dir, &oid) {
            assert!(
                !path.starts_with(".git/") && path != ".git",
                "git internals leaked: {path}"
            );
        }
        let _ = fs::remove_dir_all(&dir);
    }

    // ── Host commit.gpgsign is ignored — libgit2 never signs ───────────────────────────────────
    #[test]
    fn snapshot_commit_is_never_signed() {
        let dir = workdir("gpgsign");
        let base = init_with_base(&dir, "maxplayer/job");
        git(&dir, ["config", "commit.gpgsign", "true"]);
        git(&dir, ["config", "user.signingkey", "DEADBEEF"]);
        write(&dir, "work.rs", "work\n");
        let id = identity();

        let oid =
            snapshot_delivery(&dir, &id, Some(&base), "maxplayer/job", "msg").expect("snapshot");

        assert!(
            !commit(&dir, &oid).raw_header().unwrap().contains("gpgsig"),
            "delivery commit must carry no signature"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    // ── A blocking pre-commit hook cannot stop the snapshot ────────────────────────────────────
    #[test]
    fn snapshot_bypasses_base_repo_hooks() {
        let dir = workdir("hooks");
        let base = init_with_base(&dir, "maxplayer/job");
        let hook = dir.join(".git/hooks/pre-commit");
        fs::write(&hook, "#!/bin/sh\nexit 1\n").expect("write hook");
        fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).expect("chmod hook");
        write(&dir, "work.rs", "work\n");
        let id = identity();

        snapshot_delivery(&dir, &id, Some(&base), "maxplayer/job", "msg")
            .expect("libgit2 runs no hooks, so a failing pre-commit cannot block delivery");
        let _ = fs::remove_dir_all(&dir);
    }

    // ── Executable bit is preserved ────────────────────────────────────────────────────────────
    #[test]
    fn snapshot_preserves_executable_bit() {
        let dir = workdir("execbit");
        let base = init_with_base(&dir, "maxplayer/job");
        let script = dir.join("run.sh");
        fs::write(&script, "#!/bin/sh\necho hi\n").expect("write script");
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).expect("chmod");
        let id = identity();

        let oid =
            snapshot_delivery(&dir, &id, Some(&base), "maxplayer/job", "msg").expect("snapshot");

        let repo = Repository::open(&dir).unwrap();
        let entry = repo
            .find_commit(Oid::from_str(&oid).unwrap())
            .unwrap()
            .tree()
            .unwrap()
            .get_path(Path::new("run.sh"))
            .unwrap();
        assert_eq!(
            entry.filemode(),
            0o100755,
            "executable bit must be preserved"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    // ── Deletions are honored: a file removed from the workdir is absent from the delivery ─────
    #[test]
    fn snapshot_reflects_deletions() {
        let dir = workdir("delete");
        let base = init_with_base(&dir, "maxplayer/job");
        // README.md exists in base; the agent deletes it and adds a replacement.
        fs::remove_file(dir.join("README.md")).expect("rm");
        write(&dir, "new.rs", "replacement\n");
        let id = identity();

        let oid =
            snapshot_delivery(&dir, &id, Some(&base), "maxplayer/job", "msg").expect("snapshot");

        let paths = tree_paths(&dir, &oid);
        assert!(
            !paths.contains(&"README.md".to_owned()),
            "deleted file must not be delivered"
        );
        assert!(paths.contains(&"new.rs".to_owned()));
        let _ = fs::remove_dir_all(&dir);
    }

    /// PATH-stripped proof: build the base with git2 ONLY and snapshot — no `Command`. Run with
    /// `git` absent from PATH to prove the delivery path has no hidden shell-out.
    #[test]
    fn snapshot_without_system_git() {
        use git2::{Repository, Signature};
        let dir = workdir("nogit");
        let repo = Repository::init(&dir).expect("git2 init");
        // Base commit via git2.
        fs::write(dir.join("README.md"), "base\n").expect("write");
        let mut index = repo.index().expect("index");
        index.add_path(Path::new("README.md")).expect("add");
        index.write().expect("index write");
        let tree = repo
            .find_tree(index.write_tree().expect("wt"))
            .expect("tree");
        let sig = Signature::now("Upstream", "u@u.invalid").expect("sig");
        let base = repo
            .commit(Some("HEAD"), &sig, &sig, "base", &tree, &[])
            .expect("git2 commit")
            .to_string();
        // Agent edit, uncommitted. (snapshot_delivery opens its own repo handle.)
        fs::write(dir.join("feature.rs"), "work\n").expect("write");
        let id = identity();

        let oid = snapshot_delivery(&dir, &id, Some(&base), "maxplayer/job", "msg")
            .expect("git2-only snapshot");

        assert_eq!(commit(&dir, &oid).parent_id(0).unwrap().to_string(), base);
        let _ = fs::remove_dir_all(&dir);
    }

    // ── End-to-end: snapshot → push the delivery branch to a bare remote ───────────────────────
    #[test]
    fn deliver_after_snapshot_pushes_branch() {
        let dir = workdir("e2e");
        let base = init_with_base(&dir, "maxplayer/job");
        // Agent left scratch commits AND uncommitted edits — the daemon ignores all of it.
        write(&dir, "feature.rs", "impl\n");
        git(&dir, ["add", "-A"]);
        run_env(
            &dir,
            ["commit", "-m", "scratch"],
            Some(("Claude", "c@anthropic.invalid")),
        );
        write(&dir, "extra.rs", "more, uncommitted\n");
        let id = identity();

        let oid =
            snapshot_delivery(&dir, &id, Some(&base), "maxplayer/job", "msg").expect("snapshot");

        let remote = workdir("e2e-remote.git");
        git(&remote, ["init", "--bare", "--initial-branch=main"]);
        git(&dir, ["remote", "add", "origin", remote.to_str().unwrap()]);
        git(&dir, ["push", "origin", "maxplayer/job"]);
        let out = Command::new("git")
            .args(["rev-parse", "refs/heads/maxplayer/job"])
            .current_dir(&remote)
            .output()
            .unwrap();
        assert_eq!(String::from_utf8(out.stdout).unwrap().trim(), oid);
        let paths = tree_paths(&dir, &oid);
        assert!(paths.contains(&"feature.rs".to_owned()) && paths.contains(&"extra.rs".to_owned()));

        let _ = fs::remove_dir_all(&dir);
        let _ = fs::remove_dir_all(&remote);
    }
}


/// Import only bounded objects from a pre-claim-verified local cache. This is not
/// a remote locator path: no git config, hooks, credentials or alternate ODBs are
/// copied into the execution workdir.
#[cfg(feature = "wallet")]
pub fn init_verified_input_workdir(workdir: &Path, identity: &DeliveryAgentIdentity,
    cache: &Path, base_oid: &str, branch: &str) -> Result<(), SellerGitError> {
    // Each fixed reason is kept as the prefix and libgit2's error is appended (operator log only;
    // see [`SellerGitError::CommandFailedDetail`]).
    let io = |reason: &str, step: &str, error: git2::Error| {
        SellerGitError::Io(format!("{reason}: {}", git2_step(step, &error)))
    };
    let source = Repository::open_bare(cache).map_err(|e| io("input cache unavailable", "open_bare", e))?;
    crate::private_content::repositories::check_objects(&source)
        .map_err(|e| SellerGitError::Io(e.to_string()))?;
    let target = init_repo_with_identity(workdir, identity)?;
    let source_odb = source.odb().map_err(|e| io("input object store unavailable", "source_odb", e))?;
    let target_odb = target.odb().map_err(|e| io("execution object store unavailable", "target_odb", e))?;
    let mut ids = Vec::new();
    source_odb.foreach(|id| { ids.push(*id); true }).map_err(|e| io("input objects unavailable", "odb_foreach", e))?;
    for id in ids {
        let object = source_odb.read(id).map_err(|e| io("input object unavailable", "odb_read", e))?;
        let copied = target_odb.write(object.kind(), object.data()).map_err(|e| io("input object import failed", "odb_write", e))?;
        if copied != id { return Err(SellerGitError::Io("input object identity changed".into())); }
    }
    checkout_base_branch(workdir, branch, base_oid)
}
