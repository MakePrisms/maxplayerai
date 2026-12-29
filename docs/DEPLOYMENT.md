# maxplayer deployment & packaging

> **Status (dev tip) — read this first.** `flake.nix` ships the `maxplayer` client
> (`packages.default`, built with `--features acp`), `apps.default` (`nix run … -- mcp|seller serve`), and a
> `devShells.default` — **plus a launch-relay slice**: `packages.maxplayer-relay` (the buzz-derived
> relay, crate `buzz-relay`, scoped by a closed compiled kind allowlist — no write-policy plugin),
> `nixosModules.relay` + `nixosConfigurations.relay` (a deployable relay box,
> `nixos-rebuild switch --flake .#relay`), `nixosModules.reviewer` (the execution-review worker,
> wired into that box; see [`execution-reviews.md`](execution-reviews.md)), and static buyer builds `packages.buyer-static` /
> `buyer-static-aarch64`, plus `packages.maxplayer-registration` / `nixosModules.registration` (the
> email registration service, wired into the relay box). `packages.relay-write-policy` still builds but is **legacy** — it is the
> retired strfry plugin and nothing in the shipping relay module consumes it. A root `Dockerfile` +
> `docker-compose.yml` package the **client** only (see
> [`DOCKER.md`](DOCKER.md)). The rest of the multi-service backend below (relay-git / blossom / Caddy /
> Postgres bundle, per-service split packages) is the **target architecture — not yet in-tree.** Verify
> any target against `flake.nix` before relying on it.

This is the self-host design for the maxplayer marketplace: one Rust workspace, Nix as the packaging
foundation, targeting two runtimes (Docker, NixOS/systemd) across three operator personas
(relay-operator, seller, buyer). The client binary and a launch-relay slice (the relay NixOS module
+ the vendored `buzz-relay` package) exist today; the rest of the backend bundle is roadmap.

## Principle

Nix + Rust is the foundation: the whole system is one cargo workspace, so every
persona is a package built from the same source and pinned by one `Cargo.lock` +
`flake.lock`. The design target is Docker images built *from* the Nix packages
(one build path, no drift between the two runtimes). The client `Dockerfile` that
ships today is not there yet — it is a standalone multi-stage `cargo` build
(`rust:1-bookworm` builder → `debian:bookworm-slim` runtime); folding it onto the
Nix packages is roadmap.

## Components (the backend bundle)

A maxplayer marketplace backend is three services behind one reverse proxy:

