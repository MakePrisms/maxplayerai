# Supply a directory with current verified definitions. Never copy updater
# state or credentials into the store.
{ nixpkgs, database }:
let
  db = builtins.path {
    path = database;
    name = "scanner-smoke-definitions";
    filter = path: type: type == "regular" && builtins.elem (baseNameOf path)
      [ "main.cvd" "daily.cvd" "daily.cld" "bytecode.cvd" ];
  };
in (nixpkgs.lib.nixosSystem {
  system = "x86_64-linux";
  modules = [
    (nixpkgs + "/nixos/modules/virtualisation/qemu-vm.nix")
    ../reviewer.nix
    ({ pkgs, lib, ... }: {
      system.stateVersion = "26.05";
      networking.useDHCP = lib.mkForce false;
      networking.dhcpcd.enable = lib.mkForce false;
      networking.hostName = "scan-smoke";
      virtualisation = {
        graphics = false;
        memorySize = 4096;
        cores = 2;
        diskSize = 2048;
        qemu.networkingOptions = lib.mkForce [ "-nic none" ];
      };
      services.maxplayer.reviewer = {
        enable = true;
        package = pkgs.coreutils;
        relayUrl = "wss://unused.invalid";
        signerFile = "/run/unused-signer";
        providerKeyFile = "/run/unused-provider";
        deliveryMalware = true;
      };
      systemd.services.maxplayer-reviewer.wantedBy = lib.mkForce [];
      # Replace only the network transfer. Run the real timestamp hook,
      # ownership controls, supervisor, clamd and systemd restrictions.
      systemd.services.mp-av-update.serviceConfig.ExecStart = lib.mkForce
        (pkgs.writeShellScript "stage-database" ''
          ${pkgs.coreutils}/bin/install -m 0640 ${db}/* /var/lib/mp-av-update/
        '');
      # This disposable VM receives only public definitions and two
      # synthetic controls. Keep production scanner output disabled.
      systemd.services.mp-av.serviceConfig = {
        StandardOutput = lib.mkForce "journal+console";
        StandardError = lib.mkForce "journal+console";
      };
      systemd.services.mp-av-update.serviceConfig.StandardError = "journal+console";
      systemd.services.scan-probe = {
        wantedBy = [ "multi-user.target" ];
        after = [ "mp-av.service" ];
        serviceConfig = {
          User = "nobody";
          SupplementaryGroups = [ "mp-av" ];
          Type = "oneshot";
          TimeoutStartSec = 740;
          StandardOutput = "journal+console";
          StandardError = "journal+console";
        };
        unitConfig = { SuccessAction = "poweroff"; FailureAction = "poweroff"; };
        script = ''
          set -eu
          test ! -w /var/lib/mp-av-update
          test ! -r /run/mp-av/private
          ${pkgs.python3}/bin/python3 -I - <<'PY'
          import json, socket, time, struct
          from pathlib import Path
          path = "/run/mp-av/scanner.sock"
          for _ in range(680):
              if Path(path).is_socket():
                  break
              time.sleep(1)
          generation = json.loads(Path("/run/mp-av/loaded.json").read_text())
          def scan(data):
              with socket.socket(socket.AF_UNIX) as s:
                  s.settimeout(20)
                  s.connect(path)
                  s.sendall(b"zINSTREAM\0" + struct.pack(">I",len(data)) + data + bytes(4))
                  return s.recv(1024)
          assert scan(b"ordinary text") == b"stream: OK\0"
          control = b"X5O!P%@AP[4" + br"\PZX54(P^)7CC)7}$EICAR-STANDARD-ANTIVIRUS-TEST-FILE!$H+H*"
          assert scan(control).endswith(b" FOUND\0")
          print("MP-AV-VM-PASS", generation["engine"])
          PY
        '';
      };
    })
  ];
}).config.system.build.vm
