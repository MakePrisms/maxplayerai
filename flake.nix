{
  description = "Maxplayer";

  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixos-26.05";
  # Scoped toolchain source for the vendored buzz relay only (rustc >= 1.94, see maxplayer-relay).
  inputs.rust-overlay = {
    url = "github:oxalica/rust-overlay";
    inputs.nixpkgs.follows = "nixpkgs";
  };

  outputs =
    { self, nixpkgs, rust-overlay }:
    let
      supportedSystems = [
        "aarch64-darwin"
        "aarch64-linux"
        "x86_64-darwin"
        "x86_64-linux"
      ];
      forAllSystems = nixpkgs.lib.genAttrs supportedSystems;
    in
    {
      packages = forAllSystems (
        system:
        let
          pkgs = nixpkgs.legacyPackages.${system};

          # rustc 1.96 for the vendored buzz relay: its floor is >= 1.94 (sqlx 0.9),
          # and stock nixpkgs ships an older rustc (25.11: ~1.91; 26.05: 1.95 at the time of the bump). Scoped to the relay package
          # via its own rust-overlay toolchain so the other packages keep stock nixpkgs rust untouched.
          buzzRust =
            (import nixpkgs {
              inherit system;
              overlays = [ rust-overlay.overlays.default ];
            }).rust-bin.stable."1.96.0".default;
          buzzRustPlatform = pkgs.makeRustPlatform {
            cargo = buzzRust;
            rustc = buzzRust;
          };

          # Args common to every `maxplayer` build.
          maxplayerArgs = {
            pname = "maxplayer";
            # From crates/maxplayer/Cargo.toml: `version.workspace = true` inherits root [workspace.package].
            version = let m = builtins.fromTOML (builtins.readFile ./crates/maxplayer/Cargo.toml); in
              if builtins.isString m.package.version then m.package.version
              else (builtins.fromTOML (builtins.readFile ./Cargo.toml)).workspace.package.version;
            src = self;

            # #818: `src = self` is a store copy with no `.git`, so the build script has nothing to
            # read and would stamp `(unknown)` on every nix-built binary. The flake DOES know the
            # commit, so hand it over. `dirtyRev` (`<sha>-dirty`) is deliberately passed through
            # rather than flattened to the clean sha: a binary built from uncommitted work must say
            # so, and `verify-release-version.sh` refuses it on a release.
            MAXPLAYER_BUILD_COMMIT = self.rev or self.dirtyRev or "unknown";

            # Vendor all dependencies hermetically from the committed
            # Cargo.lock. No network access is needed at build time.
            cargoLock.lockFile = ./Cargo.lock;

            # Workspace repo: build/install only the `maxplayer` package (its binary is also `maxplayer`).
            cargoBuildFlags = [
              "-p"
              "maxplayer"
            ];

            # The flake's job is packaging the runnable binary, not running
            # the test suite (some tests are heavy / touch the network).
            doCheck = false;

            meta = {
              description = "MAXPLAYER AI";
              mainProgram = "maxplayer";
            };
          };

          # Fully static buyer binary from any static package set. Links against
          # musl with no ELF interpreter, so the artifact runs on any Linux
          # without nix present — the property a downloaded release needs.
          #
          # Buyer surface only: `acp` is left out, so the seller's
          # agent-execution path is not compiled in.
          buyerStatic =
            staticPkgs:
            staticPkgs.rustPlatform.buildRustPackage (
              maxplayerArgs
              // {
                nativeBuildInputs = [ staticPkgs.pkg-config ];
              }
            );
        in
        {
          default = pkgs.rustPlatform.buildRustPackage (
            maxplayerArgs
            // {
              # Enable the `acp` feature (off by default) so the acp-gated
              # `run` subcommand is compiled in. Default features (wallet)
              # are kept.
              buildFeatures = [ "acp" ];

              nativeBuildInputs = [ pkgs.pkg-config ];
            }
          );

          # The strfry write-policy plugin (crate `maxplayer-relay-write-policy`, binary
          # `maxplayer-write-policy`). A separate derivation, not a `maxplayerArgs` variant: it builds only
          # this one workspace crate — serde/serde_json, no C deps — so it needs neither the `acp`
          # feature nor pkg-config, and must not pull in the egui/sqlite/libgit2 members. Deps still
          # vendor from the one workspace `Cargo.lock`; `-p` keeps the compile to this crate.
          # `lib.getExe` in `nixosModules.relay` resolves `meta.mainProgram`.
          relay-write-policy = pkgs.rustPlatform.buildRustPackage {
            pname = "maxplayer-relay-write-policy";
            # From crates/maxplayer-relay-write-policy/Cargo.toml: `version.workspace = true` inherits root [workspace.package].
            version = let m = builtins.fromTOML (builtins.readFile ./crates/maxplayer-relay-write-policy/Cargo.toml); in
              if builtins.isString m.package.version then m.package.version
              else (builtins.fromTOML (builtins.readFile ./Cargo.toml)).workspace.package.version;
            src = self;
            cargoLock.lockFile = ./Cargo.lock;
            cargoBuildFlags = [
              "-p"
              "maxplayer-relay-write-policy"
            ];
            doCheck = false;
            meta.mainProgram = "maxplayer-write-policy";
          };

          # buzz-derived launch relay (crate `buzz-relay`), built from the in-tree vendored source
          # (PR #402). One binary: events + git + payments, mobee-scoped by a compiled kind allowlist.
          # `--bin buzz-relay` guards against a second maintenance bin the crate may ship.
          #
          # Buzz is vendored as an ISOLATED nested workspace under crates/buzz/ (its OWN Cargo.toml +
          # Cargo.lock, resolver 2 / edition 2021, EXCLUDED from the mp workspace), so build from that
          # subtree with buzz's own lock. Nested isolation leaves the mp lock untouched and sidesteps
          # cross-workspace dep reconciliation.
          #
          # Toolchain = buzzRustPlatform (rustc 1.96): the relay needs >= 1.94 (sqlx 0.9) and
          # stock nixpkgs may lag that floor (25.11 shipped ~1.91). nativeBuildInputs = pkg-config + cmake
          # (cmake builds aws-lc-sys, pulled by buzz's [patch.crates-io] aws-creds fork that the vendor
          # preserves; the relay links aws-lc, so there is no openssl input).
          #
          # cargoHash (FOD vendor) rather than cargoLock.lockFile. The pruned lock has two git sources:
          # the rust-s3 fork behind the aws-creds [patch.crates-io] entry and, since the 2026-11
          # upstream sync, the one launchbadge/sqlx revision every sqlx crate is pinned to.
          # fetchCargoVendor cannot vendor two crates with the same name and version (it failed on a
          # second sqlx-core 0.9.0 from git when only sqlx-sqlite was patched); keep it that way.
          maxplayer-relay = buzzRustPlatform.buildRustPackage {
            pname = "maxplayer-relay";
            # From crates/buzz/crates/buzz-relay/Cargo.toml: it pins its own [package].version, not the nested workspace's.
            version = let m = builtins.fromTOML (builtins.readFile ./crates/buzz/crates/buzz-relay/Cargo.toml); in
              if builtins.isString m.package.version then m.package.version
              else (builtins.fromTOML (builtins.readFile ./crates/buzz/Cargo.toml)).workspace.package.version;
            src = ./crates/buzz;
            # cargoHash of buzz's vendored dep set (crates.io + the rust-s3 and sqlx git sources). Recompute it
            # whenever crates/buzz/Cargo.lock changes: set pkgs.lib.fakeHash, build, copy the reported hash.
            cargoHash = "sha256-73mN5KqpLaHyM+BfwyMz5QY+Ovjmt1LOefuv0d3+nDE=";
            cargoBuildFlags = [
              "-p"
              "buzz-relay"
              "--bin"
              "buzz-relay"
            ];
            doCheck = false;
            nativeBuildInputs = [
              pkgs.pkg-config
              pkgs.cmake
            ];
            meta.mainProgram = "buzz-relay";
          };

          # Email registration service (crate `maxplayer-registration`, email-signup spec v2.12): its OWN
          # cargo workspace with its own Cargo.lock (like maxplayer-mint), so the
          # source is just that subtree and axum/sqlx never touch the root lock. Stock nixpkgs rustc
          # (26.05: 1.95) meets its floor (sqlx 0.9 needs >= 1.94, edition 2024). sqlx uses runtime
          # queries plus the embedded `sqlx::migrate!()` migrator, so the build needs no database.
          # Its integration tests need Postgres (CI runs them), hence doCheck = false here.
          maxplayer-registration = pkgs.rustPlatform.buildRustPackage {
            pname = "maxplayer-registration";
            # From crates/maxplayer-registration/Cargo.toml: its own workspace, so it pins [package].version.
            version = let m = builtins.fromTOML (builtins.readFile ./crates/maxplayer-registration/Cargo.toml); in
              if builtins.isString m.package.version then m.package.version
              else m.workspace.package.version;
            src = ./crates/maxplayer-registration;
            cargoLock.lockFile = ./crates/maxplayer-registration/Cargo.lock;
            doCheck = false;
            meta.mainProgram = "maxplayer-registration";
          };
        }
        // pkgs.lib.optionalAttrs pkgs.stdenv.hostPlatform.isLinux {
          # For the system doing the building.
          buyer-static = buyerStatic pkgs.pkgsStatic;

          # aarch64, cross-built. The wrapper here targets aarch64 and carries
          # an aarch64 musl libc, which is what keeps the C dependencies
          # (bundled SQLite, vendored libgit2) building rather than picking up
          # the host's headers.
          buyer-static-aarch64 = buyerStatic pkgs.pkgsCross.aarch64-multiplatform-musl.pkgsStatic;
        }
      );

      # NixOS module for the launch relay: `services.maxplayer.relay`, the buzz-derived relay (crate
      # `buzz-relay`) — events + git + payments over a compiled, mobee-scoped kind allowlist, born
      # empty. The host repo imports this and supplies hostname/hardware/secrets. Dot-form on purpose:
      # a sibling `nixosModules.runner` (#280) then merges as its own line rather than a conflicting
      # `nixosModules` block.
      nixosModules.relay = import ./nix/relay.nix;
      nixosModules.reviewer = import ./nix/reviewer.nix;
      nixosModules.registration = import ./nix/registration.nix;
      nixosModules.maintenance = import ./nix/maintenance.nix;

      # The launch relay as a deployable box: EC2 t3.small (x86_64) built from `nixosModules.relay`.
      # Deploy from a CI-built tag (.github/workflows/relay-build.yml pushes it to maxplayer.cachix.org,
      # which nix/relay-host.nix trusts): push tag `relay-vN`, wait for the "Relay build" run on it to go
      # green, then on the relay:
      #   nixos-rebuild switch --flake github:MakePrisms/maxplayerai/relay-vN#relay
      # Without a green build for that commit the box compiles it itself (~2 h on the t3.small).
      # `nix/relay-host.nix` carries the human-owned config (identity URL, key path, backup, TLS); the
      # flake-local references (the module + the relay package + its schema) are wired here where
      # `self` is in scope.
      # One deployable configuration `.#relay`, built from the in-tree vendored `buzz-relay` crate.
      # (There is deliberately NO fork-pin fallback config: the raw gudnuf/buzz fork carries the older
      # DVM kinds, not the maxplayer-core set, so it would fail the 3401 verify battery — a path that must
      # never be used should not exist in a runbook. If the vendor PR is not ready, deploy NOTHING; the
      # swap waits and strfry keeps serving — the tag never depended on the swap.)
      nixosConfigurations.relay = nixpkgs.lib.nixosSystem {
        system = "x86_64-linux";
        modules = [
          self.nixosModules.relay
          self.nixosModules.reviewer
          self.nixosModules.registration
          self.nixosModules.maintenance
          ./nix/relay-host.nix
          {
            services.maxplayer.relay.package = self.packages.x86_64-linux.maxplayer-relay;
            services.maxplayer.reviewer.package = self.packages.x86_64-linux.default;
            services.maxplayer.registration.package = self.packages.x86_64-linux.maxplayer-registration;
          }
        ];
      };

      # Planned-maintenance signal (nix/maintenance.nix): the relay box's real generated nginx.conf and
      # the maxplayer-maintenance CLI, exercised in the build sandbox by nix/tests/maintenance.sh.
      # Builds only nginx.conf and the CLI, never the relay packages. CI: the relay-maintenance job.
      checks.x86_64-linux.relay-maintenance =
        let
          pkgs = nixpkgs.legacyPackages.x86_64-linux;
          relay = self.nixosConfigurations.relay.config;
        in
        pkgs.runCommand "relay-maintenance-check"
          {
            nativeBuildInputs = [
              relay.services.nginx.package
              relay.services.maxplayer.maintenance.package
              pkgs.curl
              pkgs.jq
              pkgs.python3
            ];
          }
          ''
            bash ${./nix/tests}/maintenance.sh ${pkgs.lib.escapeShellArg relay.systemd.services.nginx.serviceConfig.ExecStart}
            touch $out
          '';

      # Loopback-only deployment-admin API (services.maxplayer.relay.adminHost): the relay box's real
      # nginx.conf refuses /api/admin and closes foreign Host headers (nix/tests/admin-lockdown.sh), the
      # relay unit pins NIP-98 auth, the module refuses a non-loopback adminHost or a malformed operator
      # key, and scripts/relay-admin defaults to the configured adminHost. Evaluation plus nginx only,
      # never the relay packages. CI: the relay-maintenance job.
      checks.x86_64-linux.relay-admin-lockdown =
        let
          pkgs = nixpkgs.legacyPackages.x86_64-linux;
          lib = pkgs.lib;
          relay = self.nixosConfigurations.relay.config;
          env = relay.systemd.services.buzz-relay.environment;
          adminHost = relay.services.maxplayer.relay.adminHost;
          # Assertion messages that fail for the relay box with `settings` merged into the relay module.
          failedWith =
            settings:
            map (a: a.message) (
              lib.filter (a: !a.assertion)
                (self.nixosConfigurations.relay.extendModules {
                  modules = [ { services.maxplayer.relay = lib.mapAttrs (_: lib.mkForce) settings; } ];
                }).config.assertions
            );
          refused = settings: lib.any (lib.hasPrefix "services.maxplayer.relay.") (failedWith settings);
        in
        assert lib.assertMsg (adminHost == "admin.localhost:3000") "relay-host.nix: adminHost changed; update scripts/relay-admin and docs/DEPLOYMENT.md";
        assert lib.assertMsg (env.BUZZ_ADMIN_HOST == adminHost) "BUZZ_ADMIN_HOST is not adminHost";
        assert lib.assertMsg (env.BUZZ_ADMIN_AUTH == "nip98") "BUZZ_ADMIN_AUTH must be nip98";
        assert lib.assertMsg (!(env ? RELAY_OPERATOR_PUBKEYS) || relay.services.maxplayer.relay.operatorPubkeys != [ ]) "RELAY_OPERATOR_PUBKEYS set without operatorPubkeys";
        assert lib.assertMsg (failedWith { } == [ ]) "the relay box config fails its own assertions";
        assert lib.assertMsg (refused { adminHost = "relay.maxplayer.ai"; }) "a public adminHost was accepted";
        assert lib.assertMsg (refused { adminHost = "admin.example.com:443"; }) "a public adminHost was accepted";
        assert lib.assertMsg (refused { adminHost = "admin.localhost"; }) "an adminHost without a port was accepted";
        assert lib.assertMsg (refused { adminHost = "localhost.evil.example:3000"; }) "a localhost-prefixed public name was accepted";
        assert lib.assertMsg (!refused { adminHost = "localhost:3000"; }) "localhost:3000 was refused";
        assert lib.assertMsg (!refused { adminHost = "a.b.localhost:65535"; }) "a.b.localhost:65535 was refused";
        assert lib.assertMsg (refused { adminHost = "admin.localhost:0"; }) "port 0 was accepted";
        assert lib.assertMsg (refused { adminHost = "admin.localhost:65536"; }) "port 65536 was accepted";
        assert lib.assertMsg (refused { adminHost = "admin.localhost:03000"; }) "a zero-padded port was accepted";
        assert lib.assertMsg (refused { operatorPubkeys = [ "npub1notahexkey" ]; }) "a non-hex operator key was accepted";
        assert lib.assertMsg (refused { operatorPubkeys = [ (lib.toUpper "5b7e1904788349f3a9280a9714c6904e6069b6d92194b95eb62d6fd33f20758f") ]; }) "an upper-case operator key was accepted";
        assert lib.assertMsg (!refused { operatorPubkeys = [ "5b7e1904788349f3a9280a9714c6904e6069b6d92194b95eb62d6fd33f20758f" ]; }) "a valid operator key was refused";
        pkgs.runCommand "relay-admin-lockdown-check"
          {
            nativeBuildInputs = [
              relay.services.nginx.package
              pkgs.curl
              pkgs.python3
            ];
          }
          ''
            grep -qF 'http://${adminHost}' ${./scripts/relay-admin} || {
              echo "scripts/relay-admin does not default to http://${adminHost}" >&2
              exit 1
            }
            bash ${./nix/tests}/admin-lockdown.sh ${lib.escapeShellArg relay.systemd.services.nginx.serviceConfig.ExecStart} ${lib.escapeShellArg adminHost}
            touch $out
          '';

      apps = forAllSystems (system: {
        default = {
          type = "app";
          program = "${self.packages.${system}.default}/bin/maxplayer";
        };
      });

      devShells = forAllSystems (
        system:
        let
          pkgs = nixpkgs.legacyPackages.${system};
        in
        {
          default = pkgs.mkShell {
            packages = with pkgs; [
              cargo
              clippy
              rustc
              rustfmt
              # #709. The declared check set in .maxplayer/checks.toml runs web/app's and
              # web/network's Node suites, and §9.1 runs every declared command inside THIS
              # devshell. Before this, the shell held a Rust toolchain and nothing else, so a
              # declared `npm` row could not have executed at all — and a declared row that cannot
              # execute is worse than no row, because it reports as an environment failure rather
              # than as the coverage gap it actually is.
              #
              # 22, not the `nodejs` alias: web/app's package.json declares `engines.node >= 22`
              # and .github/workflows/ci.yml pins actions/setup-node to 22, so this is the version
              # CI already proves those suites against. The alias floats with nixpkgs and would let
              # the paid gate and CI drift onto different runtimes without either one saying so.
              nodejs_22
            ];
          };
        }
      );
    };
}
