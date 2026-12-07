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
# so an unplanned crash keeps looking like one (and a timeout keeps its 504). GET /maintenance.json returns the flag (200) or 404 at
# any time, so clients can tell "planned" from "crashed" while the relay is still up.
#
# Every flag carries an "until"; the expire unit removes it once that has passed (minutely, and once at
# boot before nginx starts), so a forgotten flag cannot mask a later real crash. A whole-box reboot takes nginx down too: for that
# part of the window clients see a refused connection, not this 503.
#
# Already-open Nostr websockets get a "restarting:" NOTICE on a graceful stop when
# services.maxplayer.relay.maintenanceFlag points at this flag (relay-host.nix sets it), then the
# 1012 close; they see this 503 if they reconnect during the window.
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
      pkgs.util-linux # flock
    ];
    text = ''
      : "''${MAXPLAYER_MAINTENANCE_DIR:=${lib.escapeShellArg cfg.stateDir}}"
      MAXPLAYER_MAINTENANCE_RETRY_AFTER=${toString cfg.retryAfterSeconds}
      MAXPLAYER_MAINTENANCE_MAX_MINUTES=${toString cfg.maxMinutes}
    ''
    + builtins.readFile ./maxplayer-maintenance.sh;
  };
  # The error page for one upstream failure status. With the flag it serves the flag as 503 JSON; without
  # it (or when nginx cannot read it) it falls back to the original status, unchanged.
  #  - client_max_body_size 0: nginx re-checks Content-Length here after the error_page redirect, and the
  #    http-level 10m cap would turn a failed large git push or upload into 413.
  #  - error_page 403: an unreadable flag must not become "403 Forbidden"; it means "no usable flag".
  #    Setting any error_page here also stops the server-level 502/504 rule from being inherited.
  maintenanceErrorPage = status: ''
    internal;
    client_max_body_size 0;
    root ${cfg.stateDir};
    default_type application/json;
    add_header Retry-After ${toString cfg.retryAfterSeconds} always;
    add_header Cache-Control "no-store" always;
    add_header X-Content-Type-Options "nosniff" always;
    add_header Access-Control-Allow-Origin "*" always;
    add_header Access-Control-Expose-Headers "Retry-After" always;
    error_page 403 @maxplayer_${status};
    try_files /active.json @maxplayer_${status};
  '';
  # The fallbacks. "error_page 599" is a placeholder that only stops the server-level rule from being
  # inherited (with recursive_error_pages on, an inherited rule would loop the status straight back).
  fallback = status: ''
    error_page 599 /.maxplayer-unused;
    return ${status};
  '';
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

    # Minutely via the timer, and once at boot BEFORE nginx starts: after a reboot that outlasted the
    # window, nginx must never serve the stale flag (the timer's first run would be a minute later).
    systemd.services.maxplayer-maintenance-expire = {
      description = "Remove an expired planned-maintenance flag";
      wantedBy = [ "nginx.service" ];
      before = [ "nginx.service" ];
      after = [ "systemd-tmpfiles-setup.service" ];
      serviceConfig = {
        Type = "oneshot";
        ExecStart = "${lib.getExe cli} expire";
        ProtectSystem = "strict";
        # "-": a missing state dir must not fail the unit (and with it nginx's start ordering).
        ReadWritePaths = [ "-${cfg.stateDir}" ];
        TimeoutStartSec = "15s";
        ProtectHome = true;
        PrivateTmp = true;
        PrivateNetwork = true;
        NoNewPrivileges = true;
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
      # itself generates for a failed upstream reach it: proxy_intercept_errors is off, so a 502/503/504
      # the relay sends on purpose passes through unchanged. URI targets, not named locations: the
      # internal redirect turns POST/PUT (git push, uploads) into GET, which the static file needs.
      # 502 and 504 get separate pages so that, without a flag, each keeps its own status.
      # recursive_error_pages: the 403 rule inside those pages is an error page within an error page.
      extraConfig = ''
        recursive_error_pages on;
        error_page 502 =503 /.maxplayer-maintenance-502;
        error_page 504 =503 /.maxplayer-maintenance-504;
      '';
      locations."= /.maxplayer-maintenance-502".extraConfig = maintenanceErrorPage "502";
      locations."= /.maxplayer-maintenance-504".extraConfig = maintenanceErrorPage "504";
      locations."@maxplayer_502".extraConfig = fallback "502";
      locations."@maxplayer_504".extraConfig = fallback "504";
      # /maintenance.json "no flag": same headers as its 200, so a browser client sees a readable 404
      # (CORS) rather than a network error, and nobody caches it.
      locations."@maxplayer_404".extraConfig = ''
        add_header Cache-Control "no-store" always;
        add_header X-Content-Type-Options "nosniff" always;
        add_header Access-Control-Allow-Origin "*" always;
      ''
      + fallback "404";
      locations."= /maintenance.json".extraConfig = ''
        root ${cfg.stateDir};
        default_type application/json;
        add_header Cache-Control "no-store" always;
        add_header X-Content-Type-Options "nosniff" always;
        add_header Access-Control-Allow-Origin "*" always;
        error_page 403 @maxplayer_404;
        try_files /active.json @maxplayer_404;
      '';
    };
  };
}
