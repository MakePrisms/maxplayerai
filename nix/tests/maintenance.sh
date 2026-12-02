#!/usr/bin/env bash
# Behavioural test for the planned-maintenance signal (nix/maintenance.nix), run by the flake check
# checks.x86_64-linux.relay-maintenance (and the relay-maintenance CI job):
#
#   nix build .#checks.x86_64-linux.relay-maintenance
#
# It runs the relay box's REAL generated nginx.conf (from nixosConfigurations.relay), rewritten only
# where a sandbox must differ (loopback ports instead of 80/443 and the relay/registration ports, no TLS
# certificates, a private pid/temp/state dir, and a 2 s instead of 60 s http-level proxy_read_timeout so
# the 504 cases finish quickly), against a stopped and a running stand-in upstream, and drives the real
# maxplayer-maintenance CLI.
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
mkdir -p "$work/state"
export MAXPLAYER_MAINTENANCE_DIR="$work/state"
flag="$work/state/active.json"

# Each rewrite must apply exactly where expected, or the test would silently run a different config.
for pattern in '/var/lib/maxplayer-maintenance' 'listen 0.0.0.0:443 ssl ;' 'listen 0.0.0.0:80 ;' \
  'proxy_read_timeout      60s;' '127.0.0.1:3000;' '127.0.0.1:3100;'; do
  grep -qF "$pattern" "$conf_in" || {
    echo "generated nginx.conf no longer contains: $pattern (update this test)" >&2
    exit 1
  }
done
sed \
  -e "s#/var/lib/maxplayer-maintenance#$work/state#g" \
  -e "s#^pid .*#pid $work/nginx.pid;#" \
  -e "s#listen 0.0.0.0:443 ssl ;#listen 127.0.0.1:$port ;#" \
  -e "s#listen 0.0.0.0:80 ;#listen 127.0.0.1:$port80 ;#" \
  -e '/listen \[::0\]/d' \
  -e '/ssl_certificate/d' -e '/ssl_trusted_certificate/d' \
  -e 's#proxy_read_timeout      60s;#proxy_read_timeout      2s;#' \
  -e "s#127.0.0.1:3000;#127.0.0.1:$upstream;#g" -e "s#127.0.0.1:3100;#127.0.0.1:$upstream;#g" \
  -e "s#^http {#http {\n\tclient_body_temp_path $work/t1; proxy_temp_path $work/t2; fastcgi_temp_path $work/t3; uwsgi_temp_path $work/t4; scgi_temp_path $work/t5;#" \
  "$conf_in" >"$work/nginx.conf"

# Stand-in upstream: 200 for anything, except /status/<code> (that status, with "Retry-After: 5" on
# 503, like the relay's own "git service busy") and /slow (answers after 5 s, past the 2 s timeout).
cat >"$work/upstream.py" <<'EOF'
import sys, time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

class H(BaseHTTPRequestHandler):
    def handle_any(self):
        n = int(self.headers.get("Content-Length") or 0)
        while n > 0:
            n -= len(self.rfile.read(min(n, 1 << 20)) or b"x" * n)
        code, body, extra = 200, b"upstream-ok", {}
        if self.path.startswith("/status/"):
            code = int(self.path.rsplit("/", 1)[1])
            body = b"upstream-%d" % code
            if code == 503:
                extra["Retry-After"] = "5"
        elif self.path == "/slow":
            time.sleep(5)
        self.send_response(code)
        for k, v in extra.items():
            self.send_header(k, v)
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)
    do_GET = do_POST = do_PUT = handle_any
    def log_message(self, *a):
        pass

ThreadingHTTPServer(("127.0.0.1", int(sys.argv[1])), H).serve_forever()
EOF

# The generated config logs errors to stderr; keep the expected "connect() failed" lines out of the way.
nginx -p "$work" -c "$work/nginx.conf" 2>"$work/error.log" &
nginx_pid=$!
up_pid=
cleanup() {
  kill "$nginx_pid" 2>/dev/null || true
  [ -z "$up_pid" ] || kill "$up_pid" 2>/dev/null || true
  rm -rf "$work"
}
trap cleanup EXIT
for _ in $(seq 50); do
  curl -s -o /dev/null "http://127.0.0.1:$port/maintenance.json" && break
  sleep 0.1
