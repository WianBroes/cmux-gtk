#!/bin/bash
# Prepare the checked-out revision. Activation always requires confirmation.
set -euo pipefail
repo=$(git -C "$(dirname "$0")" rev-parse --show-toplevel)
(
    cd "$repo"
    cargo test --release --bin cmux-app mobile
    cargo build --release --bin cmux-app --bin cmux
    python3 scripts/update-host.py stage "${CARGO_TARGET_DIR:-target}/release/cmux-app"
)
