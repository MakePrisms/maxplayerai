# Read-only relay reports: `services.maxplayer.relay.reports`. Each reader is one SSH public key that
# can do exactly one thing on the box: read a view in the `reports` schema of the relay database, as
# CSV. The views live in ./relay-reports.sql (aggregates and team metadata, never message content).
#
#   ssh reports_<name>@<relay host>            # list the reports this reader can read
#   ssh reports_<name>@<relay host> <report>   # e.g. team_messages
#
# Layers, each enforced on the box rather than by the reader:
# - sshd: the key is `restrict`ed (no pty, no forwarding of any kind) and bound to a forced command
#   that accepts only `list` or a bare view name, so no SQL, psql meta-command or shell reaches the box.
# - Postgres: the reader's role (`reports_<name>`, peer auth as the same-named system user) holds
#   USAGE on schema `reports` and SELECT on its views, nothing else; sessions are read-only with a
#   statement timeout. Views run with the owner's (`buzz`) rights, so no base-table grant exists.
# - Lifecycle: `buzz-relay-reports` drops and recreates the schema plus every current reader's grants
#   in one transaction after each relay start, so a reader removed here loses its grants on the next
#   switch. The relay drops the schema before its own migrations run (ExecStartPre), so a buzz migration
#   never trips over a view that depends on a column it changes.
{
  config,
  lib,
  pkgs,
  ...
}:

let
  relay = config.services.maxplayer.relay;
  cfg = relay.reports;
  pg = config.services.postgresql.package;
  roleOf = name: "reports_${name}";
  roles = map roleOf (lib.attrNames cfg.readers);
  db = lib.escapeShellArg relay.database;

  # The forced SSH command. `[[ =~ ]]` anchors on the whole string (a newline cannot smuggle a second
  # line past it), and the only SQL that can run is one of the two fixed statements below.
  reportCommand = pkgs.writeShellScript "maxplayer-relay-report" ''
    set -eu
    request="''${SSH_ORIGINAL_COMMAND:-list}"
    if [[ "$request" == list ]]; then
      sql="SELECT table_name AS report FROM information_schema.views WHERE table_schema = 'reports' ORDER BY 1"
    elif [[ "$request" =~ ^[a-z][a-z0-9_]{0,62}$ ]]; then
      sql="SELECT * FROM reports.\"$request\""
    else
      echo "usage: ssh <reader>@<relay> [list | <report>]" >&2
      exit 2
    fi
    export PGOPTIONS="-c default_transaction_read_only=on -c statement_timeout=${toString cfg.statementTimeoutSeconds}s"
    exec ${pg}/bin/psql -X -q --csv -v ON_ERROR_STOP=1 -d ${db} -c "$sql"
  '';

  grantArgs = lib.concatMapStringsSep " " (
    role:
    lib.escapeShellArgs [
      "-c"
      "GRANT USAGE ON SCHEMA reports TO \"${role}\""
      "-c"
      "GRANT SELECT ON ALL TABLES IN SCHEMA reports TO \"${role}\""
    ]
  ) roles;
in
{
  options.services.maxplayer.relay.reports = {
    readers = lib.mkOption {
      type = lib.types.attrsOf lib.types.str;
      default = { };
      example = {
        maxie = "ssh-ed25519 AAAA... maxie-relay-reports";
      };
      description = ''
        Report readers: name -> one SSH public key. Each gets the system user and Postgres role
        `reports_<name>` and can only read the views in nix/relay-reports.sql through the forced
        command. Use a key made for this alone, so revoking it touches nothing else. Removing an entry
        removes the user and, at the next switch, the role's grants (the empty role itself stays).
      '';
    };

    statementTimeoutSeconds = lib.mkOption {
      type = lib.types.ints.positive;
      default = 60;
      description = "statement_timeout for report reads, so a slow view cannot hold a connection.";
    };
  };

  config = lib.mkIf relay.enable (
    lib.mkMerge [
      {
        # Always, even with no readers: a migration must never see a view depending on its columns,
        # and dropping on every start also clears the grants of readers removed since. "-": a failed
        # drop must not keep the relay down; a migration that then trips on a view fails loudly itself.
        systemd.services.buzz-relay.serviceConfig.ExecStartPre = [
          "-${pg}/bin/psql -X -q -v ON_ERROR_STOP=1 -d ${db} -c 'DROP SCHEMA IF EXISTS reports CASCADE'"
        ];
      }

      (lib.mkIf (cfg.readers != { }) {
        assertions = lib.mapAttrsToList (name: key: {
          assertion =
            builtins.match "[a-z][a-z0-9_]{0,40}" name != null
            &&
              builtins.match "(ssh-ed25519|ecdsa-sha2-nistp256|ssh-rsa) [A-Za-z0-9+/=]+( [^\"\n]*)?" key != null;
          message = "services.maxplayer.relay.reports.readers.${name}: name must match [a-z][a-z0-9_]{0,40} and the value must be one SSH public key line without options";
        }) cfg.readers;

        users.groups.relay-reports = { };
        users.users = lib.mapAttrs' (
          name: key:
          lib.nameValuePair (roleOf name) {
            isSystemUser = true;
            group = "relay-reports";
            description = "maxplayer relay reports reader (${name})";
            home = "/var/empty";
            # sshd runs the forced command through the login shell, so this cannot be nologin.
            useDefaultShell = true;
            openssh.authorizedKeys.keys = [ ''restrict,command="${reportCommand}" ${key}'' ];
          }
        ) cfg.readers;

        services.postgresql.ensureUsers = map (role: {
          name = role;
          ensureClauses.connection_limit = 2;
        }) roles;

        systemd.services.buzz-relay-reports = {
          description = "maxplayer relay reports — recreate the report views and reader grants";
          wantedBy = [ "buzz-relay.service" ];
          partOf = [ "buzz-relay.service" ];
          # postgresql.target includes postgresql-setup, which creates the reader roles.
          after = [
            "buzz-relay.service"
            "postgresql.target"
          ];
          requires = [ "postgresql.target" ];
          path = [
            pkgs.curl
            pg
          ];
          serviceConfig = {
            Type = "oneshot";
            RemainAfterExit = true;
            User = relay.user;
            Group = relay.group;
          };
          script = ''
            # The relay runs its migrations before it binds the health port: wait for it, so the views
            # are never created mid-migration.
            for i in $(seq 1 120); do
              curl -fsS -o /dev/null http://127.0.0.1:${toString relay.healthPort}/_liveness && break
              if [ "$i" -eq 120 ]; then
                echo "relay not live after 10 min; report views not applied" >&2
                exit 1
              fi
              sleep 5
            done
            psql -X -q -v ON_ERROR_STOP=1 --single-transaction -d ${db} \
              -c 'SET client_min_messages = warning' \
              -c 'DROP SCHEMA IF EXISTS reports CASCADE' \
              -f ${./relay-reports.sql} \
              ${grantArgs}
            echo "report views applied for: ${lib.concatStringsSep ", " roles}"
          '';
        };
      })
    ]
  );
}
