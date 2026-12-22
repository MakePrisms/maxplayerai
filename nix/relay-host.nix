# Deployment host config for the launch relay — the concrete box that `nixosModules.relay` is designed to be
# imported into. Deploy a CI-built `relay-v*` tag (runbook: docs/DEPLOYMENT.md "Deploying the relay"); do NOT
# use `--build-host` on this box by default — it compiles the Rust packages here (~2 h on the t3.small):
#
#   nixos-rebuild switch --flake github:MakePrisms/maxplayerai/relay-vN#relay
#
# Target: AWS EC2 t3.small-class (x86_64, 2 vCPU / 2 GB), first booted from a NixOS 26.05 x86_64 AMI. The AMI
# is only the bootstrap — after the first switch the running system is whatever this flake's nixpkgs (26.05)
# builds.
#
# D-Bus: the box has run the classic dbus-daemon since it converged to 25.11. NixOS 26.05 changed the default to
# dbus-broker, and changing `services.dbus.implementation` is a switch inhibitor (switch-to-configuration
# refuses it), on top of the history below. `services.dbus.implementation = "dbus"` further down keeps the
# daemon the live box already runs, so the 25.11 -> 26.05 move activates in place with no bus swap.
#
# History, for a FRESH 26.05 AMI only: the AMI runs dbus-broker, so the first switch onto the classic daemon
# stops the very bus `switch-to-configuration` is talking to and spins at 100% CPU on "Transport endpoint is not
# connected". It exited 0 while /run/current-system still pointed at the old generation — a green deploy that
# changed nothing. The profile and GRUB are already correct at that point, so `reboot` activates the new
# generation cleanly. Verify a switch actually took by comparing, never by exit code:
#   readlink -f /run/current-system   # must equal /nix/var/nix/profiles/system
#
# Secrets are referenced by PATH only; gudnuf places the material on the box. Nothing here is a credential.
{
  config,
  lib,
  pkgs,
  modulesPath,
  ...
}:

