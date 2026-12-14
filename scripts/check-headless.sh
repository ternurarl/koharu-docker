#!/usr/bin/env bash
set -euo pipefail

# One unit per command on purpose. A `--bin` filter applies to every selected
# package, so one invocation that mixes `-p koharu` with `--bin pipeline-task`
# compiles pipeline-task alone and never reaches the headless server or
# koharu-rpc. Each command denies warnings, so a warning in any of the three
# headless units exits non-zero.

# The headless server binary: koharu without the Tauri GUI.
cargo clippy --no-deps -p koharu --no-default-features --features headless -- -D warnings
# The REST + SSE transport the headless binary serves.
cargo clippy --no-deps -p koharu-rpc -- -D warnings
# The subprocess the server starts for every pipeline task.
cargo clippy --no-deps -p koharu-pipeline --bin pipeline-task -- -D warnings

cargo clippy --no-deps -p koharu-ml -p koharu-pipeline --lib -- -D warnings -A clippy::all
cargo test -p koharu-ml -p koharu-pipeline -p koharu-renderer -p koharu-leptonica -p koharu-runtime -p koharu-translator -p koharu-rpc --lib
