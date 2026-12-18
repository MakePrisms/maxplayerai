#!/usr/bin/env bash
# End-to-end test of scripts/relay-admin against a real buzz-relay with the relay box's admin settings
# (BUZZ_ADMIN_HOST=admin.localhost:3000, BUZZ_ADMIN_AUTH=nip98, RELAY_URL=wss://relay.maxplayer.ai, an
# owner key and no RELAY_OPERATOR_PUBKEYS) on a disposable Postgres + Redis. The relay binds a random
# loopback port and relay-admin reaches it with RELAY_ADMIN_TUNNEL_PORT, exactly as through
# `ssh -L <port>:127.0.0.1:3000`. Manual (needs a built relay), not run by CI:
#
#   cargo build --manifest-path crates/buzz/Cargo.toml -p buzz-relay --bin buzz-relay
#   scripts/relay-admin-e2e.sh crates/buzz/target/debug/buzz-relay
#
# needs on PATH: initdb, pg_ctl, psql, redis-server, nak, curl, jq
set -euo pipefail

relay_bin="$(realpath "$1")"
here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
admin="$here/relay-admin"
work="$(mktemp -d)"
pgport=$((20000 + RANDOM % 20000))
port=$((40000 + RANDOM % 20000))
relay_pid=
cleanup() {
  [ -z "$relay_pid" ] || kill "$relay_pid" 2>/dev/null || true
  pg_ctl -D "$work/pg" -m immediate stop >/dev/null 2>&1 || true
  [ ! -f "$work/redis.pid" ] || kill "$(cat "$work/redis.pid")" 2>/dev/null || true
  rm -rf "$work"
}
trap cleanup EXIT
# The relay talks to loopback only; a proxy would intercept curl.
unset HTTP_PROXY HTTPS_PROXY http_proxy https_proxy ALL_PROXY all_proxy

initdb -D "$work/pg" --auth=trust --no-locale --encoding=UTF8 >"$work/initdb.log"
pg_ctl -D "$work/pg" -l "$work/pg.log" -o "-k $work -c listen_addresses=127.0.0.1 -p $pgport" start >/dev/null
redis-server --port 0 --unixsocket "$work/redis.sock" --daemonize yes --pidfile "$work/redis.pid" \
  --logfile "$work/redis.log" --save '' --appendonly no
db="postgresql://$(id -un)@127.0.0.1:$pgport/postgres"

owner_sec="$(nak key generate)"
owner_pub="$(nak key public "$owner_sec")"
other_sec="$(nak key generate)"
target_sec="$(nak key generate)"
target_pub="$(nak key public "$target_sec")"
target_npub="$(nak encode npub "$target_pub")"

RELAY_URL=wss://relay.maxplayer.ai DATABASE_URL="$db" REDIS_URL="redis+unix://$work/redis.sock" \
  BUZZ_BIND_ADDR="127.0.0.1:$port" BUZZ_HEALTH_PORT=0 BUZZ_METRICS_PORT=0 \
  BUZZ_RELAY_PRIVATE_KEY="$(nak key generate)" BUZZ_AUTO_MIGRATE=true BUZZ_OPEN_READ=true \
  BUZZ_REQUIRE_RELAY_MEMBERSHIP=true BUZZ_GIT_CONFORMANCE_PROBE=false BUZZ_S3_ENDPOINT=http://127.0.0.1:1 \
  BUZZ_GIT_REPO_PATH="$work/git" BUZZ_GIT_PACK_CACHE_PATH="$work/packs" \
  RELAY_OWNER_PUBKEY="$owner_pub" BUZZ_ADMIN_HOST=admin.localhost:3000 BUZZ_ADMIN_AUTH=nip98 \
  "$relay_bin" >"$work/relay.log" 2>&1 &
relay_pid=$!
for _ in $(seq 300); do
  curl -s -o /dev/null --connect-to "admin.localhost:3000:127.0.0.1:$port" http://admin.localhost:3000/ && break
  kill -0 "$relay_pid" 2>/dev/null || { tail -30 "$work/relay.log" >&2; exit 1; }
  sleep 0.2
done

fails=0
check() { # <name> <expected> <actual>
  if [ "$2" = "$3" ]; then echo "ok   $1"; else
    echo "FAIL $1: expected [$2], got [$3]"
    fails=$((fails + 1))
  fi
}
# ra <signer> <args...> -> "<exit code> <first line of stdout+stderr>"
ra() {
  local signer="$1" out code=0
  shift
  out="$(RELAY_ADMIN_SIGNER="$signer" RELAY_ADMIN_TUNNEL_PORT="$port" "$admin" "$@" 2>&1)" || code=$?
  printf '%s\n' "$out" >>"$work/ra.log"
  echo "$code $(head -1 <<<"$out")"
}
banned_rows() {
  psql -tA "$db" -c "SELECT count(*) FROM community_bans WHERE pubkey = decode('$1','hex') AND banned"
}

