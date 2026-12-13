#!/usr/bin/env bash
set -euo pipefail

cargo clippy --no-deps -p koharu --no-default-features --features headless -p koharu-rpc -p koharu-pipeline --bin pipeline-task -- -D warnings
cargo clippy --no-deps -p koharu-ml -p koharu-pipeline --lib -- -D warnings -A clippy::all
cargo test -p koharu-ml -p koharu-pipeline -p koharu-renderer -p koharu-leptonica -p koharu-runtime -p koharu-translator -p koharu-rpc --lib
