#!/usr/bin/env bash
# Keep the CLI used by benchmarks and downstream tests at the same revision.
set -euo pipefail
revision=3fc4692695505e4d2683167b7915aae857bdbd02
exec python3 "$(dirname "$0")/downstream.py" "$revision" "$@"