echo "# owner key (break-glass operator) through the 'tunnel'"
check "restrictions, none yet" "0" "$(RELAY_ADMIN_SIGNER="$owner_sec" RELAY_ADMIN_TUNNEL_PORT="$port" "$admin" restrictions | jq '.restrictions // .items // . | length')"
check "ban by npub" "0 banned $target_pub on relay.maxplayer.ai" "$(ra "$owner_sec" ban "$target_npub" leaked key | sed 's/ (requestId .*//')"
check "ban row written" 1 "$(banned_rows "$target_pub")"
check "restrictions lists the key" true "$(RELAY_ADMIN_SIGNER="$owner_sec" RELAY_ADMIN_TUNNEL_PORT="$port" "$admin" restrictions | jq --arg k "$target_pub" 'tostring | contains($k)')"
check "two identical requests back to back both succeed (fresh event ids)" "0 0" "$(ra "$owner_sec" restrictions | cut -d' ' -f1) $(ra "$owner_sec" restrictions | cut -d' ' -f1)"
check "ban again is accepted (idempotent)" 0 "$(ra "$owner_sec" ban "$target_pub" leaked key | cut -d' ' -f1)"
check "unban" "0 unbanned $target_pub on relay.maxplayer.ai" "$(ra "$owner_sec" unban "$target_pub")"
check "ban row lifted" 0 "$(banned_rows "$target_pub")"
check "unban again -> refused 409" "1 relay-admin: unban refused: HTTP 409" "$(ra "$owner_sec" unban "$target_pub")"
check "banning the owner -> refused 409 (staff)" "1 relay-admin: ban refused: HTTP 409" "$(ra "$owner_sec" ban "$owner_pub" x)"

echo "# refusals"
check "a non-staff key -> 403" "1 relay-admin: ban refused: HTTP 403" "$(ra "$other_sec" ban "$target_pub" x)"
check "and wrote nothing" 0 "$(banned_rows "$target_pub")"
check "signed for another admin URL -> 401" "1 relay-admin: restrictions refused: HTTP 401" "$(RELAY_ADMIN_URL=http://admin.localhost:3001 RELAY_ADMIN_TUNNEL_PORT="$port" ra "$owner_sec" restrictions)"
check "bad key argument -> exit 1, nothing sent" "1 relay-admin: expected an npub or 64 lowercase hex characters, got: nope" "$(ra "$owner_sec" ban nope)"
check "no signer -> exit 1" "1 relay-admin: set RELAY_ADMIN_SIGNER to your operator key's bunker:// URL (or nsec)" "$(ra "" restrictions)"
check "no tunnel -> exit 1 naming the tunnel" 1 "$(RELAY_ADMIN_SIGNER="$owner_sec" RELAY_ADMIN_TUNNEL_PORT=1 "$admin" restrictions >/dev/null 2>&1; echo $?)"

echo "# a correctly signed request is refused under any Host but adminHost (what nginx would forward)"
url="http://admin.localhost:3000/api/admin/v1/members/restrictions?communityHost=relay.maxplayer.ai"
for host in relay.maxplayer.ai admin.localhost "127.0.0.1:$port" ADMIN.localhost:3001; do
  ev="$(NOSTR_SECRET_KEY="$owner_sec" nak event -k 27235 -c '' -t "u=$url" -t method=GET -t "nonce=$host" </dev/null)"
  check "Host $host -> 403" 403 "$(curl -s -o /dev/null -w '%{http_code}' -H "Host: $host" -H "Authorization: Nostr $(printf %s "$ev" | base64 | tr -d '\n')" "http://127.0.0.1:$port/api/admin/v1/members/restrictions?communityHost=relay.maxplayer.ai")"
done
ev="$(NOSTR_SECRET_KEY="$owner_sec" nak event -k 27235 -c '' -t "u=$url" -t method=GET -t nonce=upper </dev/null)"
check "Host ADMIN.LOCALHOST:3000 (case-insensitive match) -> 200" 200 "$(curl -s -o /dev/null -w '%{http_code}' -H "Host: ADMIN.LOCALHOST:3000" -H "Authorization: Nostr $(printf %s "$ev" | base64 | tr -d '\n')" "http://127.0.0.1:$port/api/admin/v1/members/restrictions?communityHost=relay.maxplayer.ai")"

echo "# a signed request is good once"
url="http://admin.localhost:3000/api/admin/v1/members/restrictions?communityHost=relay.maxplayer.ai"
ev="$(NOSTR_SECRET_KEY="$owner_sec" nak event -k 27235 -c '' -t "u=$url" -t method=GET </dev/null)"
auth="Authorization: Nostr $(printf %s "$ev" | base64 | tr -d '\n')"
check "first use -> 200" 200 "$(curl -s -o /dev/null -w '%{http_code}' --connect-to "admin.localhost:3000:127.0.0.1:$port" -H "$auth" "$url")"
check "replay -> 401" 401 "$(curl -s -o /dev/null -w '%{http_code}' --connect-to "admin.localhost:3000:127.0.0.1:$port" -H "$auth" "$url")"
old="$(NOSTR_SECRET_KEY="$owner_sec" nak event -k 27235 -c '' --ts "$(($(date +%s) - 300))" -t "u=$url" -t method=GET </dev/null)"
check "a 5-minute-old signature -> 401" 401 "$(curl -s -o /dev/null -w '%{http_code}' --connect-to "admin.localhost:3000:127.0.0.1:$port" -H "Authorization: Nostr $(printf %s "$old" | base64 | tr -d '\n')" "$url")"

if [ "$fails" -ne 0 ]; then
  echo "$fails check(s) failed. relay-admin output:" >&2
  cat "$work/ra.log" >&2
  grep -iE 'admin|error' "$work/relay.log" | tail -20 >&2 || true
  exit 1
fi
echo "all checks passed"