{
  # Bootloader, root-growth, SSH host keys, cloud-init. gudnuf's SSH key arrives via the instance's
  # authorized_keys (EC2 injects it), so `root@34.225.223.145` works for the deploy out of the box.
  imports = [ "${modulesPath}/virtualisation/amazon-image.nix" ];

  # Deploy/relay access (#399): petar's + jbojcic's keys alongside gudnuf's EC2-injected one. PUBLIC
  # keys (safe in-repo); root because the deploy runs as root (nixos-rebuild --target-host root@).
  # Ships in the PR gudnuf deploys, so his review of the grant is inherent.
  users.users.root.openssh.authorizedKeys.keys = [
    "ssh-rsa AAAAB3NzaC1yc2EAAAADAQABAAABAQCoY4sE+HgKK8L2+1oWgnmynmtXCgyv9nNetJNDdmnUOS5YSEurmB/YSqcUdz1BISvM8ibyuwU1HAEJWID6+PpxYm3dPmFxUiKijwqAdVnw9Yb9UZLs8NpDglBDb416M5a+PY1wHtEFr3PwSiTvIllXXu3Xm6nXvMuoxSTYwlXLSy6P74/Bh5JbjNK57/LQ7lKJ9mCjobo4nm1ODlN7LL/DWEvXWEo9YQ8fjUaEigGz68zQe/tIGHItGB7xNFnOelp1QGr4zdcEvc0Fjs5WmqCgrkEQ6aJ6QKAY4UEjjGndhwkXZglC/ZN2AFdIij0Cl0hx+o5daMckVsQo5jB7BBgv pmilic@Petars-MacBook-Pro.local"
    "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAID9ekhrL1FzCFemwd4g7J199V6cM4kf5FCGZ09txRQEV josip@agi.cash"
  ];

  services.maxplayer.relay = {
    enable = true;

    # NIP-11 / RELAY_URL the relay advertises. buzz derives its NIP-11 document from this URL; the old
    # strfry `info.{name,description}` fields have no buzz-module equivalent yet — if a custom relay
    # name matters, wiring it is a buzz-source ask (see relay OPEN ITEMS in the deploy block).
    #
    # NOTE (merge of #402 into the post-rename main): main's strfry module took a `namespaceTag`
    # ("mobee"→"maxplayer", #464/#467) to filter writes by the #t tag. buzz has NO such option — it
    # admits by KIND, not by t tag — so `namespaceTag` is deliberately dropped here rather than
    # carried over. It is not an oversight and it does not weaken acceptance: the t-tag flip is now
    # purely a client-side concern. Setting it would be a nix eval error against the buzz module.
    relayUrl = "wss://relay.maxplayer.ai";

    # Public marketplace posture: allow UNAUTHENTICATED reads so the keyless web observatory and any
    # account-less client can read events (matches skill.md's "readable by anyone without an account").
    # This opens the READ path only — writes stay gated by NIP-42. Wires BUZZ_OPEN_READ=true.
    openRead = true;

    # Writes are limited to relay members (BUZZ_REQUIRE_RELAY_MEMBERSHIP=true). A key becomes a member by
    # linking an email with `maxplayer account link` (the registration service below sends the kind-9030),
    # or by an owner/admin kind-9030 for service keys with no inbox (the reviewer, the team's bot buyers).
    # A non-member write is refused with "restricted: not a relay member"; reads stay open (openRead).
    # Before adding a new service that writes, add its key to the member list first.
    requireRelayMembership = true;

    # Maxplayer Team repos (#1338). Before the first switch with this on: the private service key is a
    # relay member, kind 1059 stays enabled, and
    # `SELECT count(*) FROM private_job_repositories WHERE job_id ~ '0{32}$'` returns 0.
    teamRepos = true;
    webhooks = true;
    # The public Buzz gateway still requires this path; /v1/deliveries can drop wakes.
    # https://github.com/block/buzz/blob/main/docs/push-gateway-deployment.md#relay-configuration
    pushGatewayDeliveryUrl = "https://push.buzz.xyz/v1/deliveries/apns";
    # Graceful shutdown tells connected clients first, naming an announced maintenance window.
    maintenanceFlag = "${config.services.maxplayer.maintenance.stateDir}/active.json";

    # Relay identity key. Referenced by PATH only — gudnuf places a file here containing
    #   BUZZ_RELAY_PRIVATE_KEY=<64-hex>
    # before the first switch. It must PERSIST across reboots (the relay's stable NIP-42/NIP-11
    # identity), so it lives on the root EBS volume, not tmpfs. The preflight refuses to start the
    # relay if this file is missing or empty. Nothing here is a credential; the material is on the box.
    privateKeyFile = "/var/lib/secrets/buzz-relay.env";

    # Relay owner (RELAY_OWNER_PUBKEY), generated by Josip; the secret stays with him. The owner may always
    # write, and is the only key that can grant `admin` or add members by hand. At every start buzz upserts it as
    # `owner` in relay_members (demoting any other owner row to admin). The owner's job here is the
    # one-time grant of `admin` to the registration service's key (kind 9030, role=admin; only an owner
    # may grant admin). Side effects: the kind-9033 workspace icon becomes owner/admin-only (a steward
    # now exists), and, while operatorPubkeys is empty, this key is the break-glass operator for the
    # deployment-admin API below.
    ownerPubkey = "5b7e1904788349f3a9280a9714c6904e6069b6d92194b95eb62d6fd33f20758f";

    # Deployment-admin API (ban, timeout, delete), loopback only. An operator opens
    # `ssh -L 3000:127.0.0.1:3000` to this box and runs scripts/relay-admin on their own machine, which
    # signs each request there (NIP-98) and sends it through the tunnel; no operator secret lives on the
    # box. Runbook: docs/DEPLOYMENT.md "Banning a key". The public vhost refuses /api/admin and the
    # catch-all vhost below drops other Host headers, so only the tunnel or a local process reaches it.
    adminHost = "admin.localhost:3000";
    # Dedicated operator keys (public halves only). Empty: ownerPubkey above is the only operator.
    operatorPubkeys = [ ];

    # Git-CAS + media object store: REAL AWS S3, reached via the box's instance IAM role — no static
    # creds (the module sets BUZZ_S3_ACCESS_KEY/SECRET_KEY empty to select the AWS credential chain →
    # IMDS). The role MUST grant Get/Put/List/DeleteObject on this bucket (buzz's storage_sweep prunes,
    # hence Delete); s3Region MUST match the bucket's real region. buzz-relay runs a FATAL git
    # object-store conformance probe against this bucket at boot, so the bucket must exist and the role
    # be attached BEFORE the first switch (the preflight HeadBuckets it and fails loud otherwise).
    s3Bucket = "maxplayer-relay-media";
    s3Region = "us-east-1";

    # Off-box backup — the Postgres event log only, shipped to S3 by the instance IAM role
    # (maxplayer-relay-backups). The git-CAS + media objects are already in S3 (s3Bucket above),
    # versioned and off-box, so they are not re-dumped. No static credentials on the box; the module
    # mandates a destination + uploadCommand, so there is no "skip backup" here.
    backup = {
      destination = "s3://maxplayer-relay-backup/launch";
      # Invoked once per artifact with $FILE (local path) and $KEY (destination suffix) in env.
      uploadCommand = ''${pkgs.awscli2}/bin/aws s3 cp "$FILE" "$DESTINATION/$KEY"'';
      # null by design: the EC2 instance's IAM role (maxplayer-relay-backups) grants S3 write, so there
      # is no static credentials file on the box.
      environmentFile = null;
    };
  };

  # Read-only report views (nix/relay-reports.nix, views in nix/relay-reports.sql). Each reader key can
  # only run `ssh reports_<name>@34.225.223.145 [list | <report>]`; PUBLIC keys, made for this alone.
  services.maxplayer.relay.reports.readers = {
    maxie = "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIBTPYaiU9231LLmBAqg/52agZYdBcVzfG4egeD49ILYv maxie-relay-reports";
  };

  # Provision both raw secret files on the target BEFORE enabling the reviewer.
  # Missing credentials fail only this service; they do not stop the relay.
  services.maxplayer.reviewer = {
    enable = true;
    relayUrl = config.services.maxplayer.relay.relayUrl;
    # Existing reviewer key, reused as the shared private-content service identity.
    # Preserve the deployed signer at this path; do not generate or replace its key.
    signerFile = "/var/lib/secrets/maxplayer-reviewer-signing-key";
    providerKeyFile = "/var/lib/secrets/typesafe-api-key";
  };

  # Email registration service (nix/registration.nix): 127.0.0.1:3100 behind nginx `/account/`, its own
  # Postgres database + role, dumped with every buzz-relay-backup run. Provision the three secret files
  # (/var/lib/secrets/maxplayer-registration-{admin-key,resend-key,resend-webhook}, mode 0600) before the
  # switch; a missing one fails only this unit. The service's admin key must then be granted `admin` on
  # the relay by the owner key above (one kind-9030; runbook in crates/maxplayer-registration/README.md).
  services.maxplayer.registration = {
    enable = true;
    # The relay's own signing pubkey (signer of the kind-13534 member list). From the live relay's NIP-11
    # document, top-level "self" (NIP-11 `pubkey` is null on buzz; `self` is the relay keypair, derived
    # from BUZZ_RELAY_PRIVATE_KEY in /var/lib/secrets/buzz-relay.env).
    relayPubkey = "5fda3774ed565fd500ae7e4289f839a0f06dc2aee4cc19a1acf783b77bfe73ec";
    # Team invite links (#1360). Secret generated on this box by Josip, 2026-11-21; its pubkey
    # 632471e9… is maxplayer_team::INVITE_PUBKEY and was made a relay member (owner kind 9030).
    inviteKeyFile = "/var/lib/secrets/maxplayer-team-invite-key";
    # `maxplayer report` triage (docs/specs/maxplayer-report.md §6-§7): the keys allowed to list filed
    # reports and set their status. d9485b95… is maxie's dedicated triage key (generated on the maxie
    # VPS 2026-12-18, used only by the report-fetch automation; not the buyer key). Empty = the triage
    # routes answer 503 while filing still works.
    settings.reports.triage_pubkeys = [ "d9485b9539b1b78c2fb9fabe11452b38d77d4465344e5397c828c992733f64f0" ];
  };

  # The relay binds 127.0.0.1:3000 (loopback, no public bind), so something must terminate TLS and proxy
  # wss -> the relay or it is unreachable. This is the batteries-included default, and it deliberately
  # reuses the existing nginx + ACME cert for relay.maxplayer.ai across the strfry->buzz swap — only the
  # upstream port changes (7777 -> 3000), so there is no cert re-issue or TLS cutover. Public domain
  # relay.maxplayer.ai, ACME contact below. If TLS is terminated elsewhere (Cloudflare, an ALB), drop
  # this nginx/acme/firewall trio and point that proxy at 127.0.0.1:3000 instead.
  services.nginx = {
    enable = true;
    recommendedProxySettings = true; # sets X-Forwarded-For, which the relay reads as realIpHeader.
    recommendedTlsSettings = true;
    # No per-request access log (Bob, 29 Oct 2026): nginx's default would write every client IP,
    # path and user agent to /var/log/nginx/access.log and keep ~6 months of it (NixOS logrotate:
    # weekly, 26 rotations). Errors still go to the journal via logError.
    commonHttpConfig = ''
      access_log off;
    '';
    virtualHosts."relay.maxplayer.ai" = {
      # DNS: relay.maxplayer.ai → 34.225.223.145 (live); ACME issues on first switch.
      enableACME = true;
      forceSSL = true;
      # TEMPORARY (nginx2root, 18 Nov 2026): HTTP/2 off until nixpkgs ships nginx >= 1.31.9 or a
      # backport. CVE-2026-123007 (any h2 server) and CVE-2026-123633 (h2 + proxied upstream) are
      # pre-auth RCEs in the nginx worker and both need h2; our pin ships 1.30.6. Nothing here needs h2:
      # websocket upgrades are HTTP/1.1, and git smart-HTTP and uploads work on h1. Re-enable (drop this
      # line) in the same change that bumps nginx past the fix.
      # https://xint.io/blog/nginx2root-remote-code-execution
      http2 = false;
      locations."/" = {
        proxyPass = "http://127.0.0.1:3000";
        proxyWebsockets = true;
      };

      # The deployment-admin API is loopback only (services.maxplayer.relay.adminHost). buzz already
      # refuses it here (Host is $host, which never matches "admin.localhost:3000"); this keeps it from
      # depending on that one check. Matched on the normalized URI, so //api/admin and %-encoded forms
      # land here too. ^~ stops the regex locations below from taking a match.
      locations."^~ /api/admin" = {
        return = "404";
      };

      # Large-body paths. Git's shared relay upload default is 1 GiB; keep
      # nginx slightly above it (1056m) so authenticated relay quota rejection
      # is authoritative and observable. Media retains its existing 512m cap.
      # Scope these allowances to upload routes, never the entire vhost.
      #
      # proxy_request_buffering off is the load-bearing line, not the cap: without it nginx buffers
      # the whole pack to disk before the relay sees a byte.
      #
      # Regex locations must re-declare proxyPass — Nix does not inherit it from locations."/", and a
      # regex location outranks the "/" prefix match, so omitting it would stop proxying these paths
      # entirely. Both blocks keep proxyPass so recommendedProxySettings still injects the
      # proxy_set_header lines the relay reads as realIpHeader.
      locations."~ ^/git/" = {
        proxyPass = "http://127.0.0.1:3000";
        extraConfig = ''
          client_max_body_size 1056m;
          proxy_request_buffering off;
          proxy_read_timeout 3600s;
          proxy_send_timeout 3600s;
        '';
      };
      # Matches the relay's two upload routes exactly (see upload_route_mode in
      # crates/buzz/crates/buzz-relay/src/api/media.rs): /upload and the legacy /media/upload.
      locations."~ ^/(upload|media/upload)$" = {
        proxyPass = "http://127.0.0.1:3000";
        extraConfig = ''
          client_max_body_size 512m;
          proxy_request_buffering off;
          proxy_read_timeout 3600s;
        '';
      };
    };
  };

  # Catch-all: a request whose Host is not relay.maxplayer.ai (a bare IP, a forged name, no Host at all)
  # is closed without a response (444), and a TLS handshake for another SNI name is refused, so the only
  # names nginx proxies to the relay are the ones above. Without this, relay.maxplayer.ai would be the
  # implicit default server for every Host.
  services.nginx.virtualHosts."_" = {
    default = true;
    rejectSSL = true;
    locations."/".return = "444";
  };

  # Planned-maintenance signal (nix/maintenance.nix): `maxplayer-maintenance on <minutes> "<reason>"` before
  # a switch or reboot makes a failed upstream answer 503 + Retry-After + JSON instead of a bare 502, and
  # serves the flag at https://relay.maxplayer.ai/maintenance.json. Runbook: docs/DEPLOYMENT.md.
  services.maxplayer.maintenance = {
    enable = true;
    virtualHost = "relay.maxplayer.ai";
  };

  security.acme = {
    acceptTerms = true;
    defaults.email = "contact@agi.cash";
  };

  # Keep the boot path the 25.11 box already boots with, so the 26.05 move changes nothing that is only
  # exercised at the next (possibly unattended) reboot: the 6.12 LTS kernel line and the scripted stage 1.
  # 26.05 defaults to kernel 6.18 and a systemd initrd; move to those in a separate change with a planned,
  # watched reboot and an EBS snapshot. The scripted stage 1 is removed in 26.11, so this must go before then.
  boot.kernelPackages = pkgs.linuxPackages_6_12;
  boot.initrd.systemd.enable = false;

  # nginx2root (18 Nov 2026): the published chain goes from the nginx worker to root through a kernel SCTP
  # bug. Nothing on this host uses SCTP. The blacklist stops alias autoload (an unprivileged
  # socket(..., IPPROTO_SCTP) is how the module gets pulled in); the install line also refuses an explicit
  # `modprobe sctp`. Both take effect on switch for future loads; neither unloads a module that is already
  # loaded (check `lsmod | grep sctp`). Keep this after the nginx fix too: it is defence in depth.
  boot.blacklistedKernelModules = [ "sctp" ];
  boot.extraModprobeConfig = ''
    install sctp ${pkgs.coreutils}/bin/false
  '';

  networking.firewall.allowedTCPPorts = [
    80
    443
  ];

  # Time-bound the systemd journal so server logs have a real retention period (privacy policy). Left on
  # defaults it is persistent and only size-capped (10% of the filesystem, max 4G): on 4 Nov 2026 the live
  # box held 3.2G going back to its first boot on 3 Aug, including nginx error lines with `client: <ip>`.
  # MaxRetentionSec drops journal files whose entries are all older than this, so entries can outlive it by
  # up to one journal file's span; MaxFileSec bounds that span to a day.
  services.journald.extraConfig = ''
    MaxRetentionSec=30day
    MaxFileSec=1day
  '';

  # Prebuilt relay systems from CI (.github/workflows/relay-build.yml pushes each `relay-v*` tag's closure).
  # Merged with the NixOS default cache.nixos.org entry, not replacing it. Public key only; the push token
  # lives in the repo's Actions secrets. A path missing from the cache still builds locally.
  nix.settings.substituters = [ "https://maxplayer.cachix.org" ];
  nix.settings.trusted-public-keys = [ "maxplayer.cachix.org-1:kagbHiSvJhLPUX6cKTnXM3IiM5rMcYpaJaj9phmOBEQ=" ];

  # A t3.small has 2 GB and no swap, but a deploy of an unbuilt commit (or `--build-host`) builds this box's own closure ON the box:
  # the coordinating `nix` process alone peaked at 1.57 GB RSS and was OOM-killed, taking the deploy with it
  # (ssh exit 255). Swap is what makes the box able to build itself. 4 GB on a 59 GB root volume is free real
  # estate; without it every future switch is a coin flip against the OOM killer.
  swapDevices = [
    {
      device = "/var/lib/swapfile";
      size = 4096; # MiB
    }
  ];

  # Default is 60 — too eager to page out a live relay's LMDB working set. Swap here is headroom for build
  # spikes, not a place to keep the running relay, so only lean on it under real pressure.
  boot.kernel.sysctl."vm.swappiness" = 10;

  # Keep the classic dbus-daemon the live box has run since 25.11 (see the header). 26.05 defaults to
  # dbus-broker and treats a change of implementation as a switch inhibitor.
  services.dbus.implementation = "dbus";

  # The release this box's stateful defaults (Postgres data dir, ACME state, ...) were first created under.
  # Deliberately NOT bumped with the nixpkgs move to 26.05: stateVersion records when the state was created,
  # and raising it can silently change data-format defaults. Leave it at 25.11.
  system.stateVersion = "25.11";
}
