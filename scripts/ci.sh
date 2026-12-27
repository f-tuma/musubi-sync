#!/usr/bin/env bash
# Runs the checks of one commit on this machine: scripts/ci.sh --help
exec python3 "$(dirname "${BASH_SOURCE[0]}")/ci/runner.py" "$@"