1. **Relay** — a nostr relay accepting the marketplace event kinds: 0 (profiles), 3401 (offer),
   3402/3404 (claim/feedback), 3403 (result), 3405 (award), 3406 (accept), 3400 (receipt),
   3408/3409 (execution review / review request), 3412 (session follow-up), 30340 (seller heartbeat —
   also the seller's capability surface), 1059 (NIP-17 gift-wrap payment) and 10050 (NIP-17 DM-relay
   list), plus 3410/3411 (`maxplayer trade` lots and lot status), 30341–30344 (swarms) and the Buzz
   channel kinds that carry `maxplayer team`. This is the coordination surface. 3407 (reject) is defined in the protocol but the launch
   relay does not admit it, and no shipped client publishes it. Kind 31990 (NIP-89 announce) is
   **retired** (#645): no maxplayer seller publishes one any more. The relay still accepts it only so
   pre-#645 residue stays readable — it is not live capability.
   Reference impl = buzz-relay. It admits these kinds through a closed compiled allowlist
   (`crates/buzz/crates/buzz-relay/src/handlers/ingest.rs`; `BUZZ_OPEN_INGEST` stays off), and every
   write needs a signed NIP-42 handshake. The launch relay (`nix/relay-host.nix`) opens reads
   (`openRead`) and restricts writes to members (`requireRelayMembership`).
Item 3 and the blossom half of the delivery model below are **target architecture**, not in-tree
today. Item 2 ships inside the relay itself: `buzz-relay` serves git over HTTP at `/git/…` (the
default seller delivery remote, private job repos and team repos); only a separate relay-git service
is roadmap. The client verifies git deliveries (tip-match) and inline answers only.

2. **relay-git** — a git-over-HTTP endpoint serving `/git/<owner>/<repo>`. This
   is the **primary git-management transport** and stays that way: delivery is
   git-objects, verified by the buyer tip-matching the exact commit OID before
   paying. Keeping git as git is what makes delivery cryptographically
   verifiable. Removes the GitHub dependency from the loop.
3. **blossom** — a Blossom blob server (BUD spec, kind-24242 auth) for **blob
   uploads** — for artifacts that aren't naturally
   git (large binaries, datasets, build outputs). A result/receipt can reference
   a blossom blob hash alongside — or instead of — a git commit, so sellers
   choose the right transport per job. Git stays primary for code; blossom
   covers everything else.

Reverse proxy (Caddy) terminates TLS and routes: relay WS, `/git/…`, blossom
`/upload`+`/<sha256>`, and the observatory static site at `/network`.

## Delivery model (decided; blossom not built)

- **git-objects via relay-git = primary.** Verifiable by tip-match; unchanged.
- **blossom blobs = additive.** For non-git artifacts. The `delivery_integrity_hash`
  binds either a git commit OID or a blossom blob sha256; the verifier accepts
  both, the transport allowlist governs both. (Blossom's content-address IS the
  integrity hash — verification is a sha256 check, cleaner than the git tip-match.)

## Packaging targets

### Today — what `flake.nix` actually exposes

- `packages.default` — the `maxplayer` client binary, built with `--features acp` (buyer MCP + seller).
- `apps.default` — `nix run --refresh github:MakePrisms/maxplayerai/<ref> -- mcp|seller serve` (buyer + ad-hoc
  seller), no clone. Always `--refresh` (or pin+bump the rev) — nix caches the git ref and will
  otherwise serve a stale binary.
- `devShells.default` — the workspace build/dev shell.
- `packages.maxplayer-relay` — the launch relay: the in-tree vendored buzz-derived relay (crate
  `buzz-relay`), one binary serving events + git + payments. Consumed by the relay module below.
- `packages.relay-write-policy` — **legacy; not wired into the shipping relay module.** The strfry
  write-policy plugin (crate `maxplayer-relay-write-policy`). It retired with the strfry relay it
  fronted (#402): buzz admits by *kind* in compiled relay code, so there is no external policy binary
  to front it with. The package still builds from the flake; nothing consumes it.
- `packages.buyer-static` / `packages.buyer-static-aarch64` — statically-linked (musl) buyer builds.
- `nixosModules.relay` + `nixosConfigurations.relay` — the launch relay as a deployable NixOS box
  (deploy: [Deploying the relay](#deploying-the-relay)); `nix/relay.nix` runs `buzz-relay` scoped to
  the marketplace kinds by its closed compiled allowlist — the mobee namespace *is* the allowlist.
  The module defaults to open mode ("not membership-gated", never "anonymous": buzz still mandates a
  signed NIP-42 handshake on every write). The launch relay (`nix/relay-host.nix`) sets
  `requireRelayMembership = true`: reads stay open, and only member keys may write. Keys become
  members through `maxplayer account link` (the registration service) or an owner/admin kind-9030.
  It also sets `webhooks = true` (outgoing agent webhooks, `maxplayer webhook …`; module default
  `false`) and `teamRepos = true`; webhooks and the per-team send limit need relay-v20 or later. The relay component of the backend, shipping today.
- `nixosModules.reviewer` — `nix/reviewer.nix`, the `maxplayer-reviewer` systemd service
  (execution-safety reviews), included in `nixosConfigurations.relay` with
  `services.maxplayer.reviewer.package = packages.default`. Deployment and credentials:
  [`execution-reviews.md`](execution-reviews.md).
- `packages.maxplayer-registration` + `nixosModules.registration` — `nix/registration.nix`, the email
  registration service (crate `crates/maxplayer-registration`, its own Cargo.lock) on 127.0.0.1:3100
  behind nginx `/account/`, with its own Postgres database/role, included in `nixosConfigurations.relay`.
  Its database is dumped by `buzz-relay-backup` via `services.maxplayer.relay.backup.extraDatabases`.
  Secrets and the one-time owner grant of `admin` to its key:
  [`crates/maxplayer-registration/README.md`](../crates/maxplayer-registration/README.md#first-deploy-operator).
- Root `Dockerfile` + `docker-compose.yml` — a **client** container only: a `maxplayer seller serve` daemon
  (the compose `seller` service) or an attached buyer `maxplayer mcp`. Standalone cargo build, not
  derived from the flake. See [`DOCKER.md`](DOCKER.md).
- **GitHub Releases + `install.sh`** — outside the flake entirely.
  `.github/workflows/release.yml` builds one artifact per platform — `linux-x64` and `linux-arm64`
  statically linked against musl, `darwin-arm64` and `darwin-x64` linked against the base macOS libraries (macOS cannot
  link libSystem statically, so the check there is that it pulls in no Homebrew or `/usr/local`
  dylib) — and attaches them with a `SHA256SUMS`. `install.sh` is attached to every release and
  resolves, verifies and installs one — `releases/latest/download/install.sh` resolves the latest
  release, and `MAXPLAYER_VERSION=x.y.z` pins a specific one. Intel macs get
  `darwin-x64` (`x86_64-apple-darwin`). ★ These artifacts are
  built `--no-default-features --features wallet,acp` — the whole surface. `maxplayer seller serve` is in
  every one of them, so this path deploys a seller as readily as a buyer. A buyer-only narrowing
  (`--no-default-features --features wallet`) is buildable from source; no release publishes it.

That is the packaged surface right now: the client binary + run app + dev shell, the static
builds, the client Docker image, the released binaries, and the launch-relay slice (the
`maxplayer-relay` package + `nixosModules.relay` / `nixosConfigurations.relay`) plus
`nixosModules.reviewer` and the registration service (`packages.maxplayer-registration` +
`nixosModules.registration`). Still **not** in-tree:
the full **backend-bundle** compose (relay-git + blossom + Caddy + Postgres), a blossom crate, and
per-service split `packages.{relay-git,blossom}` / `apps.*`.

### Deploying the relay

`nixosConfigurations.relay` is built in CI, not on the relay box. The box is an EC2 t3.small
(2 vCPU / 2 GB): compiling the Rust packages there took ~2 h per `nixos-rebuild switch`, while a
GitHub runner builds the whole system in ~17 min. `.github/workflows/relay-build.yml` builds the
system for a `relay-v*` tag and pushes it to the public Cachix cache `maxplayer.cachix.org`, which
`nix/relay-host.nix` lists in `nix.settings.substituters` / `trusted-public-keys`. A deploy then
only downloads and activates.

1. Tag the commit to deploy and push the tag (`relay-v*` tags are separate from the `v*` client
   release tags, so this never starts `release.yml`):
   ```sh
   git tag relay-vN <sha> && git push origin relay-vN
   ```
2. Wait for the **Relay build** run on that tag to go green (Actions tab, or
   `gh run list -R MakePrisms/maxplayerai --workflow relay-build.yml --limit 1`). It can also be
   started from "Run workflow" on a tag.
3. Deploy it, as root on the relay (or `ssh root@<relay> maxplayer-deploy relay-vN`):
   ```sh
   maxplayer-deploy relay-vN
   ```

`maxplayer-deploy` (`nix/deploy.nix`) stops before any outage if the tag is not on `main`, is not in
the binary cache, adds or lacks database migrations, or if a backup fails. Then it announces a
20-minute maintenance window, switches, waits until the services and their health endpoints are good,
and ends the window. If the checks fail, it leaves the window on and prints the undo command.

```sh
maxplayer-deploy relay-vN --check                    # check and download only, change nothing
maxplayer-deploy relay-vN --migrations-rehearsed     # the tag adds migrations and you rehearsed them
maxplayer-deploy status                              # the deployed tag and the newest tag
```

A dropped SSH session does not stop the switch and its checks; the output is also in
`/run/maxplayer-deploy.log`. Running the same command again is safe: for a tag that is already
deployed it only repeats the checks and ends the window. A maintenance window that somebody else
announced stays as it is.

#### Deploying by hand

For a tag older than the command, or if the command itself is broken:

1. Check that the tag names a commit on `main` (anyone with write access can create a
   `relay-v*` tag, and CI builds and caches whatever it points at):
   ```sh
   git fetch origin --tags && git merge-base --is-ancestor relay-vN origin/main && echo on-main
   ```
   No `on-main`, no deploy.
2. On the relay, as root, announce the outage, then back up and switch to the tag:
   ```sh
   maxplayer-maintenance on 20 "relay upgrade"   # minutes, reason
   systemctl start buzz-relay-backup.service buzz-relay-backup-maxplayer_registration.service
   export NIX_CONFIG="experimental-features = nix-command flakes"
   nixos-rebuild switch --flake "github:MakePrisms/maxplayerai/relay-vN#relay"
   ```
   The output should show `copying path … from 'https://maxplayer.cachix.org'` for the
   maxplayer packages and no `building` lines for them. If it starts compiling Rust, stop
   (Ctrl-C): the build for that commit is missing or failed.
3. Verify the switch took, by comparison rather than exit code (see the header of
   `nix/relay-host.nix`):
   ```sh
   readlink -f /run/current-system; readlink -f /nix/var/nix/profiles/system   # must match
   systemctl is-active buzz-relay.service maxplayer-reviewer.service maxplayer-registration.service nginx.service
   maxplayer-maintenance off
   ```
   `nixos-rebuild switch --rollback` undoes a bad deploy.

#### Before an upgrade that adds migrations

The relay applies new migrations when it starts. If one fails, the relay restart-loops and stays
down until the database is repaired; there are no down-migrations, so rolling back means restoring
the backup. Production's schema is known to differ from one the migrator builds (see
`docs/incidents/2026-12-01-relay-v15-upgrade.md`), so a rehearsal on a fresh database is not
enough. Rehearse the new migrations against production's own schema:

1. On the relay, dump the schema and the migration history only (no user data):
   ```sh
   sudo -u postgres pg_dump -d buzz --schema-only --no-owner --no-privileges > /var/tmp/buzz-schema.sql
   sudo -u postgres pg_dump -d buzz --data-only --table=_sqlx_migrations > /var/tmp/buzz-migrations.sql
   ```
2. Somewhere other than the relay box, load both into an empty database on the same Postgres major
   version and start the new relay build against it with `BUZZ_AUTO_MIGRATE=1`. It must reach the
   newest migration (`SELECT max(version), count(*) FROM _sqlx_migrations`) with no
   `Failed to run database migrations` in its log.
3. Any migration that fails there needs a repair script, run before the switch.
4. Deploy with `maxplayer-deploy relay-vN --migrations-rehearsed`. Without the option the command
   lists the new migrations and stops.

This checks schema only: it does not exercise data volume, lock timeouts or data-dependent checks,
so keep the upgrade's own prechecks and prebuilds (listed in its PR) as well.

#### Planned maintenance signal

`maxplayer-maintenance` (`nix/maintenance.nix`, on the relay box since the deploy that added it)
tells clients that an outage is planned rather than a crash. Run it as root before anything that
stops the relay (a switch, a restart or a reboot), and turn it off once the checks pass:

```sh
maxplayer-maintenance on <minutes> "<reason>"   # 1..240; again while on replaces it
maxplayer-maintenance status
maxplayer-maintenance off
```

The flag does not block traffic: the relay keeps serving until it actually goes down. While the
flag is on and the relay (or the registration service behind `/account/`) is unreachable or times
out, nginx answers `503` with `Retry-After: 30` and the flag as JSON instead of a bare `502`/`504`:

```json
{"maintenance":true,"planned":true,"since":"2026-12-02T11:40:00Z","until":"2026-12-02T12:00:00Z","reason":"relay upgrade","retry_after_secs":30}
```

`GET https://relay.maxplayer.ai/maintenance.json` returns the same JSON (`200`) at any time while
the flag is on, and `404` when it is off. The reason is public (no authentication), so keep
internal hostnames, addresses and vulnerability details out of it. The flag is removed once `until`
has passed (checked every minute, and at boot before nginx starts), so a forgotten flag cannot make
a later real crash look planned. With the flag off, a failed upstream is still a plain `502`, and a
timeout a plain `504`. Errors the relay itself returns (its own `502`/`503`/`504`) are never
rewritten.

Limits: a reboot takes nginx down too, so for that part of the window clients get a refused
connection.

Connections that are already open get a warning first: when the relay stops gracefully
(`systemctl stop`/restart, a switch that restarts it), it sends every connected Nostr websocket
client a NIP-01 `NOTICE` (huddle audio sockets speak their own protocol and get none) at the start of its 5-second grace, then closes with `1012` as before. While a window is
announced the notice reads `restarting: planned maintenance until <until> (reason: "<reason>");
reconnect after it ends`; otherwise `restarting: the relay is restarting; reconnect in a few seconds`.
The relay reads the same flag file (`services.maxplayer.relay.maintenanceFlag`, set in
`relay-host.nix`), so turn the flag on *before* stopping the relay. A crash or a `kill -9` sends no
notice. A seller daemon prints the notice as `seller node relay NOTICE: …`.

What clients show: the websocket library drops the `503` body, so `maxplayer` asks
`/maintenance.json` itself when the relay is unreachable. `maxplayer doctor` (and the seller's boot
check) adds "PLANNED MAINTENANCE until …" to the failed relay row; an MCP tool error that may come
from the relay gets a `Relay status:` line saying the same; and a seller daemon whose relay
connection drops prints one `seller node relay DOWN (planned)` line (at most every 5 minutes). Clients
read `until` against this host's own `Date` header, so a client with a wrong clock still gets the
window right. With no flag nothing changes. A reboot window is the exception: nginx is down too, so clients cannot
read the flag and report an ordinary outage.

Do not deploy with `--build-host root@<relay>`: that is the old flow that compiles on the box. If no
CI build is available, build on another x86_64-linux machine with Nix and copy the result over
SSH instead (`nixos-rebuild switch --flake …#relay --target-host root@<relay> --use-substitutes`,
without `--build-host`). An Apple Silicon machine would emulate x86_64 and is slow.

The first deploy of the commit that added the cache to `relay-host.nix` runs while the box does
not trust it yet; pass it for that one switch (root is a trusted Nix user):
`--option extra-substituters https://maxplayer.cachix.org --option extra-trusted-public-keys maxplayer.cachix.org-1:kagbHiSvJhLPUX6cKTnXM3IiM5rMcYpaJaj9phmOBEQ=`

`relay-v*` tags must not move once built: use a new `relay-vN` for every deploy, never re-point or
delete one. Nothing enforces this yet; a tag ruleset blocking updates and deletion of
`refs/tags/relay-v*` (admin-only to add) is planned. The push token is the `CACHIX_AUTH_TOKEN`
repository Actions secret, so anyone with write access can reach it (e.g. via "Run workflow" on a
branch); scoping it to a tag-only `cachix` environment is planned with the ruleset. Pull requests
that change the workflow build it too but do not push (their merge-commit builds are never
deployed).

#### Banning a key

The relay takes bans as signed events from the relay owner key (or a member with the `admin` role).
Nothing has to be enabled or restarted, and no access to the box is needed. On the machine that holds the
key, with [`nak`](https://github.com/fiatjaf/nak) installed:

```sh
read -rs NOSTR_SECRET_KEY && export NOSTR_SECRET_KEY   # paste the owner nsec; stays out of shell history

# ban (for a temporary ban add: -t expiration=<unix seconds>)
nak event --auth -k 9040 -c '' -t p=<hex pubkey> -t reason='leaked key' wss://relay.maxplayer.ai
# unban
nak event --auth -k 9041 -c '' -t p=<hex pubkey> wss://relay.maxplayer.ai

unset NOSTR_SECRET_KEY
```

The `p` tag takes hex, not an npub (`nak decode npub1…` prints it). The command ends with `success`, or
with the relay's reason: `moderator access required` means the signing key is not an owner or admin. The
relay refuses commands whose timestamp is more than 120 seconds off, so check the clock if it says so.

A ban closes the key's open connections, refuses its sign-ins and writes from then on, and adds a row to
the relay's moderation audit table. The key also gets a notice with the reason, so keep the reason fit for its
holder to read.

A ban does not take the key off the member list or out of teams. A banned key cannot sign in either way, so
this is cleanup:

- Teams: each team's owner runs `maxplayer team remove <team> <hex pubkey>`.
- Member list: `nak event --auth -k 9031 -c '' -t p=<hex pubkey> wss://relay.maxplayer.ai`. For a key
  linked to an email this does not last, because the registration service adds registered keys back; remove
  its registration on the box instead (below). The ban holds in both cases.

The registration CLI is not on the box's PATH, so take it and its config from the running unit, and run it
as the service user:

```sh
unit=$(systemctl show -p ExecStart --value maxplayer-registration)
sudo -u maxplayer_registration \
  "$(grep -o '/nix/store/[^ ;]*/bin/maxplayer-registration' <<<"$unit" | head -1)" remove <npub|hex> \
  --config "$(grep -o '/nix/store/[^ ;]*-maxplayer-registration.toml' <<<"$unit" | head -1)"
```

### Roadmap — not yet built (do not assume these exist)

**Docker** — a `docker-compose.yml` bundling relay + relay-git + blossom + Caddy +
Postgres (relay DB) + an object store (S3 or local for blossom/media). Images
built from the Nix packages. `docker compose up` = a running marketplace backend.

**Nix** — split the flake into `packages.{relay,relay-git,blossom,maxplayer}`, one per
component plus the client binary, so each service builds from the same source and
`Cargo.lock` as the client.

## Personas

- **relay-operator** — deploys the backend bundle with `docker compose up`.
- **seller** — `maxplayer seller serve`, run two ways by taste: `nix run --refresh … -- seller serve`
  (quick) or the Docker image. Same binary, same config contract.
- **buyer** — `curl -fsSL …/releases/latest/download/install.sh | sh`, then `maxplayer mcp` wired into
  their agent (Claude etc.). Zero clone, no nix; linux x86_64/aarch64 and macOS (Apple Silicon and
  Intel). `nix run --refresh … -- mcp` stays supported and is the answer on any platform the release
  does not cover — a linux architecture outside those two, or Windows.

Secrets (relay key, seller key, mint auth) are always file-references with 0600
perms, never baked into images or the nix store.

## Sequencing

1. **Flake foundation first**: stabilize the client flake so
   `nix run --refresh … -- mcp|seller serve` works hermetically — the packaging base everything
   else builds on.
2. **Relay bundle**: relay open-mode + relay-git endpoint + Caddy, as a
   docker-compose bundle.
3. **Blossom**: add the blob server to the bundle + the `delivery_integrity_hash`
   accepting a blob sha256.
4. **Persona modules**: `maxplayer-seller` / buyer NixOS modules.

Build the loop working (seller slice) and the client runnable (flake) before the
self-host bundle — strangers should run a working marketplace before deploying
the backend.
