#!/usr/bin/env bash
# Keep the CLI used by benchmarks and downstream tests at the same revision.
set -euo pipefail
revision=9e29dd50661190e1df8c080422bdfa74aa962092
exec python3 "$(dirname "$0")/downstream.py" "$revision" "$@"