done
kill -0 "$nginx_pid" 2>/dev/null || {
  echo "nginx did not start:" >&2
  cat "$work/error.log" >&2
  exit 1
}

fails=0
check() { # <name> <expected> <actual>
  if [ "$2" = "$3" ]; then
    echo "ok   $1"
  else
    echo "FAIL $1: expected [$2], got [$3]"
    fails=$((fails + 1))
  fi
}
# <path> [curl args...] -> "status|retry-after|content-type" and the body in $work/body, headers in
# $work/headers. The LAST status line counts: curl sends "Expect: 100-continue" for larger bodies.
probe() {
  local path="$1"
  shift
  curl -s -o "$work/body" -D "$work/headers" "$@" "http://127.0.0.1:$port$path" >/dev/null || true
  local status retry ctype
  status="$(awk '/^HTTP\//{s=$2} END{print s}' "$work/headers")"
  retry="$(grep -i '^retry-after:' "$work/headers" | tail -1 | cut -d' ' -f2 | tr -d '\r' || true)"
  ctype="$(grep -i '^content-type:' "$work/headers" | tail -1 | cut -d' ' -f2 | tr -d '\r;' || true)"
  echo "$status|$retry|$ctype"
}
header() { # <name> -> value of that header in the last probe
  grep -i "^$1:" "$work/headers" | tail -1 | cut -d' ' -f2- | tr -d '\r' || true
}
ws=(-H 'Connection: Upgrade' -H 'Upgrade: websocket' -H 'Sec-WebSocket-Version: 13' -H 'Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==')
head -c $((12 * 1024 * 1024)) /dev/zero >"$work/big" # over the http-level 10m client_max_body_size
rc() {
  local code=0
  "$@" >/dev/null 2>&1 || code=$?
  echo "$code"
}
start_upstream() {
  python3 "$work/upstream.py" "$upstream" &
  up_pid=$!
  for _ in $(seq 50); do
    [ "$(probe / | cut -d'|' -f1)" = 200 ] && return 0
    sleep 0.1
  done
  echo "stand-in upstream did not start" >&2
  exit 1
}
stop_upstream() {
  kill "$up_pid"
  wait "$up_pid" 2>/dev/null || true
  up_pid=
}

echo "# no flag, upstream down: an unplanned outage keeps its plain 502"
check "GET / -> 502, no Retry-After" "502||text/html" "$(probe /)"
check "websocket upgrade -> 502" "502||text/html" "$(probe / "${ws[@]}")"
check "12 MiB git push -> 502, not 413" "502||text/html" "$(probe /git/o/r/git-receive-pack -X POST --data-binary @"$work/big")"
check "12 MiB PUT /upload -> 502, not 413" "502||text/html" "$(probe /upload -X PUT --data-binary @"$work/big")"
check "/maintenance.json -> 404" "404" "$(probe /maintenance.json | cut -d'|' -f1)"
check "404 Access-Control-Allow-Origin" "*" "$(header Access-Control-Allow-Origin)"
check "404 Cache-Control" "no-store" "$(header Cache-Control)"
check "404 X-Content-Type-Options" "nosniff" "$(header X-Content-Type-Options)"
check "the internal error pages are not public (502)" "404" "$(probe /.maxplayer-maintenance-502 | cut -d'|' -f1)"
check "the internal error pages are not public (504)" "404" "$(probe /.maxplayer-maintenance-504 | cut -d'|' -f1)"
check "maxplayer-maintenance status -> off" "off" "$(maxplayer-maintenance status)"

echo "# CLI argument checks"
check "on without minutes -> exit 2" 2 "$(rc maxplayer-maintenance on)"
check "on 0 -> exit 2" 2 "$(rc maxplayer-maintenance on 0)"
check "on 241 (over maxMinutes) -> exit 2" 2 "$(rc maxplayer-maintenance on 241 x)"
check "on 1.5 -> exit 2" 2 "$(rc maxplayer-maintenance on 1.5)"
check "on 08 (leading zero) -> exit 2" 2 "$(rc maxplayer-maintenance on 08)"
check "on 020 (would be octal 16) -> exit 2" 2 "$(rc maxplayer-maintenance on 020)"
check "on 99999999999999999999 -> exit 2" 2 "$(rc maxplayer-maintenance on 99999999999999999999)"
check "unknown command -> exit 2" 2 "$(rc maxplayer-maintenance bogus)"
check "no command -> exit 2" 2 "$(rc maxplayer-maintenance)"
check "nothing written by a refused on" "off" "$(maxplayer-maintenance status)"

