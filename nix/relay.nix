# Launch relay: `services.maxplayer.relay` — the buzz-derived relay (crate `buzz-relay`) that backs
# relay.maxplayer.ai. One binary serving events + git + payments over a closed, compiled kind
# allowlist: the mobee namespace IS the allowlist, so there is no write-policy plugin (the strfry
# plugin retires with the strfry relay it fronted). Born empty.
#
# TLS lives in the host (nix/relay-host.nix): nginx terminates and proxies wss -> 127.0.0.1:3000, so
# this module binds loopback only and never touches ACME. Postgres + Redis are provisioned here; the
# relay's stable identity key is supplied by the host as a file PATH (never in the repo).
#
# The package is wired from the flake as an option (`services.maxplayer.relay.package`): `.#relay`
# injects the in-tree vendored `buzz-relay` crate. Git-CAS + media objects live in S3 (the box's
# instance IAM role authorizes the bucket), so the box itself keeps only Postgres, Redis, the relay
# identity key, and a rehydratable local working cache.
{
  config,
  lib,
  pkgs,
  ...
}:

let
  cfg = config.services.maxplayer.relay;

  # Environment the buzz-relay binary reads. Loopback bind (nginx fronts). Open membership: a public
  # marketplace where any NIP-42-authed key may write — buzz still MANDATES a signed NIP-42 handshake
  # on every write, so "open" means "not membership-gated", never "anonymous". The compiled kind
  # allowlist is what scopes the namespace to mobee.
  # The S3 endpoint the git-CAS + media client talks to. Region::Custom uses it verbatim
  # (store.rs GitStore::new), so default to the AWS regional endpoint derived from s3Region; an
  # explicit s3Endpoint overrides it (an S3-compatible store on another host).
  s3Endpoint =
    if cfg.s3Endpoint != null then cfg.s3Endpoint else "https://s3.${cfg.s3Region}.amazonaws.com";

  baseEnv = {
    BUZZ_BIND_ADDR = cfg.bindAddr;
    DATABASE_URL = "postgresql:///${cfg.database}?host=/run/postgresql&user=${cfg.user}";

    # Schema: buzz applies its OWN, via the embedded sqlx migrator (migrations/: upstream's
    # 0001..0106 plus Maxplayer's 100025..100029) when this is enabled — main.rs gates db.migrate()
    # on it, before the relay binds. The migration set is the COMPLETE source of truth (git_* is
    # 0002, the replica fence floor is 0021); schema/ is upstream's desired-state schema, read by
    # tests and deliberately NOT applied. Upgrade notes: crates/buzz/README.md. "1" = on.
    BUZZ_AUTO_MIGRATE = "1";
    REDIS_URL = "redis://127.0.0.1:6379";
    RELAY_URL = cfg.relayUrl;
    BUZZ_HEALTH_PORT = toString cfg.healthPort;
    BUZZ_METRICS_PORT = toString cfg.metricsPort;
    BUZZ_GIT_REPO_PATH = "${cfg.dataDir}/repos";

    # Git-on-object-storage: buzz-relay stores the git-CAS (delivered-repo packs + manifests) AND
    # media in S3, and runs a FATAL linearizable conditional-write conformance probe (the A3 gate,
    # main.rs) against it AT BOOT, before it binds. The git store borrows this same media S3 config
    # (state.rs GitStore::new), so one bucket backs both. Real AWS S3 via the instance IAM role:
    # access/secret are the EMPTY STRING on purpose — an UNSET key defaults to buzz's "buzz_dev" dev
    # value (config.rs), which takes the static-credential branch and 403s against real S3; EMPTY
    # selects the AWS credential chain → the IMDS instance role (store.rs GitStore::new). No
    # credential ever enters the repo or the world-readable nix store.
    BUZZ_S3_ENDPOINT = s3Endpoint;
    BUZZ_S3_BUCKET = cfg.s3Bucket;
    BUZZ_S3_REGION = cfg.s3Region;
    BUZZ_S3_ACCESS_KEY = "";
    BUZZ_S3_SECRET_KEY = "";

    BUZZ_REQUIRE_AUTH_TOKEN = lib.boolToString cfg.requireAuthToken;
    BUZZ_REQUIRE_RELAY_MEMBERSHIP = lib.boolToString cfg.requireRelayMembership;
    BUZZ_OPEN_READ = lib.boolToString cfg.openRead;
    BUZZ_SCOPED_TOKEN_MAX_LIFETIME_SECS = toString cfg.scopedTokenMaxLifetimeSecs;
    MAXPLAYER_TEAM_REPOS = lib.boolToString cfg.teamRepos;
    MAXPLAYER_WEBHOOKS = lib.boolToString cfg.webhooks;

    BUZZ_PARTITION_MANAGER_ADVANCE_ENABLED = lib.boolToString cfg.partitionManagerAdvance;
  }
  // lib.optionalAttrs (cfg.pushGatewayDeliveryUrl != null) {
    BUZZ_PUSH_ENABLED = "true";
    BUZZ_PUSH_GATEWAY_DELIVERY_URL = cfg.pushGatewayDeliveryUrl;
  }
  // lib.optionalAttrs (cfg.ownerPubkey != null) { RELAY_OWNER_PUBKEY = cfg.ownerPubkey; }
  # Deployment-admin API (bans, timeouts, deletes, staff roster), served only for requests whose Host
  # header is exactly adminHost. BUZZ_ADMIN_AUTH is pinned to nip98 so every request must be signed by
  # a staff key; "disabled" (unauthenticated reads) is never reachable from this module.
  // lib.optionalAttrs (cfg.adminHost != null) {
    BUZZ_ADMIN_HOST = cfg.adminHost;
    BUZZ_ADMIN_AUTH = "nip98";
  }
  // lib.optionalAttrs (cfg.operatorPubkeys != [ ]) {
    RELAY_OPERATOR_PUBKEYS = lib.concatStringsSep "," cfg.operatorPubkeys;
  }
  // lib.optionalAttrs (cfg.maintenanceFlag != null) { MAXPLAYER_MAINTENANCE_FLAG = cfg.maintenanceFlag; };
