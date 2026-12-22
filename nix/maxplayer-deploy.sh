# maxplayer-deploy: deploy a CI-built relay-vN tag on the relay box (nix/deploy.nix).
#
# Everything that can fail without an outage runs first: the tag is on main, the system is in the
# binary cache and downloaded, its migrations are known, the backups are done. Only then is the
# maintenance window announced and the system switched. The window ends only when the checks pass.
#
# The Nix wrapper sets repo, host, services, backups and health_paths before this text. The
# MAXPLAYER_DEPLOY_* variables exist for the test (nix/tests/deploy.sh).

current="${MAXPLAYER_DEPLOY_CURRENT:-/run/current-system}"
profile="${MAXPLAYER_DEPLOY_PROFILE:-/nix/var/nix/profiles/system}"
run_dir="${MAXPLAYER_DEPLOY_RUN_DIR:-/run}"
tries="${MAXPLAYER_DEPLOY_TRIES:-60}"
interval="${MAXPLAYER_DEPLOY_INTERVAL:-2}"
window_minutes=20
window_reason="relay upgrade"
api="https://api.github.com/repos/$repo"
export NIX_CONFIG="${NIX_CONFIG:-}
experimental-features = nix-command flakes"

usage() {
  cat <<'USAGE'
usage: maxplayer-deploy relay-vN [--migrations-rehearsed]   deploy a tag
       maxplayer-deploy relay-vN --check                    check and download it, change nothing
       maxplayer-deploy status                              print the deployed tag and the newest tag

Run as root. Running it again for the deployed tag only repeats the health checks.
--migrations-rehearsed: needed when the tag adds database migrations. Rehearse them first
(docs/DEPLOYMENT.md, "Before an upgrade that adds migrations").
Exit codes: 0 ok, 1 stopped or failed, 2 usage error.
USAGE
}

say() { echo "==> $*"; }

die() {
  echo "maxplayer-deploy: $*" >&2
  exit 1
}

usage_error() {
  [ -z "$*" ] || echo "maxplayer-deploy: $*" >&2
  usage >&2
  exit 2
}

github() { curl -fsS --max-time 20 --retry 2 "$api/$1"; }

path_of() { readlink -f "$1" || true; }

# <system> -> its migrations, one "database/file sha256" per line, sorted for comm
migrations_of() { jq -r '.migrations[]' "$1/etc/maxplayer/release.json" | LC_ALL=C sort; }

cmd_status() {
  local rev="" tags tag="" newest=""
  if [ -f "$current/etc/maxplayer/release.json" ]; then
    rev="$(jq -r '.revision // empty' "$current/etc/maxplayer/release.json")"
  fi
  if tags="$(github git/matching-refs/tags/relay-v | jq -r '.[] | "\(.object.sha) \(.ref | ltrimstr("refs/tags/"))"' | sort -k2V)"; then
    newest="$(tail -n 1 <<<"$tags" | cut -d' ' -f2)"
    [ -z "$rev" ] || tag="$(awk -v rev="$rev" '$1 == rev { t = $2 } END { print t }' <<<"$tags")"
  fi
  echo "deployed: ${tag:-no known tag} (commit ${rev:-unknown})"
  echo "newest:   ${newest:-unknown (GitHub did not answer)}"
  echo "system:   $(path_of "$current")"
  if [ "$(path_of "$current")" != "$(path_of "$profile")" ]; then
    echo "warning:  the running system is not the installed one ($(path_of "$profile"))"
  fi
}

# One round of checks. Sets $problem and returns 1 at the first one that fails.
problem=""
healthy() {
  local unit path
  if [ "$(path_of "$current")" != "$1" ]; then
    problem="the running system is $(path_of "$current"), not $1"
    return 1
  fi
  if [ "$(path_of "$profile")" != "$1" ]; then
    problem="the installed system is $(path_of "$profile"), not $1"
    return 1
  fi
  for unit in "${services[@]}"; do
    systemctl is-active --quiet "$unit" || {
      problem="$unit is not active"
      return 1
    }
  done
  for path in "${health_paths[@]}"; do
    curl -fsS -o /dev/null --max-time 6 --resolve "$host:443:127.0.0.1" "https://$host$path" 2>/dev/null || {
      problem="https://$host$path does not answer 200"
      return 1
    }
  done
}

# A service in a restart loop is "active" for a moment, so ask for three good rounds in a row.
verify() {
  local good=0 _
  for _ in $(seq "$tries"); do
    if healthy "$1"; then
      good=$((good + 1))
      [ "$good" -lt 3 ] || return 0
    else
      good=0
    fi
    sleep "$interval"
  done
  [ -n "$problem" ] || problem="the checks did not stay good"
  return 1
}

flag_is_ours() {
  [ "$(maxplayer-maintenance status | jq -r '.reason? // empty' 2>/dev/null || true)" = "$window_reason" ]
}

