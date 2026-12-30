#!/bin/sh
set -eu
LC_ALL=C
export LC_ALL

repo_root=$(git rev-parse --show-toplevel)
exec node "$repo_root/tools/check-pins.mjs" "$@"
