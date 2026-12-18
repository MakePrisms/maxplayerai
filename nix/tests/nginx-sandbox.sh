# shellcheck shell=bash
# Shared by the nginx behavioural tests (nix/tests/maintenance.sh, nix/tests/admin-lockdown.sh): turns
# the relay box's REAL generated nginx.conf into one a build sandbox can run. Source it, then call
#
#   nginx_sandbox_conf '<nginx ExecStart>' <work dir> <443 port> <80 port> <upstream port>
#
# which writes <work dir>/nginx.conf, rewritten only where a sandbox must differ: loopback ports instead
# of 80/443 and the relay/registration ports, no TLS certificates (so every vhost speaks plain HTTP and
# is chosen by the Host header, as after the TLS handshake on the box), a private pid/temp/state dir,
# and a 2 s instead of 60 s http-level proxy_read_timeout. Every rewrite must apply where expected, or
# the test would silently run a different config.

nginx_sandbox_conf() {
  local exec_start="$1" work="$2" port="$3" port80="$4" upstream="$5" conf_in pattern
  conf_in="$(sed -n "s/.* -c '\([^']*\)'.*/\1/p" <<<"$exec_start")"
  [ -f "$conf_in" ] || {
    echo "no nginx.conf in: $exec_start" >&2
    return 1
  }
  # The catch-all's default_server listens are rewritten when present but not required, so a config
  # without the catch-all still runs and the tests that need it fail on behaviour, not here.
  for pattern in '/var/lib/maxplayer-maintenance' 'listen 0.0.0.0:443 ssl ;' 'listen 0.0.0.0:80 ;' \
    'proxy_read_timeout      60s;' '127.0.0.1:3000;' '127.0.0.1:3100;'; do
    grep -qF "$pattern" "$conf_in" || {
      echo "generated nginx.conf no longer contains: $pattern (update nix/tests/nginx-sandbox.sh)" >&2
      return 1
    }
  done
  mkdir -p "$work/state"
  sed \
    -e "s#/var/lib/maxplayer-maintenance#$work/state#g" \
    -e "s#^pid .*#pid $work/nginx.pid;#" \
    -e "s#listen 0.0.0.0:443 ssl ;#listen 127.0.0.1:$port ;#" \
    -e "s#listen 0.0.0.0:80 ;#listen 127.0.0.1:$port80 ;#" \
    -e "s#listen 0.0.0.0:443 ssl default_server ;#listen 127.0.0.1:$port default_server ;#" \
    -e "s#listen 0.0.0.0:80 default_server ;#listen 127.0.0.1:$port80 default_server ;#" \
    -e '/listen \[::0\]/d' \
    -e '/ssl_certificate/d' -e '/ssl_trusted_certificate/d' -e '/ssl_reject_handshake/d' \
    -e 's#proxy_read_timeout      60s;#proxy_read_timeout      2s;#' \
    -e "s#127.0.0.1:3000;#127.0.0.1:$upstream;#g" -e "s#127.0.0.1:3100;#127.0.0.1:$upstream;#g" \
    -e "s#^http {#http {\n\tclient_body_temp_path $work/t1; proxy_temp_path $work/t2; fastcgi_temp_path $work/t3; uwsgi_temp_path $work/t4; scgi_temp_path $work/t5;#" \
    "$conf_in" >"$work/nginx.conf"
}
