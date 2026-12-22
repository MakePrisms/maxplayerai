#!/usr/bin/env bash
# Behavioural test for the loopback-only deployment-admin API (services.maxplayer.relay.adminHost) as
# far as the relay box's nginx is concerned, run by the flake check checks.x86_64-linux.relay-admin-lockdown
# (and the relay-maintenance CI job):
#
#   nix build .#checks.x86_64-linux.relay-admin-lockdown
#
# It runs the relay box's REAL generated nginx.conf (rewritten for the sandbox by nix/tests/nginx-sandbox.sh)
# in front of a stand-in upstream that records the Host header and path of every request it receives,
# and checks that no public request can reach the admin API: /api/admin is refused on the relay's
# vhost in every spelling, the Host buzz sees never carries a port (buzz matches the admin Host
# exactly, port included), and every other Host is closed by the catch-all without being proxied.
#
# usage: admin-lockdown.sh '<nginx ExecStart from the relay config>' '<adminHost from the relay config>'
# needs on PATH: nginx, curl, python3
set -euo pipefail

admin_host="$2"
work="$(mktemp -d)"
port="${TEST_PORT:-47481}"
port80="${TEST_PORT80:-47482}"
upstream="${TEST_UPSTREAM_PORT:-47499}"
# shellcheck source=nix/tests/nginx-sandbox.sh
source "$(dirname "${BASH_SOURCE[0]}")/nginx-sandbox.sh"
nginx_sandbox_conf "$1" "$work" "$port" "$port80" "$upstream"

# Stand-in upstream: answers 200 "upstream <Host> <path>" and appends the same line to seen.log.
cat >"$work/upstream.py" <<'EOF'
import sys
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

LOG = sys.argv[2]

class H(BaseHTTPRequestHandler):
    def handle_any(self):
        n = int(self.headers.get("Content-Length") or 0)
        if n:
            self.rfile.read(n)
        line = "upstream %s %s" % (self.headers.get("Host"), self.path)
        with open(LOG, "a") as f:
            f.write(line + "\n")
        body = line.encode()
        self.send_response(200)
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)
    do_GET = do_POST = do_PUT = do_DELETE = do_PATCH = do_HEAD = handle_any
    def log_message(self, *a):
        pass

ThreadingHTTPServer(("127.0.0.1", int(sys.argv[1])), H).serve_forever()
EOF
seen="$work/seen.log"
: >"$seen"

nginx -p "$work" -c "$work/nginx.conf" 2>"$work/error.log" &
nginx_pid=$!
python3 "$work/upstream.py" "$upstream" "$seen" &
up_pid=$!
cleanup() {
  kill "$nginx_pid" "$up_pid" 2>/dev/null || true
  rm -rf "$work"
}
trap cleanup EXIT
for _ in $(seq 50); do
  curl -s -o /dev/null -H 'Host: relay.maxplayer.ai' "http://127.0.0.1:$port/ready" && break
  sleep 0.1
done
kill -0 "$nginx_pid" 2>/dev/null || {
  echo "nginx did not start:" >&2
  cat "$work/error.log" >&2
  exit 1
}
: >"$seen"

fails=0
check() { # <name> <expected> <actual>
  if [ "$2" = "$3" ]; then
    echo "ok   $1"
  else
    echo "FAIL $1: expected [$2], got [$3]"
    fails=$((fails + 1))
  fi
}
# <port> <Host header or "-" for none> <path> [curl args...] -> "<status>" or "closed" when nginx
# answered nothing (444), and the body in $work/body.
probe() {
  local p="$1" host="$2" path="$3" code=0 status
  shift 3
  local hostarg=(-H "Host: $host")
  [ "$host" != - ] || hostarg=(-0 -H 'Host:')
  status="$(curl -s --path-as-is -o "$work/body" -w '%{http_code}' "${hostarg[@]}" "$@" "http://127.0.0.1:$p$path")" || code=$?
  if [ "$code" = 52 ]; then echo closed; else echo "$status"; fi
}
upstream_hits() { wc -l <"$seen" | tr -d ' '; }

relay=relay.maxplayer.ai
key=abababababababababababababababababababababababababababababababab

echo "# the relay vhost still proxies ordinary traffic, with a port-less Host"
check "GET / -> 200 from the upstream" 200 "$(probe "$port" "$relay" /)"
check "upstream saw Host relay.maxplayer.ai" "upstream relay.maxplayer.ai /" "$(cat "$work/body")"
probe "$port" "$relay:443" / >/dev/null
check "Host relay.maxplayer.ai:443 reaches buzz without its port" "upstream relay.maxplayer.ai /" "$(cat "$work/body")"
probe "$port" "RELAY.Maxplayer.AI" / >/dev/null
check "an upper-case Host reaches buzz lower-cased" "upstream relay.maxplayer.ai /" "$(cat "$work/body")"
check "/api/other is not caught by the admin block" 200 "$(probe "$port" "$relay" /api/other)"
check "/git/ still proxies" 200 "$(probe "$port" "$relay" /git/o/r/info/refs)"
: >"$seen"

echo "# /api/admin on the relay vhost: refused in every spelling, never proxied"
for path in /api/admin /api/admin/ "/api/admin/v1/members/restrictions?communityHost=$relay" \
  //api/admin/v1/members/restrictions /api//admin/v1/x /api/%61dmin/v1/x /api/admin%2Fv1/x \
  /./api/admin/v1/x /x/../api/admin/v1/x /api/admin/v1/../v1/x /api/adminx; do
  check "GET $path -> 404" 404 "$(probe "$port" "$relay" "$path")"
done
check "POST ban -> 404" 404 "$(probe "$port" "$relay" "/api/admin/v1/members/$key/ban?communityHost=$relay" -X POST -H 'Content-Type: application/json' --data-raw '{"requestId":"00000000-0000-4000-8000-000000000000"}')"
check "DELETE ban -> 404" 404 "$(probe "$port" "$relay" "/api/admin/v1/members/$key/ban?communityHost=$relay" -X DELETE)"
check "PUT operator -> 404" 404 "$(probe "$port" "$relay" "/api/admin/v1/operators/$key" -X PUT --data-raw '{}')"
check "HEAD -> 404" 404 "$(probe "$port" "$relay" /api/admin/v1/reports -I)"
check "no /api/admin request reached the upstream" 0 "$(upstream_hits)"

echo "# any other Host is closed by the catch-all without reaching the upstream (443 and 80)"
for p in "$port" "$port80"; do
  for host in "$admin_host" "${admin_host%%:*}" 34.225.223.145 localhost relay.maxplayer.ai.evil.example; do
    check "port $p Host $host -> closed" closed "$(probe "$p" "$host" /api/admin/v1/reports)"
    check "port $p Host $host / -> closed" closed "$(probe "$p" "$host" /)"
  done
  check "port $p HTTP/1.0 without Host -> closed" closed "$(probe "$p" - /api/admin/v1/reports)"
done
check "no catch-all request reached the upstream" 0 "$(upstream_hits)"

echo "# port 80 for the relay name still redirects to https and serves ACME"
check "port 80 relay.maxplayer.ai -> 301" 301 "$(probe "$port80" "$relay" /)"
check "port 80 relay.maxplayer.ai /api/admin -> 301 (to the https vhost, which refuses it)" 301 "$(probe "$port80" "$relay" /api/admin/v1/reports)"

if [ "$fails" -ne 0 ]; then
  echo "$fails check(s) failed; nginx error log:" >&2
  grep -v 'connect() failed' "$work/error.log" >&2 || true
  exit 1
fi
echo "all checks passed"
