#!/usr/bin/env bash
# Reproduces the measured figures in the README: the accuracy tables, then peak throughput against oha,
# the highest open-loop rate at which the schedule is kept, and the stall comparison.
#
#   scripts/bench.sh
#
# Environment:
#   LAG_LIMIT       the generator's lag limit (default 5ms)
#   CONNS, SECS     connections (default 64) and seconds per run (default 8)
#   PORT            the port of the server this script starts on 127.0.0.1 (default 41500)
#   OHA             the oha binary (default: oha from PATH)
#   SKIP_BUILD      use an existing release build
#   SKIP_ACCURACY   leave out the accuracy tests
#
# The load generator and the server run on the same machine and share its CPUs, so the figures describe
# this pair, not either program alone. All load goes to servers this script starts on 127.0.0.1. Run it on
# a machine that is otherwise idle: the generator checks itself and a busy machine makes it say so.
set -euo pipefail
cd "$(dirname "$0")/.."
[ -n "${SKIP_BUILD:-}" ] || cargo build --release --locked
if [ -z "${SKIP_ACCURACY:-}" ]; then
    echo "## Accuracy against a known truth (cargo test --locked --test accuracy -- --nocapture --test-threads=1)"
    echo
    if out=$(cargo test --locked --test accuracy -- --nocapture --test-threads=1 2>&1); then status=passed; else status=FAILED; fi
    echo "$out" | grep -E '^(\||attempt|test )' || true
    echo "accuracy tests $status"
    echo
fi
exec python3 -I scripts/bench.py