echo "# flag on, upstream down: planned, with the reason and a retry hint"
before="$(date -u +%s)"
maxplayer-maintenance on 20 relay upgrade >/dev/null
check "flag reason" "relay upgrade" "$(jq -r .reason "$flag")"
check "flag planned/maintenance/retry_after_secs" "true true 30" "$(jq -r '"\(.planned) \(.maintenance) \(.retry_after_secs)"' "$flag")"
since_s="$(date -u -d "$(jq -r .since "$flag")" +%s)"
until_s="$(date -u -d "$(jq -r .until "$flag")" +%s)"
check "since is now" "yes" "$([ $((since_s - before)) -ge 0 ] && [ $((since_s - before)) -le 5 ] && echo yes || echo "no ($((since_s - before))s)")"
check "until is 20 minutes after since" "1200" "$((until_s - since_s))"
check "flag is world-readable (nginx is not root)" "644" "$(stat -c %a "$flag")"
check "flag is one line of JSON" "1" "$(wc -l <"$flag")"
check "off with an argument -> exit 2" 2 "$(rc maxplayer-maintenance off --help)"
check "status with an argument -> exit 2" 2 "$(rc maxplayer-maintenance status x)"
check "expire with an argument -> exit 2" 2 "$(rc maxplayer-maintenance expire now)"
check "the flag survives refused commands" "relay upgrade" "$(jq -r .reason "$flag")"
check "no temp files left behind" "" "$(find "$work/state" -name '.active.*')"
check "GET / -> 503 + Retry-After + JSON" "503|30|application/json" "$(probe /)"
check "503 body is the flag" "relay upgrade" "$(jq -r .reason "$work/body")"
check "503 Cache-Control" "no-store" "$(header Cache-Control)"
check "503 X-Content-Type-Options" "nosniff" "$(header X-Content-Type-Options)"
check "503 Access-Control-Allow-Origin" "*" "$(header Access-Control-Allow-Origin)"
check "503 Access-Control-Expose-Headers" "Retry-After" "$(header Access-Control-Expose-Headers)"
check "HEAD / -> 503" "503|30|application/json" "$(probe / -I)"
check "websocket upgrade -> 503" "503|30|application/json" "$(probe / "${ws[@]}")"
check "git push (POST /git/...) -> 503 JSON" "503|30|application/json" "$(probe /git/o/r/git-receive-pack -X POST --data-binary pack)"
check "12 MiB git push -> 503 JSON, not 413" "503|30|application/json" "$(probe /git/o/r/git-receive-pack -X POST --data-binary @"$work/big")"
check "12 MiB PUT /upload -> 503 JSON, not 413" "503|30|application/json" "$(probe /upload -X PUT --data-binary @"$work/big")"
check "12 MiB PUT /media/upload -> 503 JSON, not 413" "503|30|application/json" "$(probe /media/upload -X PUT --data-binary @"$work/big")"
check "/account/ (registration down) -> 503 JSON" "503|30|application/json" "$(probe /account/register -X POST -d '{}')"
check "/maintenance.json -> 200 JSON" "200||application/json" "$(probe /maintenance.json)"
check "/maintenance.json is the flag" "relay upgrade" "$(jq -r .reason "$work/body")"
check "/maintenance.json Access-Control-Allow-Origin" "*" "$(header Access-Control-Allow-Origin)"
check "/maintenance.json Cache-Control" "no-store" "$(header Cache-Control)"
check "/maintenance.json X-Content-Type-Options" "nosniff" "$(header X-Content-Type-Options)"
odd='quote " backslash \ <b>tag</b> é'
maxplayer-maintenance on 5 "$odd" >/dev/null
check "on again replaces the flag; JSON-special reason round-trips" "$odd" "$(jq -r .reason "$flag")"
check "and is served intact" "$odd" "$(probe /maintenance.json >/dev/null && jq -r .reason "$work/body")"

