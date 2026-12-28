#!/usr/bin/env bash
# Keep the CLI used by benchmarks and downstream tests at the same revision.
set -euo pipefail
revision=decf883690a17d401ebb3999ef80c685e5aa1f16
exec python3 "$(dirname "$0")/downstream.py" "$revision" "$@"
