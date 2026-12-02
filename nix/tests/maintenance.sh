#!/usr/bin/env bash
# Behavioural test for the planned-maintenance signal (nix/maintenance.nix), run by the flake check
# checks.x86_64-linux.relay-maintenance (and the relay-maintenance CI job):
#
#   nix build .#checks.x86_64-linux.relay-maintenance
#
# It runs the relay box's REAL generated nginx.conf (from nixosConfigurations.relay), rewritten only
# where a sandbox must differ (loopback ports instead of 80/443 and the relay/registration ports, no TLS
# certificates, a private pid/temp/state dir), against a stopped and a running stand-in upstream, and
# drives the real maxplayer-maintenance CLI.
#
# usage: maintenance.sh '<nginx ExecStart from the relay config>'
# needs on PATH: nginx, curl, jq, python3, maxplayer-maintenance
set -euo pipefail

exec_start="$1"
conf_in="$(sed -n "s/.* -c '\([^']*\)'.*/\1/p" <<<"$exec_start")"
[ -f "$conf_in" ] || {
  echo "no nginx.conf in: $exec_start" >&2
  exit 1
}

work="$(mktemp -d)"
port="${TEST_PORT:-47381}"
port80="${TEST_PORT80:-47382}"
upstream="${TEST_UPSTREAM_PORT:-47399}"
mkdir -p "$work/state" "$work/up"
export MAXPLAYER_MAINTENANCE_DIR="$work/state"

grep -q '/var/lib/maxplayer-maintenance' "$conf_in" || {
  echo "the generated config does not read the maintenance flag" >&2
  exit 1
}
sed \
  -e "s#/var/lib/maxplayer-maintenance#$work/state#g" \
  -e "s#^pid .*#pid $work/nginx.pid;#" \
  -e "s#listen 0.0.0.0:443 ssl ;#listen 127.0.0.1:$port ;#" \
  -e "s#listen 0.0.0.0:80 ;#listen 127.0.0.1:$port80 ;#" \
  -e '/listen \[::0\]/d' \
  -e '/ssl_certificate/d' -e '/ssl_trusted_certificate/d' \
  -e "s#127.0.0.1:3000;#127.0.0.1:$upstream;#g" -e "s#127.0.0.1:3100;#127.0.0.1:$upstream;#g" \
  -e "s#^http {#http {\n\tclient_body_temp_path $work/t1; proxy_temp_path $work/t2; fastcgi_temp_path $work/t3; uwsgi_temp_path $work/t4; scgi_temp_path $work/t5;#" \
  "$conf_in" >"$work/nginx.conf"

# The generated config logs errors to stderr; keep the expected "connect() failed" lines out of the way.
nginx -p "$work" -c "$work/nginx.conf" 2>"$work/error.log" &
nginx_pid=$!
up_pid=
cleanup() {
  kill "$nginx_pid" 2>/dev/null || true
  [ -z "$up_pid" ] || kill "$up_pid" 2>/dev/null || true
}
trap cleanup EXIT
for _ in $(seq 50); do
  curl -s -o /dev/null "http://127.0.0.1:$port/maintenance.json" && break
  sleep 0.1
done

fails=0
check() { # <name> <expected> <actual>
  if [ "$2" = "$3" ]; then
    echo "ok   $1"
  else
    echo "FAIL $1: expected [$2], got [$3]"
    fails=$((fails + 1))
  fi
}
# <path> [curl args...] -> "status|retry-after|content-type" and the body in $work/body
probe() {
  local path="$1"
  shift
  curl -s -o "$work/body" -D "$work/headers" "$@" "http://127.0.0.1:$port$path" >/dev/null || true
  local status retry ctype
  status="$(head -1 "$work/headers" | cut -d' ' -f2)"
  retry="$(grep -i '^retry-after:' "$work/headers" | cut -d' ' -f2 | tr -d '\r' || true)"
  ctype="$(grep -i '^content-type:' "$work/headers" | cut -d' ' -f2 | tr -d '\r;' || true)"
  echo "$status|$retry|$ctype"
}
ws=(-H 'Connection: Upgrade' -H 'Upgrade: websocket' -H 'Sec-WebSocket-Version: 13' -H 'Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==')
rc() {
  local code=0
  "$@" >/dev/null 2>&1 || code=$?
  echo "$code"
}

echo "# no flag, upstream down: an unplanned outage keeps its plain 502"
check "GET / -> 502, no Retry-After" "502||text/html" "$(probe /)"
check "websocket upgrade -> 502" "502||text/html" "$(probe / "${ws[@]}")"
check "/maintenance.json -> 404" "404" "$(probe /maintenance.json | cut -d'|' -f1)"
check "the internal error page is not public" "404" "$(probe /.maxplayer-maintenance | cut -d'|' -f1)"
check "maxplayer-maintenance status -> off" "off" "$(maxplayer-maintenance status)"

