{ config, lib, pkgs, ... }:
let
  cfg = config.services.maxplayer.reviewer;
  scanner = pkgs.callPackage ./reviewer-clamav.nix {};
  supervisor = "${pkgs.python3}/bin/python3 -I ${./reviewer-scanner.py}";
  fresh = pkgs.writeText "mp-freshclam.conf" ''
    DatabaseDirectory /var/lib/mp-av-update
    DatabaseOwner mp-av-update
    DatabaseMirror database.clamav.net
    TestDatabases yes
  '';
  clamd = pkgs.writeText "mp-clamd.conf" ''
    Foreground yes
    LocalSocket /run/mp-av/private/clamd.sock
    LocalSocketMode 600
    DatabaseDirectory /var/lib/mp-av-update
    TemporaryDirectory /tmp
    SelfCheck 0
    StreamMaxLength 32M
    MaxFileSize 32M
    MaxScanSize 128M
    MaxScanTime 120000
    MaxRecursion 16
    MaxFiles 10000
    MaxThreads 1
    AlertExceedsMax yes
    AlertEncrypted yes
    LogClean no
  '';
  common = {
    Group = "mp-av";
    UMask = "0027";
    NoNewPrivileges = true;
    PrivateDevices = true;
    PrivateTmp = true;
    ProtectSystem = "strict";
    ProtectHome = true;
    ProtectKernelTunables = true;
    ProtectControlGroups = true;
    RestrictSUIDSGID = true;
    CapabilityBoundingSet = "";
    MemoryMax = "3G";
    MemorySwapMax = 0;
    CPUQuota = "100%";
    TasksMax = 32;
    LimitCORE = 0;
  };
in {
  options.services.maxplayer.reviewer.deliveryMalware =
    lib.mkEnableOption "isolated delivery scanner (experimental)";
  config = lib.mkIf (cfg.enable && cfg.deliveryMalware) {
    users.groups.mp-av = {};
    users.users.mp-av = { isSystemUser = true; group = "mp-av"; };
    users.users.mp-av-update = { isSystemUser = true; group = "mp-av"; };
    systemd.services.maxplayer-reviewer.serviceConfig.SupplementaryGroups = [ "mp-av" ];
    systemd.services.mp-av-update = {
      description = "Verify and update delivery scanner definitions";
      wants = [ "network-online.target" ];
      after = [ "network-online.target" ];
      startAt = "hourly";
      serviceConfig = common // {
        User = "mp-av-update";
        StateDirectory = "mp-av-update";
        StateDirectoryMode = "0750";
        Type = "oneshot";
        TimeoutStartSec = "15min";
        ExecStart = "${scanner}/bin/freshclam --config-file=${fresh}";
        ExecStartPost = "${supervisor} stamp";
      };
    };
    systemd.services.mp-av = {
      description = "Isolated delivery scanner";
      wantedBy = [ "multi-user.target" ];
      wants = [ "mp-av-update.service" ];
      after = [ "mp-av-update.service" ];
      serviceConfig = common // {
        User = "mp-av";
        RuntimeDirectory = "mp-av";
        RuntimeDirectoryMode = "0750";
        ExecStart = "${supervisor} ${scanner}/bin/clamd --config-file=${clamd}";
        Restart = "always";
        RestartSec = "10s";
        PrivateNetwork = true;
        RestrictAddressFamilies = [ "AF_UNIX" ];
        TemporaryFileSystem = [ "/tmp:size=384M,nosuid,nodev,noexec" ];
        StandardOutput = "null";
        StandardError = "null";
      };
    };
  };
}
