#!/usr/bin/env bash
# Runs the LazyFS power-loss tests (docs/plan/phase3.md chapter 9, K2 and
# K10): the store's accept log and the whole node over the fake Google.
#   scripts/powerloss/run.sh <lazyfs binary> <rounds> [seed]
# Build the binary with scripts/powerloss/build-lazyfs.sh. Fails unless each
# test ran and reported every round: a run that did not happen never passes.
set -euo pipefail

lazyfs=${1:?usage: run.sh <lazyfs binary> <rounds> [seed]}
rounds=${2:?usage: run.sh <lazyfs binary> <rounds> [seed]}
test -x "$lazyfs"
cd "$(dirname "$0")/../.."

export MUSUBI_LAZYFS=$lazyfs MUSUBI_PL_ROUNDS=$rounds
if [ -n "${3:-}" ]; then export MUSUBI_PL_SEED=$3; fi

# run <name> <crate> <report regex>
run() {
  local work log status
  work=$(mktemp -d "${TMPDIR:-/tmp}/musubi-powerloss-$1.XXXXXX")
  log=$work.log
  set +e
  MUSUBI_PL_WORK=$work cargo test --release -p "$2" --features crash-points --test powerloss \
    -- --ignored --exact powerloss --nocapture --test-threads=1 2>&1 | tee "$log"
  status=${PIPESTATUS[0]}
  set -e
  if [ "$status" -ne 0 ]; then
    echo "$1: FAILED (exit $status); node left in $work, LazyFS log $work/lazyfs.log" >&2
    exit 1
  fi
  if ! grep -qxE "$3" "$log"; then
    echo "$1: FAILED: no report of $rounds rounds in $log" >&2
    exit 1
  fi
  rm -rf "$work"
  grep -E "^powerloss(-syncd)?:" "$log"
}

run store musubi-store-sqlite "powerloss: ok rounds=$rounds hung=[0-9]+ .*"
run syncd musubi-syncd "powerloss-syncd: ok rounds=$rounds .*"
