pub mod agent_presets;
pub mod announce;
#[cfg(all(feature = "wallet", feature = "gateway"))]
pub mod authorize_pay;
pub mod budget;
// Unconditional on purpose: a build that emits or reads a filterable field must be able to name the
// token set that field is bound to, so the vocabulary cannot sit behind a feature. The one item that
// needs an executor — `probe_capabilities`, which takes a `wallet`-gated `SandboxPolicy` — carries
// the gate itself rather than dragging the whole module behind it.
pub mod capability;
pub mod checks;
pub mod swarm;
/// Minutes per swarm per UTC day: the Rust port of the board's `model.mjs` (§7.4).
#[cfg(feature = "gateway")]
pub mod swarm_minutes;
/// Swarm events on the home's relay: EOSE-checked reads and acknowledged writes.
#[cfg(feature = "wallet")]
pub mod swarm_relay;
#[cfg(feature = "wallet")]
pub mod collect;
#[cfg(feature = "wallet")]
pub mod delivery_read;
#[cfg(all(feature = "wallet", feature = "gateway"))]
pub mod job_lifecycle;
#[cfg(all(feature = "wallet", feature = "gateway"))]
pub mod profile;
pub mod contribution;
#[cfg(all(feature = "wallet", feature = "gateway"))]
pub mod crossmint;
#[cfg(all(feature = "wallet", feature = "gateway"))]
pub mod crossmint_hop;
pub mod delivery;
pub mod delivery_sentinel;
pub mod delivery_turn;
#[cfg(feature = "git-delivery")]
pub mod delivery_git;
#[cfg(feature = "git-delivery")]
pub mod delivery_executor;
#[cfg(feature = "git-delivery")]
pub mod git_transport;
#[cfg(feature = "git-delivery")]
pub mod delivery_orchestrator;
#[cfg(feature = "git-delivery")]
mod store_maint;
#[cfg(feature = "git-delivery")]
pub(crate) mod store_seed;
#[cfg(feature = "wallet")]
pub mod buzz;
#[cfg(feature = "wallet")]
pub mod doctor;
pub mod delivery_transport;
pub mod driver;
pub mod durable;
pub mod engine;
pub mod env_provision;
pub mod error_chain;
pub mod episode;
pub mod event;
/// Paying the accrued platform fee: the ONE remit path in the product, behind an effects trait so
/// the decision logic is tested without a network or a mint. Three callers — the seller node's
/// collect path (automatic, best-effort), the seller node's retry tick (automatic, backed off), and
/// `maxplayer seller fees remit` (inspection and recovery).
#[cfg(feature = "wallet")]
pub mod fee_remit;
pub mod format;
pub mod gateway;
pub mod heartbeat;
pub mod home;
pub mod kinds;
pub mod mint_wire;
/// LNURL-pay (LUD-06/LUD-16) resolution of a Lightning address to a bolt11 invoice, fail-closed.
/// Used by [`fee_remit`] only; `wallet`-gated because it rides the `reqwest` client.
#[cfg(feature = "wallet")]
pub mod lnurl_pay;
pub mod log;
// Ungated on purpose: the CLI's MCP tool table reads the long-poll cap from here on a build with
// no `wallet` feature, where `job_lifecycle` is compiled out.
pub mod long_poll;
pub mod oplog;
#[cfg(feature = "wallet")]
pub mod buyer_fund;
/// The buyer wallet shared with `maxplayer-trade` on the same home: selection lock, shared open.
#[cfg(feature = "wallet")]
pub mod shared_wallet;
/// Persistent per-home buyer daemon (exclusive lock, unix-socket RPC, wallet/identity
/// behind serialized actors, durable state DB). See [`buyer`].
// NOTE: the wallet/buyer feature-flag structure is under review in issue #133 —
// do not restructure the flags here (that is #133's job).
#[cfg(feature = "wallet")]
pub mod buyer;
#[cfg(feature = "wallet")]
pub mod wallet_ops;
/// `maxplayer wallet pending`: sent tokens still PENDING_SPENT here, with their mint state (#1486).
#[cfg(feature = "wallet")]
pub mod wallet_pending;
#[cfg(feature = "wallet")]
pub mod payment;
pub mod payment_send;
#[cfg(feature = "wallet")]
pub mod payment_wallet;
/// Keyset reads over cdk's metadata cache; a failed refresh stays an error.
#[cfg(feature = "wallet")]
pub mod cdk_keysets;
/// cdk saga recovery over a database view without the sagas maxplayer keeps.
#[cfg(feature = "wallet")]
mod saga_recovery_view;
/// The HTTP client for `https://` mints.
#[cfg(feature = "wallet")]
pub mod mint_http;
#[cfg(feature = "wallet")]
pub mod nostr_mint;
/// Seller-side platform fee: the product-set rate in basis points, the fee arithmetic, and the
/// product-set payout address. Ungated so the arithmetic builds and tests everywhere; accrued and
/// journaled at collect, remitted by [`fee_remit`] — automatically after each collect, or by
/// `maxplayer seller fees remit --confirm`.
pub mod platform_fee;
pub mod receipt;
/// Client for the email registration service (`maxplayer account link|status|marketing`, email
/// signup spec v2.12 §3–4). `wallet`: it signs NIP-98 with the home key and rides `reqwest`.
#[cfg(feature = "wallet")]
pub mod registration;
/// Client for the relay's outgoing-webhook registration (`maxplayer webhook …`, the `webhook_*`
/// MCP tools; docs/specs/outgoing-webhooks.md §5). `wallet`: NIP-98 with the home key over `reqwest`.
#[cfg(feature = "wallet")]
pub mod webhook;
/// The plain "run `maxplayer account link`" hint for relay refusals caused by the registration
/// gate (spec §6). Ungated: the mint server and the sidecars build without `wallet`.
pub mod relay_refusal;
pub mod review;
#[cfg(feature = "wallet")]
pub mod reviewer;
/// Team attachments: the relay-mirroring classifier, `imeta` rules and strict Blossom auth shared
/// by `maxplayer team` and the reviewer (docs/specs/team-attachment-send-fetch.md).
#[cfg(feature = "gateway")]
pub mod team_attachments;
/// Shared NIP-42 relay-auth handshake, neutral to any single consumer (seller receive + buyer
/// receipt-publish both use it).
#[cfg(feature = "gateway")]
pub mod relay_auth;
/// Relay websockets through the HTTP proxy variables (HTTP CONNECT), for every relay client.
#[cfg(feature = "gateway")]
pub mod relay_transport;
/// The relay's advertised scoped-token policy (NIP-11), and the boot verdict for `[sandbox]
/// container_delivery_token = "long-lived"`.
///
/// UNGATED on purpose, like [`sandbox_net`] below: the decision "may this seat mint a long-lived
/// push token" is a safety verdict, so it is compiled and tested on every feature set. Only the one
/// HTTP GET inside it needs `git-delivery`, which is the feature that carries `reqwest`.
pub mod relay_info;
pub mod relay_maintenance;
pub mod runtime_guard;
/// The resolver a contained job can actually reach, and the `/etc/resolv.conf` that names it.
/// Ungated for the same reason as [`sandbox_net`] below: under gVisor a job that cannot resolve
/// cannot deliver, so where its lookups go is policy, and it is compiled and tested on every build.
pub mod sandbox_dns;
/// The live DNS runtime gate: `#[ignore]`d tests that ask a real kernel whether a contained job can
/// resolve through the file its launch wrote. HARNESS ONLY — no product behaviour lives here, and it
/// compiles only under `cfg(test)` with the feature combination `prepare_launch` needs.
#[cfg(all(test, feature = "acp", feature = "wallet"))]
mod sandbox_dns_live;
/// The live egress ATTRIBUTION gate: `#[ignore]`d numeric-IP probes that ask whether a contained
/// gVisor payload reaches denied destinations, so the same file can be run against the DNS patch and
/// against its base to tell a regression from a preexisting condition. HARNESS ONLY.
#[cfg(all(test, feature = "acp", feature = "wallet"))]
mod sandbox_egress_live;
/// Offline validation of a *saved* live containment matrix: the record a live run writes down, and
/// the checks that say whether it actually covers every required case.
///
/// The live gates in `tests/sandbox_netns_live.rs` are `#[ignore]`d, so an ordinary `cargo test`
/// reports them as ignored and proves nothing about containment. This module is what the offline
/// acceptance entrypoint runs instead: it fails on a missing, duplicated, unknown or unscored case,
/// and on a record that does not name the commit, artifact and host it came from. Ungated for the
/// same reason as the policy modules below — a gate that can be compiled out is not a gate.
pub mod sandbox_evidence;
/// The same policy, on the interface the packets actually leave by.
///
/// `sandbox_net`'s rules live on the host kernel's `OUTPUT` chain, which a gVisor payload never
/// traverses: it runs its own netstack and hands finished packets to the namespace's veth. This
/// module translates the very same rendered policy into `tc`/`flower` filters on that veth, so the
/// containment stops depending on which runtime the job was launched under. Ungated for the same
/// reason as the renderer it derives from.
pub mod sandbox_iface;
/// Host-side network containment for a docker job (#797): which destinations a job may reach, and
/// the `iptables` rules that enforce it on the two chains container traffic actually splits across.
///
/// Deliberately UNGATED, unlike [`seller_exec`] and [`credential_proxy`] which it serves. Those are
/// `wallet`-only, so a default-features test run cannot execute a line of them — the policy is the
/// part that decides what a stranger's job can reach, and it is compiled and tested on every build
/// rather than only on the money-path one.
pub mod sandbox_net;
/// Putting `sandbox_net`'s policy in force: the holder container that owns the job's network
/// namespace, and the sidecar that installs the rules into it before the job exists. Unconditional
/// for the same reason as the renderer above — the argv that grants `NET_ADMIN` and the one that
/// contains the job are decided here, so they are compiled and tested on every build.
pub mod sandbox_netns;
/// Test-only: write stand-in executables without this process ever holding them open for writing
/// (a sibling test's fork would otherwise make the exec fail with ETXTBSY).
#[cfg(all(test, unix))]
mod test_exec;
/// Test-only: a `LocalRelay` that is listening, retried on the dependency's check-then-bind
/// port race (#363).
#[cfg(test)]
mod test_relay;
pub mod seller;
/// The hook runner: a seller's own agent behind a blocking command (docs/specs/hook-agents.md §5).
/// Seller-node only (`wallet`, which carries `libc` for the non-blocking pipes and `waitid`).
#[cfg(feature = "wallet")]
pub mod hook;
// Session (multi-turn) jobs: wire shapes and pure rules. Inert unless `[sessions] enabled`.
pub mod session;
/// The seller's harness registry: the agent harnesses one node enables, what it advertises for
/// them, and which one a given job dispatches to.
pub mod seller_agents;
/// Agent-run + delivery-shaping helpers for the seller node: run the awarded agent, compose its
/// delivery prompt, derive the delivery kind, and shape the public exec-metadata block. Kept in its
/// own module (with a neutral error) so the run loop stays focused on the relay surface.
#[cfg(feature = "wallet")]
pub mod seller_exec;
/// The Holder route's daemon side: one supervised holder container per seat, and a per-job socket
/// attached and detached around each job. `wallet`, like `seller_exec`, its only caller.
#[cfg(feature = "wallet")]
pub mod held_tool;
/// Host-side credential-containment proxy (#647): the real model credential never enters a
/// docker-mode job's container. A per-job placeholder is forwarded in its place and substituted for
/// the real value at egress, only for an allowlisted upstream. Gated to `wallet` like its sole caller
/// [`seller_exec`].
///
/// ⚠ **Two feature sets skip code here, in opposite directions, and both print `Finished`.**
/// `--features acp` alone compiles neither this module nor [`seller_exec`], because the gate is
/// `wallet`, so a syntax error in either stays invisible behind a green build. `--features wallet`
/// alone compiles both files but skips every `acp`-gated item inside them — the containment launch
/// path and the tests that exercise it — and it is a real CI row, not a hypothetical: the money-path
/// job runs `wallet` without `acp`. A test that calls an `acp`-gated helper therefore needs
/// `#[cfg(feature = "acp")]` of its own; without it that row fails to compile while every set you
/// are likely to build by hand stays green.
///
/// An exit status has no access to "did my code compile" — the **test count** does: this crate
/// reports ~327 tests under `acp` and ~1062 under `wallet`. Containment lives at the intersection, so
/// build `--features acp,gateway,git-delivery,wallet` (CI's feature-union row) and check the
/// denominator, not the status. A test filter that matches 0 tests is a question, never "no tests for
/// that yet".
#[cfg(feature = "wallet")]
pub mod credential_proxy;
/// Host-only ChatGPT session parsing for the Docker Codex credential proxy.
#[cfg(feature = "wallet")]
pub mod codex_subscription;
/// Which of a node's resolved harnesses are serving right now: the live availability layer over the
/// boot registry, so a harness that cannot deliver stops being advertised and stops attracting awards.
pub mod seller_roster;
/// Persistent per-home seller node (exclusive lock, receiving wallet + identity behind serialized
/// actors, durable lifecycle store with a nostr event outbox, single relay ingester).
/// The durable substrate the live seller loop moves onto; mirrors the buyer daemon's shape. The
/// wallet/node feature-flag structure is under review in issue #133 — do not restructure the flags
/// here (that is #133's job).
#[cfg(feature = "wallet")]
pub mod seller_node;
/// Automatic error reports from the seller daemon: triggers and their queue (report spec §12).
#[cfg(feature = "wallet")]
pub mod auto_report;
pub mod seller_memory;
pub mod telemetry;
#[cfg(feature = "git-delivery")]
pub mod seller_git;
#[cfg(feature = "wallet")]
pub mod wallet;

pub use event::{Envelope, Event};
pub use log::{EventLog, LogError, ReadError, Replay};

pub fn version() -> &'static str {
    env!("CARGO_PKG_VERSION")
}

#[cfg(feature = "gateway")]
pub mod private_content;