echo "# flag on, upstream up: the flag never blocks traffic or rewrites the relay's own errors"
start_upstream
check "GET / -> 200 from the upstream, no Retry-After" "200|" "$(probe / | cut -d'|' -f1,2)"
check "upstream body" "upstream-ok" "$(cat "$work/body")"
check "/account/ -> 200 from the upstream" "200" "$(probe /account/register | cut -d'|' -f1)"
check "12 MiB git push -> 200 from the upstream" "200" "$(probe /git/o/r/git-receive-pack -X POST --data-binary @"$work/big" | cut -d'|' -f1)"
check "upstream's own 502 passes through" "502|upstream-502" "$(probe /status/502 | cut -d'|' -f1)|$(cat "$work/body")"
check "upstream's own 503 + Retry-After 5 passes through" "503|5|upstream-503" "$(probe /status/503 | cut -d'|' -f1,2)|$(cat "$work/body")"
check "upstream's own 504 passes through" "504|upstream-504" "$(probe /status/504 | cut -d'|' -f1)|$(cat "$work/body")"
check "upstream timeout -> 503 JSON" "503|30|application/json" "$(probe /slow)"

echo "# no flag, upstream up: a timeout keeps its 504"
maxplayer-maintenance off >/dev/null
check "upstream timeout -> 504, no Retry-After" "504||text/html" "$(probe /slow)"
stop_upstream

echo "# an unreadable flag is no flag"
maxplayer-maintenance on 20 hidden >/dev/null
chmod 0000 "$flag"
check "GET / -> plain 502, not 403" "502||text/html" "$(probe /)"
check "/maintenance.json -> 404, not 403" "404" "$(probe /maintenance.json | cut -d'|' -f1)"
check "unreadable-flag 404 Access-Control-Allow-Origin" "*" "$(header Access-Control-Allow-Origin)"
check "unreadable-flag 404 Cache-Control" "no-store" "$(header Cache-Control)"
chmod 0600 "$flag" # readable by its owner only, as after a manual root edit
maxplayer-maintenance expire >/dev/null
check "expire removes a flag nginx cannot read" "off" "$(maxplayer-maintenance status)"

echo "# expiry"
maxplayer-maintenance on 5 deploy >/dev/null
maxplayer-maintenance expire >/dev/null
check "expire keeps a current flag" "deploy" "$(jq -r .reason "$flag")"
jq -c '.until = "2000-01-01T00:00:00Z"' "$flag" >"$flag.tmp" && chmod 0644 "$flag.tmp" && mv "$flag.tmp" "$flag"
maxplayer-maintenance expire >/dev/null
check "expire removes a past flag" "off" "$(maxplayer-maintenance status)"
check "after expiry GET / -> plain 502" "502||text/html" "$(probe /)"
echo 'not json' >"$flag"
chmod 0644 "$flag"
maxplayer-maintenance expire >/dev/null
check "expire removes an unreadable flag" "off" "$(maxplayer-maintenance status)"
ln -s "$work/nowhere" "$flag"
check "status names a dangling symlink" "broken" "$(maxplayer-maintenance status | cut -d' ' -f1)"
maxplayer-maintenance expire >/dev/null
check "expire removes a dangling symlink" "no" "$([ -L "$flag" ] && echo yes || echo no)"
check "expire with no flag is a no-op" 0 "$(rc maxplayer-maintenance expire)"

echo "# off"
maxplayer-maintenance on 10 >/dev/null
check "default reason" "planned maintenance" "$(jq -r .reason "$flag")"
maxplayer-maintenance off >/dev/null
check "off removes the flag" "off" "$(maxplayer-maintenance status)"
check "GET / -> plain 502 again" "502||text/html" "$(probe /)"
check "off twice is fine" 0 "$(rc maxplayer-maintenance off)"
ln -s "$work/nowhere" "$flag"
maxplayer-maintenance off >/dev/null
check "off removes a dangling symlink" "no" "$([ -L "$flag" ] && echo yes || echo no)"

if [ "$fails" -ne 0 ]; then
  echo "$fails check(s) failed; nginx error log:" >&2
  grep -v 'connect() failed' "$work/error.log" >&2 || true
  exit 1
fi
echo "all checks passed"
