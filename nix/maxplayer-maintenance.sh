# maxplayer-maintenance: announce a planned relay outage (nix/maintenance.nix).
#
# The flag is one JSON file. While it exists, nginx answers a failed upstream (502/504: the relay or
# another proxied service is down) with 503, Retry-After and this JSON instead of a bare 502, and
# serves the same JSON at /maintenance.json. Setting the flag changes nothing while the relay is up.
# Every flag carries an "until"; the minutely maxplayer-maintenance-expire timer removes it once that
# time has passed, so a forgotten flag cannot make a later real crash look planned.
#
# The Nix wrapper sets MAXPLAYER_MAINTENANCE_RETRY_AFTER, MAXPLAYER_MAINTENANCE_MAX_MINUTES and the
# default MAXPLAYER_MAINTENANCE_DIR (the environment may override the directory, for tests) before
# this text.

usage() {
  cat <<'EOF'
usage: maxplayer-maintenance on <minutes> [reason...]   announce a planned outage for <minutes>
       maxplayer-maintenance off                        end it now
       maxplayer-maintenance status                     print the active flag, or "off"
       maxplayer-maintenance expire                     remove the flag if its "until" has passed

"on" again while active replaces the flag (extends or shortens it). Run as root.
Exit codes: 0 ok, 1 runtime error, 2 usage error.
EOF
}

die() {
  echo "maxplayer-maintenance: $*" >&2
  exit 1
}

dir="$MAXPLAYER_MAINTENANCE_DIR"
flag="$dir/active.json"

require_writable() {
  [ -d "$dir" ] || die "$dir does not exist (is services.maxplayer.maintenance enabled?)"
  [ -w "$dir" ] || die "cannot write $dir (run as root)"
}

cmd_on() {
  local minutes="${1:-}"
  shift || true
  local reason="$*"
  if ! [[ "$minutes" =~ ^[0-9]+$ ]] || [ "$minutes" -lt 1 ] || [ "$minutes" -gt "$MAXPLAYER_MAINTENANCE_MAX_MINUTES" ]; then
    echo "maxplayer-maintenance: <minutes> must be a whole number from 1 to $MAXPLAYER_MAINTENANCE_MAX_MINUTES" >&2
    usage >&2
    exit 2
  fi
  [ -n "$reason" ] || reason="planned maintenance"
  require_writable
  local now since until tmp
  now="$(date -u +%s)"
  since="$(date -u -d "@$now" +%Y-%m-%dT%H:%M:%SZ)"
  until="$(date -u -d "@$((now + minutes * 60))" +%Y-%m-%dT%H:%M:%SZ)"
  tmp="$(mktemp "$dir/.active.XXXXXX")"
  # Written whole and renamed into place, so nginx never serves a half-written file.
  if ! jq -n \
    --arg since "$since" \
    --arg until "$until" \
    --arg reason "$reason" \
    --argjson retry "$MAXPLAYER_MAINTENANCE_RETRY_AFTER" \
    '{maintenance: true, planned: true, since: $since, until: $until, reason: $reason, retry_after_secs: $retry}' \
    >"$tmp"; then
    rm -f "$tmp"
    die "could not write the flag"
  fi
  chmod 0644 "$tmp"
  mv -f "$tmp" "$flag"
  echo "maintenance ON until $until ($reason)"
}

cmd_off() {
  require_writable
  if [ -e "$flag" ]; then
    rm -f "$flag"
    echo "maintenance OFF"
  else
    echo "maintenance was already off"
  fi
}

cmd_status() {
  if [ -e "$flag" ]; then
    cat "$flag"
  else
    echo "off"
  fi
}

cmd_expire() {
  [ -e "$flag" ] || return 0
  require_writable
  local until until_s
  until="$(jq -r '.until // empty' "$flag" 2>/dev/null || true)"
  # An unreadable or "until"-less flag is removed too: it could never expire on its own.
  if [ -n "$until" ] && until_s="$(date -u -d "$until" +%s 2>/dev/null)" && [ "$(date -u +%s)" -lt "$until_s" ]; then
    return 0
  fi
  rm -f "$flag"
  echo "maintenance flag expired (until ${until:-unset}); removed"
}

case "${1:-}" in
  on)
    shift
    cmd_on "$@"
    ;;
  off) cmd_off ;;
  status) cmd_status ;;
  expire) cmd_expire ;;
  -h | --help | help) usage ;;
  *)
    usage >&2
    exit 2
    ;;
esac
