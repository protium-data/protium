#!/usr/bin/env bash
# Keep the CLI used by benchmarks and downstream tests at the same revision.
set -euo pipefail
revision=66963d4b3f24959a87db0b68bd0417916b5e8da6
exec python3 "$(dirname "$0")/downstream.py" "$revision" "$@"
