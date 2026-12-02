# Planned-maintenance signal for the relay vhost: tells clients a relay outage is planned, not a crash.
#
# Operator flow (docs/DEPLOYMENT.md "Deploying the relay"):
#   maxplayer-maintenance on 20 "relay upgrade"   # before the switch / reboot
#   nixos-rebuild switch ...
#   maxplayer-maintenance off                     # after the post-switch checks
#
# The flag is <stateDir>/active.json, outside the Nix store, so turning it on is a file write rather
# than a deploy. It does not block traffic: nginx keeps proxying, and only when the upstream fails
# (502/504: connection refused or timed out while the relay restarts) does it answer
#   503 Service Unavailable, Retry-After: <retryAfterSeconds>, Content-Type: application/json
# with the flag's JSON instead of a bare 502. Without the flag a failed upstream is still a plain 502,
# so an unplanned crash keeps looking like one. GET /maintenance.json returns the flag (200) or 404 at
# any time, so clients can tell "planned" from "crashed" while the relay is still up.
#
# Every flag carries an "until"; a minutely timer removes it once that has passed (and after boot), so
# a forgotten flag cannot mask a later real crash. A whole-box reboot takes nginx down too: for that
# part of the window clients see a refused connection, not this 503.
#
# Already-open websocket connections are not covered: they drop when the relay restarts and see the
# 503 on reconnect.
{
  config,
  lib,
  pkgs,
  ...
}:
let
  cfg = config.services.maxplayer.maintenance;
  cli = pkgs.writeShellApplication {
    name = "maxplayer-maintenance";
    runtimeInputs = [
      pkgs.coreutils
      pkgs.jq
    ];
    text = ''
      : "''${MAXPLAYER_MAINTENANCE_DIR:=${lib.escapeShellArg cfg.stateDir}}"
      MAXPLAYER_MAINTENANCE_RETRY_AFTER=${toString cfg.retryAfterSeconds}
      MAXPLAYER_MAINTENANCE_MAX_MINUTES=${toString cfg.maxMinutes}
    ''
    + builtins.readFile ./maxplayer-maintenance.sh;
  };
in
{
  options.services.maxplayer.maintenance = {
    enable = lib.mkEnableOption "the planned-maintenance signal (maxplayer-maintenance + nginx 503)";
    virtualHost = lib.mkOption {
      type = lib.types.str;
      example = "relay.maxplayer.ai";
      description = "The nginx virtual host (services.nginx.virtualHosts.<name>) that proxies the relay.";
    };
    stateDir = lib.mkOption {
      type = lib.types.str;
      default = "/var/lib/maxplayer-maintenance";
      description = "Directory holding the flag file active.json. Root-owned, world-readable (nginx reads it).";
    };
    retryAfterSeconds = lib.mkOption {
      type = lib.types.ints.positive;
      default = 30;
      description = "Retry-After sent with the maintenance 503: how soon a client should try again.";
    };
    package = lib.mkOption {
      type = lib.types.package;
      readOnly = true;
      default = cli;
      description = "The maxplayer-maintenance CLI (installed system-wide; exposed for the flake check).";
    };
    maxMinutes = lib.mkOption {
      type = lib.types.ints.positive;
      default = 240;
      description = "Longest window maxplayer-maintenance on accepts.";
    };
  };

  config = lib.mkIf cfg.enable {
    environment.systemPackages = [ cli ];

    systemd.tmpfiles.rules = [ "d ${cfg.stateDir} 0755 root root -" ];

    systemd.services.maxplayer-maintenance-expire = {
      description = "Remove an expired planned-maintenance flag";
      serviceConfig = {
        Type = "oneshot";
        ExecStart = "${lib.getExe cli} expire";
      };
    };
    systemd.timers.maxplayer-maintenance-expire = {
      wantedBy = [ "timers.target" ];
      timerConfig = {
        OnBootSec = "1min";
        OnCalendar = "minutely";
        AccuracySec = "5s";
      };
    };

    services.nginx.virtualHosts.${cfg.virtualHost} = {
      # Server level, so every location inherits it (none sets its own error_page). Only errors nginx
      # itself generates for a failed upstream reach it: proxy_intercept_errors is off, so a 502/503
      # the relay sends on purpose passes through unchanged. A URI target, not a named location: the
      # internal redirect turns POST/PUT (git push, uploads) into GET, which the static file needs.
      extraConfig = ''
        error_page 502 504 =503 /.maxplayer-maintenance;
      '';
      locations."= /.maxplayer-maintenance".extraConfig = ''
        internal;
        root ${cfg.stateDir};
        default_type application/json;
        add_header Retry-After ${toString cfg.retryAfterSeconds} always;
        add_header Cache-Control "no-store" always;
        try_files /active.json @maxplayer_bad_gateway;
      '';
      # No flag: the plain 502 an unplanned outage has always produced, without Retry-After.
      locations."@maxplayer_bad_gateway".extraConfig = ''
        return 502;
      '';
      locations."= /maintenance.json".extraConfig = ''
        root ${cfg.stateDir};
        default_type application/json;
        add_header Cache-Control "no-store" always;
        add_header Access-Control-Allow-Origin "*" always;
        try_files /active.json =404;
      '';
    };
  };
}