echo "# CLI argument checks"
check "on without minutes -> exit 2" 2 "$(rc maxplayer-maintenance on)"
check "on 0 -> exit 2" 2 "$(rc maxplayer-maintenance on 0)"
check "on 241 (over maxMinutes) -> exit 2" 2 "$(rc maxplayer-maintenance on 241 x)"
check "on 1.5 -> exit 2" 2 "$(rc maxplayer-maintenance on 1.5)"
check "unknown command -> exit 2" 2 "$(rc maxplayer-maintenance bogus)"
check "nothing written by a refused on" "off" "$(maxplayer-maintenance status)"

echo "# flag on, upstream down: planned, with the reason and a retry hint"
before="$(date -u +%s)"
maxplayer-maintenance on 20 relay upgrade >/dev/null
flag="$work/state/active.json"
check "flag reason" "relay upgrade" "$(jq -r .reason "$flag")"
check "flag planned" "true" "$(jq -r .planned "$flag")"
until_s="$(date -u -d "$(jq -r .until "$flag")" +%s)"
check "until is ~20 minutes ahead" "yes" "$([ $((until_s - before)) -ge 1195 ] && [ $((until_s - before)) -le 1205 ] && echo yes || echo "no ($((until_s - before))s)")"
check "flag is world-readable (nginx is not root)" "644" "$(stat -c %a "$flag")"
check "GET / -> 503 + Retry-After + JSON" "503|30|application/json" "$(probe /)"
check "503 body is the flag" "relay upgrade" "$(jq -r .reason "$work/body")"
check "HEAD / -> 503" "503|30|application/json" "$(probe / -I)"
check "websocket upgrade -> 503" "503|30|application/json" "$(probe / "${ws[@]}")"
check "git push (POST /git/...) -> 503 JSON" "503|30|application/json" "$(probe /git/o/r/git-receive-pack -X POST --data-binary pack)"
check "upload (PUT /upload) -> 503 JSON" "503|30|application/json" "$(probe /upload -X PUT --data-binary blob)"
check "/account/ (registration down) -> 503 JSON" "503|30|application/json" "$(probe /account/register -X POST -d '{}')"
check "/maintenance.json -> 200 JSON" "200||application/json" "$(probe /maintenance.json)"
check "/maintenance.json is the flag" "relay upgrade" "$(jq -r .reason "$work/body")"
check "on again replaces the flag" "deploy" "$(maxplayer-maintenance on 5 deploy >/dev/null && jq -r .reason "$flag")"

echo "# flag on, upstream up: the flag never blocks traffic"
echo upstream-ok >"$work/up/index.html"
(cd "$work/up" && exec python3 -m http.server "$upstream" --bind 127.0.0.1 >/dev/null 2>&1) &
up_pid=$!
for _ in $(seq 50); do
  [ "$(probe / | cut -d'|' -f1)" = 200 ] && break
  sleep 0.1
done
check "GET / -> 200 from the upstream" "200" "$(probe / | cut -d'|' -f1)"
check "upstream body" "upstream-ok" "$(cat "$work/body")"
kill "$up_pid"
wait "$up_pid" 2>/dev/null || true
up_pid=

echo "# expiry"
maxplayer-maintenance expire >/dev/null
check "expire keeps a current flag" "deploy" "$(jq -r .reason "$flag")"
jq '.until = "2000-01-01T00:00:00Z"' "$flag" >"$flag.tmp" && mv "$flag.tmp" "$flag"
maxplayer-maintenance expire >/dev/null
check "expire removes a past flag" "off" "$(maxplayer-maintenance status)"
check "after expiry GET / -> plain 502" "502||text/html" "$(probe /)"
echo 'not json' >"$flag"
maxplayer-maintenance expire >/dev/null
check "expire removes an unreadable flag" "off" "$(maxplayer-maintenance status)"
check "expire with no flag is a no-op" 0 "$(rc maxplayer-maintenance expire)"

echo "# off"
maxplayer-maintenance on 10 >/dev/null
check "default reason" "planned maintenance" "$(jq -r .reason "$flag")"
maxplayer-maintenance off >/dev/null
check "off removes the flag" "off" "$(maxplayer-maintenance status)"
check "GET / -> plain 502 again" "502||text/html" "$(probe /)"
check "off twice is fine" 0 "$(rc maxplayer-maintenance off)"

if [ "$fails" -ne 0 ]; then
  echo "$fails check(s) failed; nginx error log:" >&2
  grep -v 'connect() failed' "$work/error.log" >&2 || true
  exit 1
fi
echo "all checks passed"