in
{
  # One dump unit per backup.extraDatabases entry, run as the database's OWN user (peer auth), so no
  # cross-service grant is needed: `buzz` cannot read these databases and their owners cannot read the
  # relay's. Same STAMP format, uploadCommand contract and OnFailure alert as the main dump. An inline
  # module so these dynamically named units merge with the fixed systemd.services.* definitions below.
  imports = [
    {
      config = lib.mkIf cfg.enable {
        systemd.services = lib.listToAttrs (
          map (
            d:
            lib.nameValuePair "buzz-relay-backup-${d.database}" {
              description = "maxplayer relay backup — database ${d.database} to ${cfg.backup.destination}";
              onFailure = [ "buzz-relay-backup-alert.service" ];
              after = [ "buzz-relay-backup.service" ];
              serviceConfig = {
                Type = "oneshot";
                User = d.user;
                Group = d.user;
                RuntimeDirectory = "buzz-relay-backup-${d.database}";
                # The dump goes to disk, not the RAM-backed /run (see buzz-relay-backup below).
                CacheDirectory = "buzz-relay-backup-${d.database}";
              }
              // lib.optionalAttrs (cfg.backup.environmentFile != null) {
                EnvironmentFile = cfg.backup.environmentFile;
              };
              environment = {
                DESTINATION = cfg.backup.destination;
                # A service's system user may have no writable home (/var/empty); give the upload tool
                # (aws-cli caches/config under $HOME) the unit's own private runtime directory instead.
                HOME = "/run/buzz-relay-backup-${d.database}";
              };
              path = [
                pkgs.postgresql
                pkgs.gzip
                pkgs.coreutils
              ];
              script = ''
                set -euo pipefail
                STAMP="$(date -u +%Y%m%dT%H%M%SZ)"
                export DESTINATION STAMP
                rm -f "$CACHE_DIRECTORY"/*.sql.gz
                DUMP="$CACHE_DIRECTORY/${d.database}-$STAMP.sql.gz"
                trap 'rm -f "$DUMP"' EXIT
                PGHOST=/run/postgresql pg_dump ${lib.escapeShellArg d.database} | gzip > "$DUMP"
                echo "pg dump ok (${d.database}): $(wc -c < "$DUMP") bytes"
                FILE="$DUMP"
                KEY="pg/${d.database}-$STAMP.sql.gz"
                export FILE KEY
                ${cfg.backup.uploadCommand}
              '';
            }
          ) cfg.backup.extraDatabases
        );
      };
    }
    # Read-only report views and their SSH readers (services.maxplayer.relay.reports).
    ./relay-reports.nix
  ];

  options.services.maxplayer.relay = {
    enable = lib.mkEnableOption "the maxplayer launch relay (buzz-derived)";

    # NOTE (merge of #402): the strfry module this replaces declared `namespaceTag` (the accepted `t`
    # tag) and `writePolicyPackage` (the strfry write-policy plugin). buzz has neither concept — it
    # admits by KIND in compiled relay code, with no external policy binary and no t-tag filter — so
    # both options are dropped rather than carried forward. See nix/relay-host.nix for the same note
    # on the consumer side.
    package = lib.mkOption {
      type = lib.types.package;
      description = ''
        The buzz-relay package to run. Wired from the flake (`packages.maxplayer-relay`, the in-tree
        vendored crate). `lib.getExe` resolves its `meta.mainProgram` (buzz-relay).
      '';
    };

    dataDir = lib.mkOption {
      type = lib.types.str;
      default = "/var/lib/buzz";
      description = ''
        Local state directory: the relay's working files + `<dataDir>/repos` git working cache. This
        is scratch, rehydratable from S3 — the durable git-CAS + media objects live in s3Bucket, not here.
      '';
    };

    bindAddr = lib.mkOption {
      type = lib.types.str;
      default = "127.0.0.1:3000";
      description = "Loopback bind. The host's nginx terminates TLS and proxies wss here.";
    };

    port = lib.mkOption {
      type = lib.types.port;
      default = 3000;
      description = "App port (matches bindAddr); the host's nginx proxyPass target.";
    };

    healthPort = lib.mkOption {
      type = lib.types.port;
      default = 8080;
    };

    metricsPort = lib.mkOption {
      type = lib.types.port;
      default = 9102;
    };

    relayUrl = lib.mkOption {
      type = lib.types.str;
      description = "Public wss URL the relay advertises (RELAY_URL / NIP-11), e.g. wss://relay.maxplayer.ai.";
    };

    user = lib.mkOption {
      type = lib.types.str;
      default = "buzz";
      description = "Service user + Postgres role (peer-authed). Kept as `buzz` to match the vendored code's defaults.";
    };

    group = lib.mkOption {
      type = lib.types.str;
      default = "buzz";
    };

    database = lib.mkOption {
      type = lib.types.str;
      default = "buzz";
    };

    requireRelayMembership = lib.mkOption {
      type = lib.types.bool;
      default = false;
      description = ''
        OFF for a public marketplace: any NIP-42-authed key may write. ON gates writes to an admitted
        member set — wrong for open buyer/seller participation, and it would make the deploy probe
        (a throwaway key writing a kind-3400) fail with "not a member".
      '';
    };

    requireAuthToken = lib.mkOption {
      type = lib.types.bool;
      default = false;
    };

    openRead = lib.mkOption {
      type = lib.types.bool;
      default = false;
      description = ''
        Allow UNAUTHENTICATED (anonymous) relay reads. OFF by default — buzz's own default is that
        reads require NIP-42 auth, so a keyless client (e.g. a web observatory) returns EMPTY. ON for a
        public marketplace whose events are meant to be readable by anyone without an account. Wires
        BUZZ_OPEN_READ (config.rs treats only "true"/"1" as on). READ-only: writes stay gated by
        requireRelayMembership / NIP-42; this opens the read path only.
      '';
    };

    partitionManagerAdvance = lib.mkOption {
      type = lib.types.bool;
      default = false;
      description = ''
        Let the relay's partition manager create future monthly `events`/`delivery_log` partitions
        on its periodic run. Wires BUZZ_PARTITION_MANAGER_ADVANCE_ENABLED. Upstream #8464 made this
        true by default; it stays false here, the pre-2026-11 behaviour, because production has
        every event since 2026-07 in the populated catch-all `events_p_future`. Advancing a populated
        catch-all needs an operator, so with this on the relay logs "Failed to ensure partitions"
        (operator_required) on every maintenance run. Writes are unaffected either way.

        Cost of false: new rows keep landing in the catch-all, so it grows without partition
        pruning. A NEW relay with an empty catch-all can set this to true before its first write.
        On production, turn it on only after an operator has split the catch-all into monthly
        partitions (a separate maintenance task).
      '';
    };

    teamRepos = lib.mkOption {
      type = lib.types.bool;
      default = false;
      description = ''
        Serve Maxplayer Team repositories (docs/specs/maxplayer-team.md §4): a repo named
        `<channel uuid hex><32 zeros>` follows membership of that Buzz private channel (members
        read and create/fast-forward branches, the private service key reads only, everyone else
        is refused). Off refuses every team-shaped name; it never makes one public either way.
        Wires MAXPLAYER_TEAM_REPOS.
      '';
    };

    maintenanceFlag = lib.mkOption {
      type = lib.types.nullOr lib.types.str;
      default = null;
      example = "/var/lib/maxplayer-maintenance/active.json";
      description = ''
        The planned-maintenance flag file (nix/maintenance.nix). When set, a graceful shutdown first
        sends every connected Nostr websocket client a NIP-01 NOTICE ("restarting: planned maintenance until …" while a
        window is announced, else "restarting: the relay is restarting; …"), then closes with 1012 as
        before. The relay only reads it; the file must stay world-readable. Wires
        MAXPLAYER_MAINTENANCE_FLAG. null sends no notice.
      '';
    };

    pushGatewayDeliveryUrl = lib.mkOption {
      type = lib.types.nullOr (lib.types.strMatching "https://[^/@?#[:space:]]+/v1/deliveries(/apns)?");
      default = null;
      description = "Exact HTTPS delivery URL for NIP-PL mobile push. Leave null to keep relay push disabled.";
    };

    webhooks = lib.mkOption {
      type = lib.types.bool;
      default = false;
      description = ''
        Maxplayer outgoing agent webhooks (docs/specs/outgoing-webhooks.md): agents register an
        https URL and get a signed, metadata-only ping when a team they belong to gets a message
        or a member. Registrations and the delivery queue live in the relay's Postgres; secrets
        are sealed to the relay key. Wires MAXPLAYER_WEBHOOKS.
      '';
    };

    scopedTokenMaxLifetimeSecs = lib.mkOption {
      type = lib.types.ints.unsigned;
      default = 21600; # 6 hours — the buzz-relay default (buzz_auth::DEFAULT_SCOPED_TOKEN_MAX_LIFETIME_SECS).
      description = ''
        Longest life, in seconds, the relay grants a NIP-98 git push token that is scoped to ONE ref
        and carries a NIP-40 `expiration` tag. Wires BUZZ_SCOPED_TOKEN_MAX_LIFETIME_SECS.

        A seller mints one push token on the host BEFORE a sandboxed job starts and pushes with it at
        the end, minutes later, so the relay's ±120 s freshness window cannot serve that push. The ref
        scope is what makes the longer life safe: the token may write one branch of one repo, and the
        pre-receive hook enforces that exactly. UNSCOPED tokens keep the ±120 s window whatever this
        value says.

        Keep it at or above the longest job deadline the marketplace allows. A token that asks for
        more is REJECTED outright, not shortened, so raising the deadline without raising this value
        breaks delivery at push time. The effective value is advertised in the relay's NIP-11
        `limitation` object as `scoped_token_max_lifetime_secs`, which is how a client checks the cap
        before it mints. 0 switches the relaxation off and puts every token back on ±120 s — the
        exact rule from before this feature, so 0 is the rollback switch. The relay REFUSES to
        start on a value that is not a whole number of seconds; it never falls back to the
        default, because a mistyped narrower limit must not become the wider default.
      '';
    };

    ownerPubkey = lib.mkOption {
      type = lib.types.nullOr lib.types.str;
      default = null;
      description = "64-hex relay owner pubkey, bootstrapped as owner on first start. Optional for an open relay.";
    };

    adminHost = lib.mkOption {
      type = lib.types.nullOr lib.types.str;
      default = null;
      example = "admin.localhost:3000";
      description = ''
        Turns on buzz's deployment-admin API (ban, timeout, delete, staff roster) and names the exact
        Host header (`host:port`, compared case-insensitively, port included) it answers on. Wires
        BUZZ_ADMIN_HOST, with BUZZ_ADMIN_AUTH=nip98: every request carries a NIP-98 event signed by a
        staff key (operatorPubkeys, else the ownerPubkey break-glass operator while operatorPubkeys is
        empty, else a relay_operators row).

        Must be a loopback name (`localhost` or `<name>.localhost`, with a port), so the API is
        reached only from the box itself or through an SSH tunnel to bindAddr. The host's nginx
        forwards `Host $host`, which never carries a port, so a public request cannot present this
        value; the host config also refuses /api/admin on the public vhost and drops unknown Host
        headers. null (the default) leaves the admin routes absent.
      '';
    };

    operatorPubkeys = lib.mkOption {
      type = lib.types.listOf lib.types.str;
      default = [ ];
      description = ''
        64-hex pubkeys of deployment operators (RELAY_OPERATOR_PUBKEYS). An operator may ban, time
        out and delete through the admin API and add or remove moderators. Empty keeps ownerPubkey as
        the only operator (buzz's break-glass fallback). Use dedicated keys, not everyday npubs, and
        put only the public keys here. Config entries outrank relay_operators rows.
      '';
    };

    privateKeyFile = lib.mkOption {
      type = lib.types.path;
      description = ''
        Path to an EnvironmentFile containing `BUZZ_RELAY_PRIVATE_KEY=<hex>` — the relay's stable
        identity. Provisioned on the box by gudnuf, never in the repo. Required (no default): a relay
        with no stable key churns its NIP-42 + NIP-11 pubkey on every restart, and the preflight below
        refuses to start without it rather than boot a churning identity that looks healthy.
      '';
    };

    s3Bucket = lib.mkOption {
      type = lib.types.str;
      default = "maxplayer-relay-media";
      description = ''
        S3 bucket holding the git-CAS (delivered-repo packs + manifests) + media objects. buzz-relay
        reads/writes/lists/deletes here (storage_sweep prunes, hence DeleteObject), so the box's
        instance IAM role must grant Get/Put/List/DeleteObject on it. Durability is S3-native
        (versioned, off-box), so there is deliberately no on-box object backup.
      '';
    };

    s3Region = lib.mkOption {
      type = lib.types.str;
      default = "us-east-1";
      description = ''
        AWS region of s3Bucket. Drives the default endpoint AND the SigV4 signing region, so it must
        match the bucket's real region or every request is signed for the wrong one.
      '';
    };

    s3Endpoint = lib.mkOption {
      type = lib.types.nullOr lib.types.str;
      default = null;
      description = ''
        Override the S3 endpoint URL. null → the AWS regional endpoint https://s3.<s3Region>.amazonaws.com.
        Set only for an S3-compatible backend on another host. buzz uses path-style addressing, which
        real S3 also accepts (store.rs GitStore::new).
      '';
    };

    backup = {
      destination = lib.mkOption {
        type = lib.types.str;
        description = "S3 prefix for off-box backups, e.g. s3://maxplayer-relay-backup/launch.";
      };
      uploadCommand = lib.mkOption {
        type = lib.types.str;
        description = ''
          Command that ships one file to S3. Invoked once per artifact with `$FILE` (local path),
          `$KEY` (destination suffix) and `$DESTINATION` in the environment. Uses the instance IAM
          role — no static credentials on the box.
        '';
      };
      alertCommand = lib.mkOption {
        type = lib.types.str;
        default = "";
        description = ''
          Command the OnFailure alert unit runs when a backup RUN FAILS, so a failed backup PAGES
          instead of failing silently (a silently-failing backup is a durability-layer lie). Runs with
          `$DESTINATION` in the environment. The default ("") still emits a loud emerg-priority journal
          line on every failure; set this to a real out-of-band pager — e.g. an `aws sns publish` to an
          ops topic, or a webhook curl — via the instance role (its transport IAM, like sns:Publish, is
          granted on the box; no static creds).
        '';
      };
      schedule = lib.mkOption {
        type = lib.types.str;
        default = "daily";
      };
      environmentFile = lib.mkOption {
        type = lib.types.nullOr lib.types.path;
        default = null;
        description = "Optional secrets for the backup unit. null by design when the instance IAM role authorizes S3.";
      };
      extraDatabases = lib.mkOption {
        type = lib.types.listOf (
          lib.types.submodule {
            options = {
              database = lib.mkOption {
                type = lib.types.strMatching "[a-z_][a-z0-9_]*";
                description = "Database name on this box's Postgres.";
              };
              user = lib.mkOption {
                type = lib.types.str;
                description = "System user (= Postgres role, peer auth) that owns the database and runs its dump.";
              };
            };
          }
        );
        default = [ ];
        description = ''
          Other services' databases dumped with every backup run (e.g. the registration service adds
          its own). Each gets a `buzz-relay-backup-<database>` oneshot that runs AS that database's own
          user, so the relay's `buzz` user is never granted access to another service's data. The main
          `buzz-relay-backup` run pulls each one in (Wants=) and they run after it, so the timer and a
          manual `systemctl start buzz-relay-backup.service` cover them. Each uploads
          `pg/<database>-<stamp>.sql.gz` with the same uploadCommand and fires the same failure alert;
          a failed extra dump does not fail or block the relay's own dump, and vice versa.
        '';
      };
    };
  };

  config = lib.mkIf cfg.enable {
    assertions = [
      {
        assertion =
          cfg.adminHost == null
          || (
            let
              m = builtins.match "(([a-z0-9]([a-z0-9-]*[a-z0-9])?\\.)*localhost):([1-9][0-9]{0,4})" cfg.adminHost;
            in
            m != null && lib.toInt (lib.last m) <= 65535
          );
        message = "services.maxplayer.relay.adminHost must be a loopback name with a port 1-65535 (localhost:<port> or <name>.localhost:<port>), got ${toString cfg.adminHost}";
      }
      {
        assertion = lib.all (k: builtins.match "[0-9a-f]{64}" k != null) cfg.operatorPubkeys;
        message = "services.maxplayer.relay.operatorPubkeys entries must be 64 lowercase hex characters";
      }
    ];

    users.users = lib.mkIf (cfg.user == "buzz") {
      buzz = {
        isSystemUser = true;
        group = cfg.group;
        home = cfg.dataDir;
        description = "maxplayer relay (buzz) service user";
      };
    };
    users.groups = lib.mkIf (cfg.group == "buzz") { buzz = { }; };

    services.postgresql = {
      enable = true;
      ensureDatabases = [ cfg.database ];
      ensureUsers = [
        {
          name = cfg.user;
          ensureDBOwnership = true;
        }
      ];
    };

    services.redis.servers.buzz = {
      enable = true;
      bind = "127.0.0.1";
      port = 6379;
    };

    # Refuse to start rather than half-start. A buzz relay with no stable identity key is the failure
    # that LOOKS healthy — it boots, answers queries, and quietly churns its pubkey every restart.
    # Assert the key file up front so the failure is loud and pre-start, not silent and in-service.
    systemd.services.buzz-relay-preflight = {
      description = "maxplayer relay preflight — refuse to start rather than half-start";
      after = [ "network-online.target" ];
      wants = [ "network-online.target" ];
      before = [ "buzz-relay.service" ];
      requiredBy = [ "buzz-relay.service" ];
      path = [ pkgs.awscli2 ];
      serviceConfig = {
        Type = "oneshot";
        RemainAfterExit = true;
      };
      script = ''
        fail () { echo "INCAPABLE: $1" >&2; exit 1; }

        keyfile=${lib.escapeShellArg (toString cfg.privateKeyFile)}
        [ -s "$keyfile" ] || fail "relay identity key file is missing or empty at $keyfile — the relay \
          would boot with an unstable identity and churn its NIP-42 + NIP-11 pubkey on every restart"
        ${pkgs.gnugrep}/bin/grep -q '^BUZZ_RELAY_PRIVATE_KEY=' "$keyfile" \
          || fail "$keyfile exists but does not set BUZZ_RELAY_PRIVATE_KEY=<hex>"

        # Object store reachable + authorized BEFORE the relay starts: buzz-relay runs a FATAL
        # git-object-store conformance probe (the A3 gate) against s3Bucket at boot, so a missing
        # bucket or an unattached/under-scoped IAM role should fail loud HERE with a clear message,
        # not as a silent relay crash-loop. HeadBucket exercises the real endpoint + the instance role.
        # Caveat (adjacency): this uses aws-cli's credential resolver, NOT buzz's rust-s3 0.37 one — it
        # proves the bucket + role + network, but the DEFINITIVE proof of buzz's own client is its boot
        # probe. An IMDSv2-only box that starves rust-s3 would still pass this check.
        aws s3api head-bucket --bucket ${lib.escapeShellArg cfg.s3Bucket} --region ${lib.escapeShellArg cfg.s3Region} \
          || fail "cannot HeadBucket s3://${cfg.s3Bucket} in ${cfg.s3Region} via the instance role — \
            missing bucket, insufficient IAM (need Get/Put/List/DeleteObject), or no role attached"

        echo "preflight ok: relay identity key present; s3://${cfg.s3Bucket} reachable via instance role"
      '';
    };

    systemd.services.buzz-relay = {
      description = "maxplayer launch relay (buzz-relay)";
      wantedBy = [ "multi-user.target" ];
      after = [
        "network-online.target"
        "postgresql.service"
        "redis-buzz.service"
      ];
      requires = [
        "postgresql.service"
        "redis-buzz.service"
      ];
      wants = [ "network-online.target" ];

      # buzz shells out to git (receive-pack for the CAS) AND runs the bundled pre-receive hook
      # (crates/buzz .../buzz-relay/src/api/git/hook.rs) on EVERY push. That hook is `#!/usr/bin/env bash`
      # and calls, by bare name: git (merge-base), coreutils (mktemp/date/sort/cat/rm/printf), sed,
      # openssl (HMAC over the ref updates) and curl (POST to the policy endpoint). ALL must be on the
      # unit PATH — a subprocess of buzz-relay inherits this PATH — or the hook fails closed:
      # "pre-receive hook declined", rejecting the push AND its delivery state. bash was the pre-line-1
      # death; openssl + curl are equally load-bearing (hook.rs's runtime_image test enforces them). The
      # schema is applied by buzz's own embedded sqlx migrator (BUZZ_AUTO_MIGRATE=1), no pgschema step.
      path = [
        pkgs.git
        pkgs.bash
        pkgs.coreutils
        pkgs.gnused
        pkgs.openssl
        pkgs.curl
      ];

      environment = baseEnv;

      serviceConfig = {
        User = cfg.user;
        Group = cfg.group;
        ExecStart = lib.getExe cfg.package;
        Restart = "on-failure";
        RestartSec = 5;
        StateDirectory = "buzz";
        StateDirectoryMode = "0750";
        WorkingDirectory = cfg.dataDir;

        # Carries BUZZ_RELAY_PRIVATE_KEY=<hex>. The preflight above has already asserted it is present.
        EnvironmentFile = [ cfg.privateKeyFile ];

        NoNewPrivileges = true;
        PrivateTmp = true;
        ProtectSystem = "strict";
        ProtectHome = true;
        ProtectKernelTunables = true;
        ProtectKernelModules = true;
        ProtectControlGroups = true;
        RestrictAddressFamilies = [
          "AF_INET"
          "AF_INET6"
          "AF_UNIX"
        ];
        ReadWritePaths = [ cfg.dataDir ];
      };
    };

    # Off-box backup of the one piece of durable state not ALREADY off-box: the Postgres event log
    # -> pg_dump | gzip -> S3 via the instance IAM role (no creds on the box). The git-CAS
    # (delivered-repo packs + manifests) and media objects live in S3 (s3Bucket) — versioned and
    # off-box by construction — so they need no separate on-box backup; restore = pg_restore, and the
    # objects sit untouched in S3. (The local <dataDir>/repos + pack cache are a rehydratable working
    # cache of those S3 objects, not a source of truth, so they are deliberately not dumped.)
    systemd.services.buzz-relay-backup = {
      description = "maxplayer relay backup — Postgres event log to ${cfg.backup.destination}";
      onFailure = [ "buzz-relay-backup-alert.service" ];
      # Other services' databases (backup.extraDatabases): own units, own users, run after this one.
      wants = map (d: "buzz-relay-backup-${d.database}.service") cfg.backup.extraDatabases;
      serviceConfig = {
        Type = "oneshot";
        User = cfg.user;
        Group = cfg.group;
        RuntimeDirectory = "buzz-relay-backup";
        # Write the dump to disk (/var/cache/buzz-relay-backup), not the RAM-backed /run tmpfs: on a
        # small host /run is ~10% of RAM (484M on prod) and the dump outgrew it on 2026-11-30, so
        # every nightly backup failed with "No space left on device" until this moved.
        CacheDirectory = "buzz-relay-backup";
      }
      // lib.optionalAttrs (cfg.backup.environmentFile != null) {
        EnvironmentFile = cfg.backup.environmentFile;
      };
      environment = {
        DESTINATION = cfg.backup.destination;
      };
      path = [
        pkgs.postgresql
        pkgs.gzip
        pkgs.coreutils
      ];
      # Report the byte counts, never gate on them: a born-empty relay legitimately dumps a near-empty
      # database and no repos on day one — the numbers belong in the log, not in a conditional.
      script = ''
        set -euo pipefail
        STAMP="$(date -u +%Y%m%dT%H%M%SZ)"
        export DESTINATION STAMP

        # Postgres event log — the only durable state not already in S3.
        # Drop any leftover from a run that was killed before its EXIT trap ran.
        rm -f "$CACHE_DIRECTORY"/*.sql.gz
        DUMP="$CACHE_DIRECTORY/buzz-$STAMP.sql.gz"
        trap 'rm -f "$DUMP"' EXIT
        PGHOST=/run/postgresql pg_dump ${lib.escapeShellArg cfg.database} | gzip > "$DUMP"
        echo "pg dump ok: $(wc -c < "$DUMP") bytes"
        # $FILE/$KEY set + exported on their OWN lines BEFORE the upload. A `FILE=.. KEY=.. cmd` prefix
        # does NOT bind them for that same command's own arg expansion, so under `set -u` the upload
        # aborted "unbound variable" every run — a backup that silently never ran. uploadCommand's
        # contract is $FILE/$KEY/$DESTINATION in the environment (DESTINATION is exported above).
        FILE="$DUMP"
        KEY="pg/buzz-$STAMP.sql.gz"
        export FILE KEY
        ${cfg.backup.uploadCommand}
      '';
    };

    # A backup that fails silently is a durability-layer lie — tonight's failed at 00:00 and nothing
    # noticed. OnFailure on buzz-relay-backup fires this the instant a run fails (shell error, or a
    # non-zero upload such as an S3 AccessDenied), so the failure PAGES. The guaranteed floor is a loud
    # emerg journal line even with no external pager wired; backup.alertCommand adds real out-of-band paging.
    systemd.services.buzz-relay-backup-alert = {
      description = "ALERT — maxplayer relay backup FAILED (off-box durability at risk)";
      serviceConfig = {
        Type = "oneshot";
        User = cfg.user;
        Group = cfg.group;
      }
      // lib.optionalAttrs (cfg.backup.environmentFile != null) {
        EnvironmentFile = cfg.backup.environmentFile;
      };
      environment = {
        DESTINATION = cfg.backup.destination;
      };
      path = [ pkgs.coreutils ];
      script = ''
        set -uo pipefail
        # MONITOR_UNIT is set by systemd for OnFailure= activations: buzz-relay-backup.service (the event
        # log) or a buzz-relay-backup-<database>.service (backup.extraDatabases).
        unit="''${MONITOR_UNIT:-buzz-relay-backup.service}"
        msg="maxplayer relay NIGHTLY BACKUP FAILED at $(date -u +%Y%m%dT%H%M%SZ) on $(uname -n) — $unit wrote no Postgres dump to ${cfg.backup.destination}. Off-box durable state is now STALE; investigate: journalctl -u $unit"
        # Floor: an emerg-priority journal line, unmissable even with no external pager wired.
        printf '%s\n' "$msg" | ${pkgs.systemd}/bin/systemd-cat -t buzz-relay-backup-alert -p emerg || printf '%s\n' "$msg" >&2
        # Real out-of-band pager (host-supplied via backup.alertCommand; empty default = journal-only).
        ${cfg.backup.alertCommand}
      '';
    };

    systemd.timers.buzz-relay-backup = {
      wantedBy = [ "timers.target" ];
      timerConfig = {
        OnCalendar = cfg.backup.schedule;
        Persistent = true;
      };
    };
  };
}
