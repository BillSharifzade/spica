#!/usr/bin/env bash
# Reproduces every performance and accuracy figure in the README. About two minutes.
#
#   scripts/bench.sh
#
# Environment: LAG_LIMIT (default 5ms), SKIP_BUILD (use an existing release build), CONNS (default 64), SECS (default 8), PORT (default 41500), OHA (default oha).
# The load generator and the server run on the same machine and share its CPUs, so
# the figures describe this pair, not either program alone. All load goes to a
# server this script starts on 127.0.0.1.
set -euo pipefail
cd "$(dirname "$0")/.."
[ -n "${SKIP_BUILD:-}" ] || cargo build --release --locked
exec python3 -I scripts/bench.py
