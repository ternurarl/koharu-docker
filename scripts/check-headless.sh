#!/usr/bin/env bash
set -euo pipefail

# Shared verification entrypoint for the headless server and pipeline worker.
# Run locally before committing and in `.github/workflows/lint.yml`.

cargo check \
  -p koharu --no-default-features --features headless \
  -p koharu-pipeline --bin pipeline-task

cargo clippy --no-deps \
  -p koharu --no-default-features --features headless \
  -p koharu-rpc \
  -p koharu-pipeline --bin pipeline-task \
  -- -D warnings

cargo clippy --no-deps \
  -p koharu-ml \
  -p koharu-pipeline \
  --lib \
  -- -D warnings -A clippy::all

cargo test \
  -p koharu-ml \
  -p koharu-pipeline \
  -p koharu-renderer \
  -p koharu-leptonica \
  -p koharu-runtime \
  -p koharu-translator \
  -p koharu-rpc \
  --lib