check_migrations() { # <target system> <rehearsed 0|1>
  local new gone
  [ -f "$1/etc/maxplayer/release.json" ] ||
    die "$tag is older than this command, so its migrations are unknown. Deploy it by hand (docs/DEPLOYMENT.md)."
  if [ ! -f "$current/etc/maxplayer/release.json" ]; then
    [ "$2" = 1 ] ||
      die "the running system does not list its migrations. Check by hand that $tag adds none, or rehearse them, then add --migrations-rehearsed."
    return 0
  fi
  gone="$(LC_ALL=C comm -23 <(migrations_of "$current") <(migrations_of "$1") | cut -d' ' -f1)"
  [ -z "$gone" ] ||
    die "$tag lacks or changes migrations that the running system has, so its services would refuse the database:
$gone"
  new="$(LC_ALL=C comm -13 <(migrations_of "$current") <(migrations_of "$1") | cut -d' ' -f1)"
  if [ -z "$new" ]; then
    say "No new migrations"
    return 0
  fi
  say "New migrations:"
  echo "$new"
  [ "$2" = 1 ] ||
    die "rehearse them first (docs/DEPLOYMENT.md, \"Before an upgrade that adds migrations\"), then add --migrations-rehearsed."
}

cmd_deploy() { # <tag> <check only 0|1> <rehearsed 0|1>
  local tag="$1" sha relation flake system unit
  [ -w "$run_dir" ] || die "cannot write $run_dir (run as root)"
  exec 8>"$run_dir/maxplayer-deploy.lock"
  flock -n 8 || die "another maxplayer-deploy is still running"

  say "Checking $tag"
  sha="$(github "commits/$tag" | jq -r .sha)" || die "cannot read $tag from GitHub (does the tag exist?)"
  [[ "$sha" =~ ^[0-9a-f]{40}$ ]] || die "GitHub gave no commit for $tag"
  relation="$(github "compare/main...$sha" | jq -r .status)" || die "cannot compare $tag with main on GitHub"
  case "$relation" in
    identical | behind) ;;
    *) die "$tag ($sha) is not on main; not deploying it" ;;
  esac

  # From here on the commit is used, not the tag, so a moved tag cannot change what is deployed.
  flake="github:$repo/$sha#relay"
  system="$(nix eval --raw "github:$repo/$sha#nixosConfigurations.relay.config.system.build.toplevel.outPath")" ||
    die "cannot evaluate $tag"

  if [ "$(path_of "$current")" = "$system" ] && [ "$(path_of "$profile")" = "$system" ]; then
    if [ "$2" = 1 ]; then
      say "$tag is already deployed (nothing changed)"
      return 0
    fi
    say "$tag is already deployed; checking it"
    verify "$system" || die "$tag is deployed but not healthy: $problem"
    if flag_is_ours; then maxplayer-maintenance off; fi
    say "$tag is deployed and healthy"
    return 0
  fi

  # Realising an output path can only download it, never compile it on this small box. Nix remembers
  # a cache miss for an hour; TTL 0 lets a retry right after the build went green work.
  say "Downloading $system"
  nix-store --realise "$system" --option narinfo-cache-negative-ttl 0 >/dev/null ||
    die "$tag is not in the binary cache. Is its build green? https://github.com/$repo/actions/workflows/relay-build.yml"
  check_migrations "$system" "$3"
  if [ "$2" = 1 ]; then
    say "$tag is ready to deploy (nothing changed)"
    return 0
  fi

  say "Backing up"
  # Every unit by name: starting only the main one does not wait for, or report, the others.
  systemctl start "${backups[@]}" || die "a backup failed; nothing was deployed. See: journalctl -u 'buzz-relay-backup*' -n 50"

  say "Switching to $tag"
  maxplayer-maintenance on "$window_minutes" "$window_reason"
  local switched=1
  nixos-rebuild switch --flake "$flake" || switched=0

  say "Checking the services"
  if verify "$system"; then
    [ "$switched" = 1 ] || echo "note: nixos-rebuild reported an error (above), but every check passes" >&2
    maxplayer-maintenance off
    say "$tag is deployed and healthy"
    return 0
  fi
  echo "maxplayer-deploy: $tag is NOT healthy: $problem" >&2
  systemctl --no-pager --lines=0 status "${services[@]}" >&2 || true
  cat >&2 <<HELP
The maintenance window stays on until it expires.
  logs:       journalctl -u ${services[0]} -n 100
  recheck:    maxplayer-deploy $tag
  undo:       nixos-rebuild switch --rollback && maxplayer-maintenance off
HELP
  if [ "$3" = 1 ]; then
    echo "This deploy may have applied migrations. The old version then needs the backup restored too." >&2
  fi
  exit 1
}

cmd="${1:-}"
[ $# -eq 0 ] || shift
case "$cmd" in
  status)
    [ $# -eq 0 ] || usage_error "status takes no arguments"
    cmd_status
    ;;
  -h | --help | help) usage ;;
  relay-v*)
    [[ "$cmd" =~ ^relay-v[1-9][0-9]*$ ]] || usage_error "not a relay tag: $cmd"
    check_only=0
    rehearsed=0
    for arg in "$@"; do
      case "$arg" in
        --check) check_only=1 ;;
        --migrations-rehearsed) rehearsed=1 ;;
        *) usage_error "unknown option: $arg" ;;
      esac
    done
    cmd_deploy "$cmd" "$check_only" "$rehearsed"
    ;;
  *) usage_error ;;
esac
