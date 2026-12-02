# maxplayer-maintenance: announce a planned relay outage (nix/maintenance.nix).
#
# The flag is one JSON file. While it exists, nginx answers a failed upstream (502/504: the relay or
# another proxied service is down) with 503, Retry-After and this JSON instead of the bare status, and
# serves the same JSON at /maintenance.json. Setting the flag changes nothing while the relay is up.
# Every flag carries an "until"; the maxplayer-maintenance-expire unit (minutely, and at boot before
# nginx) removes it once that time has passed, so a forgotten flag cannot make a later real crash look
# planned.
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
The reason is public: it is served without authentication at /maintenance.json.
Exit codes: 0 ok, 1 runtime error, 2 usage error.
EOF
}

die() {
  echo "maxplayer-maintenance: $*" >&2
  exit 1
}

usage_error() {
  [ -z "$*" ] || echo "maxplayer-maintenance: $*" >&2
  usage >&2
  exit 2
}

dir="$MAXPLAYER_MAINTENANCE_DIR"
flag="$dir/active.json"

# True when a flag entry exists, including a dangling symlink ([ -e ] alone misses that).
flag_present() {
  [ -e "$flag" ] || [ -L "$flag" ]
}

# Serialize on/off/expire, so an expire that read an old flag cannot delete a new one written by "on".
lock() {
  [ -d "$dir" ] || die "$dir does not exist (is services.maxplayer.maintenance enabled?)"
  [ -w "$dir" ] || die "cannot write $dir (run as root)"
  exec 9>"$dir/.lock"
  flock -w 10 9 || die "another maxplayer-maintenance is still running"
}

tmp=""
cleanup_tmp() {
  [ -z "$tmp" ] || rm -f "$tmp"
}

cmd_on() {
  local minutes="${1:-}"
  shift || true
  local reason="$*"
  # No leading zeros: bash arithmetic would read 020 as octal (16) and refuse 08.
  if ! [[ "$minutes" =~ ^[1-9][0-9]*$ ]] || [ "${#minutes}" -gt 6 ] || [ "$minutes" -gt "$MAXPLAYER_MAINTENANCE_MAX_MINUTES" ]; then
    usage_error "<minutes> must be a whole number from 1 to $MAXPLAYER_MAINTENANCE_MAX_MINUTES"
  fi
  [ -n "$reason" ] || reason="planned maintenance"
  lock
  local now since until
  now="$(date -u +%s)"
  since="$(date -u -d "@$now" +%Y-%m-%dT%H:%M:%SZ)"
  until="$(date -u -d "@$((now + 10#$minutes * 60))" +%Y-%m-%dT%H:%M:%SZ)"
  trap cleanup_tmp EXIT
  tmp="$(mktemp "$dir/.active.XXXXXX")"
  # Written whole and renamed into place, so nginx never serves a half-written or unreadable file.
  jq -cn \
    --arg since "$since" \
    --arg until "$until" \
    --arg reason "$reason" \
    --argjson retry "$MAXPLAYER_MAINTENANCE_RETRY_AFTER" \
    '{maintenance: true, planned: true, since: $since, until: $until, reason: $reason, retry_after_secs: $retry}' \
    >"$tmp" || die "could not write the flag"
  chmod 0644 "$tmp"
  mv -f "$tmp" "$flag"
  tmp=""
  echo "maintenance ON until $until ($reason)"
}

cmd_off() {
  lock
  if flag_present; then
    rm -f "$flag"
    echo "maintenance OFF"
  else
    echo "maintenance was already off"
  fi
}

cmd_status() {
  if [ -e "$flag" ]; then
    cat "$flag"
  elif [ -L "$flag" ]; then
    echo "broken flag (dangling symlink); run maxplayer-maintenance off"
  else
    echo "off"
  fi
}

cmd_expire() {
  flag_present || return 0
  lock
  flag_present || return 0
  local until="" until_s why=""
  if [ -L "$flag" ] || [ ! -f "$flag" ]; then
    why="not a regular file"
  elif [ $((8#$(stat -c %a "$flag") & 4)) -eq 0 ]; then
    # nginx (not root) cannot read it, so it serves no flag; this root-run check could, and would
    # otherwise keep a flag nobody sees until its "until".
    why="not world-readable"
  else
    until="$(jq -r '.until // empty' "$flag" 2>/dev/null || true)"
    if [ -n "$until" ] && until_s="$(date -u -d "$until" +%s 2>/dev/null)" && [ "$(date -u +%s)" -lt "$until_s" ]; then
      return 0
    fi
    # An unreadable or "until"-less flag is removed too: it could never expire on its own.
    why="until ${until:-unset}"
  fi
  rm -f "$flag"
  echo "maintenance flag removed ($why)"
}

cmd="${1:-}"
[ $# -eq 0 ] || shift
case "$cmd" in
  on) cmd_on "$@" ;;
  off | status | expire)
    [ $# -eq 0 ] || usage_error "$cmd takes no arguments"
    "cmd_$cmd"
    ;;
  -h | --help | help) usage ;;
  *) usage_error ;;
esac
