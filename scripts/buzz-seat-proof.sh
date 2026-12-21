#!/usr/bin/env bash
# Disposable offline Linux VM only. See docs/buzz-connector.md.
set -euo pipefail
cd "$(dirname "$0")/.."
case "${1:---check}" in
    --check|--run) mode=${1:---check} ;;
    *) echo 'usage: scripts/buzz-seat-proof.sh [--check|--run]' >&2; exit 2 ;;
esac
die() { echo "buzz-seat: $*" >&2; exit 2; }
[[ $# -le 1 ]] || die "give only one option"
[[ $(uname -s) == Linux && $EUID != 0 ]] || die "use a non-root Linux test user"
[[ -x /usr/bin/docker && -S /var/run/docker.sock ]] || die "local Docker and its Unix socket required"
[[ -z ${DOCKER_CONTEXT:-} && ${DOCKER_HOST:-unix:///var/run/docker.sock} == unix:///var/run/docker.sock ]] ||
    die "remote Docker hosts and context overrides are not allowed"
for tool in python3 cargo timeout findmnt git; do
    command -v "$tool" >/dev/null || die "missing $tool"
done
# Host /tmp is the only workspace root. Require an isolated, size-limited mount.
[[ $(findmnt -n -o TARGET -T /tmp) == /tmp ]] || die "mount a dedicated /tmp on the disposable VM"
python3 - <<'PY'
import os
v = os.statvfs('/tmp')
if v.f_blocks * v.f_frsize > 256 * 1024 * 1024 or v.f_flag & os.ST_NOEXEC:
    raise SystemExit('require an executable /tmp of at most 256 MiB')
PY
state=$(git status --porcelain --untracked-files=normal)
[[ -z $state ]] || die "use a clean checkout"
sha=$(git rev-parse HEAD)
scratch=$(mktemp -d /tmp/buzz-seat.XXXXXXXX)
trap 'rm -rf -- "$scratch"' EXIT
clean=(env -i HOME="$scratch" PATH=/usr/bin:/bin DOCKER_HOST=unix:///var/run/docker.sock)
docker_local() { "${clean[@]}" /usr/bin/docker "$@"; }
docker_local info --format '{{json .Runtimes}}' | python3 -c '
import json,sys
if "runsc" not in json.load(sys.stdin): raise SystemExit("local runsc runtime required")'
image=$(docker_local image inspect --format '{{.Id}}' buzz-seat:offline)
[[ $image == sha256:* ]] || die "preload trusted buzz-seat:offline"
remaining=$(docker_local ps -aq)
[[ -z $remaining ]] || die "require an empty disposable Docker daemon"
echo "buzz-seat: prerequisites checked, revision=$sha image=$image (not a test result)"
[[ $mode == --run ]] || exit 0
[[ ${BUZZ_OFFLINE_SEAT:-} == 1 ]] || die "confirm offline disposable VM and external watchdog per docs"
# Keep rustc's temporary files out of the small workspace mount. Run only the
# compiled libtest with a fresh HOME, not cargo with the operator's environment.
target=${CARGO_TARGET_DIR:-"$PWD/target/buzz-seat"}
mkdir -p "$target/tmp"
TMPDIR="$target/tmp" CARGO_TARGET_DIR="$target" cargo test --offline --locked \
    -p maxplayer-core --features wallet,acp --lib --no-run --message-format=json-render-diagnostics |
    python3 -c '
import json,sys
bins=[]
for line in sys.stdin:
    msg=json.loads(line)
    if (msg.get("reason")=="compiler-artifact" and msg["target"]["name"]=="maxplayer_core"
        and msg["profile"]["test"] and msg.get("executable")):
        bins.append(msg["executable"])
if len(bins)!=1: raise SystemExit("expected exactly one maxplayer-core test executable")
print(bins[0])' > "$scratch/bin"
test_name=direct_buzz::connector::execution::docker::opencode_workspace_roundtrip
state=$(git status --porcelain)
[[ $(git rev-parse HEAD) == "$sha" && -z $state ]] || die "checkout changed"
[[ $(docker_local image inspect --format '{{.Id}}' buzz-seat:offline) == "$image" ]] || die "image changed"
"${clean[@]}" BUZZ_OFFLINE_SEAT=1 timeout -k 10s 22m "$(cat "$scratch/bin")" \
    "$test_name" --ignored --exact --test-threads=1 --format=pretty > "$scratch/result" 2>&1 ||
    die "manual gate failed or timed out; discard the disposable VM"
if ! grep -Fxq "test $test_name ... ok" "$scratch/result" ||
    ! grep -Fq 'test result: ok. 1 passed; 0 failed; 0 ignored;' "$scratch/result"; then
    die "missing, skipped or ambiguous test result"
fi
remaining=$(docker_local ps -aq)
[[ -z $remaining ]] || die "container cleanup incomplete; discard the VM"
echo "PASS: $test_name revision=$sha image=$image"
