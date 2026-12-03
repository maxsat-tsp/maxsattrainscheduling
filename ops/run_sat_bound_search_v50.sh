#!/usr/bin/env bash
set -Eeuo pipefail
export SAT_BOUND_VARIANT=v50
exec /bin/bash "$(dirname "$0")/run_sat_bound_screen.sh" "$@"
