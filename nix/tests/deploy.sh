#!/usr/bin/env bash
# Behavioural test for maxplayer-deploy (nix/deploy.nix), run by the flake check
# checks.x86_64-linux.relay-deploy (CI: the relay-maintenance job). It runs the relay box's real
# command and the real maxplayer-maintenance against stand-ins for curl, nix, nix-store,
# nixos-rebuild and systemctl, which log each call and fail on request ($work/fail/<name>).
#
# usage: deploy.sh <release.json of the relay config>
# needs on PATH: jq, maxplayer-deploy, maxplayer-maintenance
set -euo pipefail
relay_release="$1"

work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT
mkdir -p "$work"/{bin,run,state,old/etc/maxplayer,new/etc/maxplayer}
export work
export MAXPLAYER_MAINTENANCE_DIR="$work/state"
export MAXPLAYER_DEPLOY_CURRENT="$work/current" MAXPLAYER_DEPLOY_PROFILE="$work/profile"
export MAXPLAYER_DEPLOY_RUN_DIR="$work/run" MAXPLAYER_DEPLOY_TRIES=5 MAXPLAYER_DEPLOY_INTERVAL=0
export sha=aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa

stub() { # <name>, body on stdin
  { printf '#!%s\n' "$BASH"; echo 'echo "$(basename "$0") $*" >>"$work/log"'; cat; } >"$work/bin/$1"
  chmod +x "$work/bin/$1"
}
stub curl <<'STUB'
url="${*: -1}"
case "$url" in
  */commits/tags/relay-v9) echo "{\"sha\":\"$sha\"}" ;;
  */commits/*) exit 22 ;;
  */compare/main...*) echo "{\"status\":\"$(cat "$work/relation")\"}" ;;
  */git/matching-refs/*) cat "$work/tags" ;;
  https://relay.maxplayer.ai/*)
    # fail/health: the HTTP codes to answer first, one per line; the last one repeats
    code=200
    if [ -s "$work/fail/health" ]; then
      code="$(head -n 1 "$work/fail/health")"
      [ "$(wc -l <"$work/fail/health")" = 1 ] || sed -i 1d "$work/fail/health"
    fi
    printf %s "$code"
    ;;
  *) echo "unexpected url $url" >&2; exit 99 ;;
esac
STUB
stub nix <<'STUB'
printf %s "$work/new"
STUB
stub nix-store <<'STUB'
[ ! -e "$work/fail/cache" ] || exit 1
STUB
stub nixos-rebuild <<'STUB'
maxplayer-maintenance status >"$work/flag-during-switch"
[ ! -e "$work/fail/hangup" ] || kill -HUP "$PPID"
if [ -e "$work/fail/linger" ]; then sleep 60 & echo $! >"$work/linger-pid"; fi
[ -e "$work/fail/activate" ] || ln -sfn "${*: -1}" "$work/current"
ln -sfn "${*: -1}" "$work/profile"
[ ! -e "$work/fail/switch" ] || exit 4
STUB
stub systemctl <<'STUB'
case "$1" in
  start) [ ! -e "$work/fail/backup" ] || exit 1 ;;
  is-active) [ ! -e "$work/fail/unit" ] || exit 3 ;;
  --no-pager) [ "${*: -1}" != --failed ] || echo "some-timer.service failed" ;;
esac
STUB
export PATH="$work/bin:$PATH"

fails=0
check() { # <name> <expected> <actual>
  if [ "$2" = "$3" ]; then
    echo "ok   $1"
  else
    echo "FAIL $1: expected [$2], got [$3]"
    fails=$((fails + 1))
  fi
}
manifest() { # <system> <migration>...
  local system="$1"
  shift
  printf '%s\n' "$@" | jq -Rn --arg sha "$sha" '{revision: $sha, migrations: [inputs]}' >"$work/$system/etc/maxplayer/release.json"
}
tags() { # "<tag> <object type> <sha>"...
  printf '%s\n' "$@" | jq -Rn '[inputs | split(" ") | {ref: "refs/tags/\(.[0])", object: {type: .[1], sha: .[2]}}]' >"$work/tags"
}
reset() {
  rm -rf "$work/fail" "$work/log" "$work/state/active.json" "$work/flag-during-switch"
  mkdir "$work/fail"
  touch "$work/log"
  echo behind >"$work/relation"
  tags "relay-v10 commit b" "relay-v9 commit $sha"
  ln -sfn "$work/old" "$work/current"
  ln -sfn "$work/old" "$work/profile"
  manifest old "buzz/1.sql x" "buzz/2.sql y"
  manifest new "buzz/1.sql x" "buzz/2.sql y"
}
run() { # <args> -> exit code in $code, output in $work/out
  code=0
  maxplayer-deploy "$@" >"$work/out" 2>&1 || code=$?
}
logged() { grep -qE -- "$1" "$work/log" && echo yes || echo no; }
said() { grep -qF -- "$1" "$work/out" && echo yes || echo no; }
called() { grep -cE -- "$1" "$work/log" || true; }
flag() { maxplayer-maintenance status | jq -r '.reason? // empty' 2>/dev/null || echo off; }
untouched() { # <name>: no backup, no window, no switch
  check "$1: nothing was changed" "0 0 off" "$(called '^systemctl start') $(called '^nixos-rebuild') $(flag)"
}

echo "# a normal deploy"
reset
run relay-v9
check "exit 0" 0 "$code"
check "says it is healthy" yes "$(said 'relay-v9 is deployed and healthy')"
check "evaluates the commit, not the tag" 1 "$(called "^nix eval --raw github:MakePrisms/maxplayerai/$sha#")"
check "switches to the downloaded system" 1 "$(called "^nixos-rebuild switch --no-reexec --store-path $work/new\$")"
check "no GitHub or nix call once the backups run" no \
  "$(sed '1,/^systemctl start/d' "$work/log" | grep -qE 'api.github.com|^nix ' && echo yes || echo no)"
check "waits for both backups by name" 1 "$(called '^systemctl start buzz-relay-backup.service buzz-relay-backup-maxplayer_registration.service$')"
check "order: download, backup, switch" "nix-store systemctl nixos-rebuild" \
  "$(grep -E '^(nix-store|systemctl start|nixos-rebuild)' "$work/log" | cut -d' ' -f1 | xargs)"
check "the window is on during the switch" "relay upgrade" "$(jq -r .reason "$work/flag-during-switch")"
check "the window is off after it" off "$(flag)"
check "asks this box, not DNS" yes "$(logged '--resolve relay.maxplayer.ai:443:127.0.0.1 https://relay.maxplayer.ai/health')"
check "checks the registration service" yes "$(logged 'https://relay.maxplayer.ai/account/health')"
for unit in buzz-relay maxplayer-reviewer maxplayer-registration nginx; do
  check "checks $unit" yes "$(logged "^systemctl is-active --quiet $unit.service")"
done

echo "# again: only the checks, and our leftover window ends"
: >"$work/log"
maxplayer-maintenance on 20 relay upgrade >/dev/null
run relay-v9
check "exit 0" 0 "$code"
check "no second switch or backup" "0 0" "$(called '^nixos-rebuild') $(called '^systemctl start')"
check "our window is off" off "$(flag)"
maxplayer-maintenance on 20 planned reboot >/dev/null
run relay-v9
check "someone else's window stays" "planned reboot" "$(flag)"

echo "# somebody else's window is kept during a deploy"
reset; maxplayer-maintenance on 60 planned reboot >/dev/null; before="$(maxplayer-maintenance status)"; run relay-v9
check "deploys, says so, and leaves it unchanged" "0 yes" "$code $(said 'window "planned reboot" is still on')"
check "same window during the switch" "$before" "$(cat "$work/flag-during-switch")"
check "same window after it" "$before" "$(maxplayer-maintenance status)"

echo "# the SSH session drops during the switch"
reset; touch "$work/fail/hangup"
maxplayer-deploy relay-v9 2>&1 | sed '/Switching to/q' >/dev/null || true
check "the deploy still ends well" "yes off" "$(grep -q 'relay-v9 is deployed and healthy' "$work/run/maxplayer-deploy.log" && echo yes || echo no) $(flag)"

echo "# the switch leaves a process behind that holds the output open"
reset; touch "$work/fail/linger"; SECONDS=0
maxplayer-deploy relay-v9 2>&1 | sed '/is deployed and healthy/q' >/dev/null || true
check "the deploy still ends, and the lock is free" "yes 0" \
  "$([ "$SECONDS" -lt 40 ] && echo yes || echo no) $(flock -n "$work/run/maxplayer-deploy.lock" true && echo 0 || echo 1)"
kill "$(cat "$work/linger-pid")"

echo "# --check"
reset
run relay-v9 --check
check "exit 0" 0 "$code"
check "downloads" 1 "$(called '^nix-store --realise')"
untouched "--check"

echo "# refusals before anything changes"
reset; echo diverged >"$work/relation"; run relay-v9
check "tag not on main -> 1" "1 yes" "$code $(said 'is not on main')"; untouched "not on main"
reset; echo ahead >"$work/relation"; run relay-v9
check "tag ahead of main -> 1" "1 yes" "$code $(said 'is not on main')"; untouched "ahead of main"
reset; run relay-v8
check "unknown tag -> 1" "1 yes" "$code $(said 'no such tag')"; untouched "unknown tag"
reset; touch "$work/fail/cache"; run relay-v9
check "not in the cache -> 1" "1 yes" "$code $(said 'not in the binary cache')"; untouched "not cached"
reset; touch "$work/fail/backup"; run relay-v9
check "failed backup -> 1" "1 yes" "$code $(said 'a backup failed')"
check "failed backup: no switch, no window" "0 off" "$(called '^nixos-rebuild') $(flag)"
reset
exec 7>"$work/run/maxplayer-deploy.lock"; flock 7; run relay-v9; exec 7>&-
check "a second deploy at once -> 1" "1 yes" "$code $(said 'still running')"; untouched "locked"

echo "# migrations"
reset; manifest new "buzz/1.sql x" "buzz/2.sql y" "buzz/3.sql z"; run relay-v9
check "new migration -> 1, named" "1 yes" "$code $(said 'buzz/3.sql')"; untouched "new migration"
run relay-v9 --migrations-rehearsed
check "--migrations-rehearsed deploys it" "0 1" "$code $(called '^nixos-rebuild')"
reset; manifest new "buzz/1.sql x"; run relay-v9 --migrations-rehearsed
check "missing migration (downgrade) -> 1 even when rehearsed" "1 yes" "$code $(said 'buzz/2.sql')"; untouched "downgrade"
reset; manifest new "buzz/1.sql x" "buzz/2.sql CHANGED"; run relay-v9 --migrations-rehearsed
check "edited migration -> 1 even when rehearsed" "1 yes" "$code $(said 'buzz/2.sql')"; untouched "edited migration"
reset; rm "$work/old/etc/maxplayer/release.json"; run relay-v9
check "running system without a list -> 1" "1 yes" "$code $(said 'does not list its migrations')"; untouched "no list"
run relay-v9 --migrations-rehearsed
check "and deploys with the flag" 0 "$code"
reset; rm "$work/new/etc/maxplayer/release.json"; run relay-v9 --migrations-rehearsed
check "target older than the command -> 1" "1 yes" "$code $(said 'older than this command')"; untouched "old target"

for bad in old new; do
  for text in '{"migrations":[' '{}'; do
    reset; echo "$text" >"$work/$bad/etc/maxplayer/release.json"; run relay-v9 --migrations-rehearsed
    check "unreadable list ($bad, $text) -> 1" "1 yes" "$code $(said 'cannot read the migrations')"; untouched "unreadable list"
  done
done

echo "# failures after the switch keep the window on"
undo="undo:       nixos-rebuild switch --no-reexec --store-path $work/old"
for f in "health 502" "health 302" "health 204" unit activate; do
  # shellcheck disable=SC2086
  set -- $f
  reset; echo "${2:-}" >"$work/fail/$1"; run relay-v9
  check "$f -> 1, window on, undo names the old system" "1 relay upgrade yes no" "$code $(flag) $(said "$undo") $(said 'restore the backup')"
done
reset; echo 502 >"$work/fail/health"; run relay-v9
check "our window: says how to end it; logs name every service" "yes yes" \
  "$(said 'healthy again:  maxplayer-maintenance off') $(said 'journalctl -u buzz-relay.service -u maxplayer-reviewer.service')"
reset; echo 502 >"$work/fail/health"; maxplayer-maintenance on 60 planned reboot >/dev/null; run relay-v9
check "somebody else's window: does not say to end it" "1 no yes planned reboot" \
  "$code $(said 'maxplayer-maintenance off') $(said 'is not from this deploy') $(flag)"
reset; echo 502 >"$work/fail/health"; manifest new "buzz/1.sql x" "buzz/2.sql y" "buzz/3.sql z"; run relay-v9 --migrations-rehearsed
check "with new migrations the undo says to restore first" "1 yes" "$code $(said 'restore the backup')"
reset; echo 502 >"$work/fail/health"; run relay-v9 --migrations-rehearsed
check "without new migrations it does not" "1 no" "$code $(said 'restore the backup')"
reset; printf '%s\n' 502 502 200 >"$work/fail/health"; run relay-v9
check "a service that needs a moment is fine" "0 off" "$code $(flag)"
# two endpoints a round: two good rounds, one bad one, then only two more good ones
reset; printf '%s\n' 200 200 200 200 502 200 >"$work/fail/health"; run relay-v9
check "good rounds must be in a row" "1 relay upgrade" "$code $(flag)"
reset; touch "$work/fail/switch"; run relay-v9
check "nixos-rebuild error but healthy -> 1, failed units named, window off" "1 yes yes off" \
  "$code $(said 'reported an error') $(said 'some-timer.service failed') $(flag)"

echo "# status and usage"
reset; run status
check "status names the deployed tag" yes "$(said "deployed: relay-v9 (commit $sha)")"
check "status sorts v10 after v9" yes "$(said 'newest:   relay-v10')"
tags "relay-v10 commit b" "relay-v9 tag c" "relay-v11-test commit $sha" "relay-vfoo commit $sha"; run status
check "status resolves an annotated tag, ignores other names" "yes yes" "$(said "deployed: relay-v9 (commit $sha)") $(said 'newest:   relay-v10')"
rm "$work/old/etc/maxplayer/release.json"; run status
check "status without a list" "0 yes" "$code $(said 'no known tag (commit unknown)')"
for args in "" "v9" "relay-v" "relay-v09" "relay-v9;id" "relay-v9 --force" "status x"; do
  # shellcheck disable=SC2086
  run $args
  check "usage error: '$args' -> 2" 2 "$code"
done

echo "# the relay config's own release.json"
check "lists every migration of both databases" "$EXPECTED_MIGRATIONS" "$(jq '.migrations | length' "$relay_release")"
check "both databases" "buzz maxplayer_registration" "$(jq -r '.migrations[] | split("/")[0]' "$relay_release" | sort -u | xargs)"

if [ "$fails" -ne 0 ]; then
  echo "$fails check(s) failed; last output:" >&2
  cat "$work/out" >&2
  exit 1
fi
echo "all checks passed"
