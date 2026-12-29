#!/usr/bin/env bash
# Fails when CI tests against a different Postgres major version than the relay host runs.
#
# CI's version is the POSTGRES_IMAGE tag in .github/workflows/ci.yml. The host's is whatever package
# its NixOS configuration selects, so a nixpkgs or stateVersion change can move it with no Postgres
# line in the diff. Minor versions may differ. Reads the configuration in this checkout, not the live
# server. Needs nix.
set -euo pipefail
cd "$(dirname "$0")/.."

ci="$(sed -nE 's|^ *POSTGRES_IMAGE: ghcr\.io/makeprisms/ci-postgres:([0-9]+\.[0-9]+)$|\1|p' .github/workflows/ci.yml)"
host="$(nix --extra-experimental-features 'nix-command flakes' eval --raw \
  '.#nixosConfigurations.relay.config.services.postgresql.package.version')"

for version in "$ci" "$host"; do
  if ! [[ "$version" =~ ^[0-9]+\.[0-9]+$ ]]; then
    echo "::error title=Postgres version check::could not read both versions (CI: '$ci', relay host: '$host')"
    exit 1
  fi
done

if [ "${ci%%.*}" != "${host%%.*}" ]; then
  cat <<MSG
CI tests against Postgres $ci, but the relay host configuration uses Postgres $host.
Make them match:
  - To make CI follow the host: set POSTGRES_IMAGE in .github/workflows/ci.yml to a ${host%%.*}.x version from
    https://hub.docker.com/_/postgres/tags and push. The "Mirror CI images" workflow publishes it.
  - To make the host use Postgres ${ci%%.*}: set services.postgresql.package in nix/ to that version.
Before you deploy a new major version to the host, plan the data migration: it cannot open the old
data directory.
MSG
  echo "::error title=Postgres major versions differ::CI uses $ci, the relay host configuration uses $host. The fix is in this job's log."
  exit 1
fi
echo "Postgres major versions match: CI $ci, relay host $host"
