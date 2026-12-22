# `maxplayer-deploy relay-vN`: the relay box's one-command deploy (nix/maxplayer-deploy.sh; runbook:
# docs/DEPLOYMENT.md "Deploying the relay").
#
# The system also carries /etc/maxplayer/release.json: the commit it was built from and the SHA-256 of
# every database migration in it. The command compares the running system's file with the target's, so
# it can name the deployed commit and stop before an upgrade that adds migrations.
{
  config,
  lib,
  pkgs,
  ...
}:
let
  cfg = config.services.maxplayer.deploy;
  migrationList = lib.concatLists (
    lib.mapAttrsToList (
      name: dir:
      map (file: "${name}/${file} ${builtins.hashFile "sha256" (dir + "/${file}")}") (
        lib.filter (lib.hasSuffix ".sql") (lib.attrNames (builtins.readDir dir))
      )
    ) cfg.migrations
  );
  cli = pkgs.writeShellApplication {
    name = "maxplayer-deploy";
    # nix, nixos-rebuild, systemctl and curl come from the system PATH: they must be the running
    # system's own, and the test replaces them.
    runtimeInputs = [
      pkgs.coreutils
      pkgs.gawk
      pkgs.jq
      pkgs.util-linux # flock
      config.services.maxplayer.maintenance.package
    ];
    text = ''
      repo=${lib.escapeShellArg cfg.repository}
      host=${lib.escapeShellArg cfg.host}
      services=(${lib.escapeShellArgs cfg.services})
      backups=(${lib.escapeShellArgs cfg.backupUnits})
      health_paths=(${lib.escapeShellArgs cfg.healthPaths})
    ''
    + builtins.readFile ./maxplayer-deploy.sh;
  };
in
{
  options.services.maxplayer.deploy = {
    enable = lib.mkEnableOption "the maxplayer-deploy command";
    repository = lib.mkOption {
      type = lib.types.str;
      default = "MakePrisms/maxplayerai";
      description = "GitHub owner/name that holds the relay-v* tags.";
    };
    revision = lib.mkOption {
      type = lib.types.nullOr lib.types.str;
      default = null;
      description = "Commit this system is built from (null for a dirty tree).";
    };
    migrations = lib.mkOption {
      type = lib.types.attrsOf lib.types.path;
      default = { };
      description = "Database name -> directory of the *.sql migrations its service applies at start.";
    };
    host = lib.mkOption {
      type = lib.types.str;
      example = "relay.maxplayer.ai";
      description = "The public virtual host the health checks ask for (always on this box, 127.0.0.1).";
    };
    healthPaths = lib.mkOption {
      type = lib.types.listOf lib.types.str;
      default = [ "/health" ];
      description = "Paths on `host` that must answer 200 after a deploy.";
    };
    services = lib.mkOption {
      type = lib.types.listOf lib.types.str;
      description = "Units that must be active after a deploy.";
    };
    backupUnits = lib.mkOption {
      type = lib.types.listOf lib.types.str;
      description = "Oneshot backup units that must all succeed before the switch.";
    };
    package = lib.mkOption {
      type = lib.types.package;
      readOnly = true;
      default = cli;
      description = "The maxplayer-deploy command (installed system-wide; exposed for the flake check).";
    };
  };

  config = lib.mkIf cfg.enable {
    environment.systemPackages = [ cli ];
    environment.etc."maxplayer/release.json".text = builtins.toJSON {
      inherit (cfg) revision;
      migrations = migrationList;
    };
  };
}
