#!/bin/sh
set -eu
[ "$1" = run ] || exit 64
shift
exec /usr/bin/docker run --pull=never --network=none "$@"
