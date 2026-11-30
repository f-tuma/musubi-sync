#!/usr/bin/env bash
# Runs the LazyFS power-loss test (docs/plan/phase3.md chapter 9, K2):
#   scripts/powerloss/run.sh <lazyfs binary> <rounds> [seed]
# Build the binary with scripts/powerloss/build-lazyfs.sh. Fails unless the
# test ran and reported every round: a run that did not happen never passes.
set -euo pipefail

lazyfs=${1:?usage: run.sh <lazyfs binary> <rounds> [seed]}
rounds=${2:?usage: run.sh <lazyfs binary> <rounds> [seed]}
test -x "$lazyfs"
work=$(mktemp -d "${TMPDIR:-/tmp}/musubi-powerloss.XXXXXX")
log=$work.log
cd "$(dirname "$0")/../.."

export MUSUBI_LAZYFS=$lazyfs MUSUBI_PL_WORK=$work MUSUBI_PL_ROUNDS=$rounds
if [ -n "${3:-}" ]; then export MUSUBI_PL_SEED=$3; fi
set +e
cargo test --release -p musubi-store-sqlite --features crash-points --test powerloss \
  -- --ignored --exact powerloss --nocapture --test-threads=1 2>&1 | tee "$log"
status=${PIPESTATUS[0]}
set -e
if [ "$status" -ne 0 ]; then
  echo "powerloss: FAILED (exit $status); node left in $work, LazyFS log $work/lazyfs.log" >&2
  exit 1
fi
if ! grep -qxE "powerloss: ok rounds=$rounds hung=[0-9]+ .*" "$log"; then
  echo "powerloss: FAILED: no report of $rounds rounds in $log" >&2
  exit 1
fi
rm -rf "$work"
grep "^powerloss:" "$log"
