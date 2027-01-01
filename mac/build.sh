#!/bin/bash
# The app for the processor this runs on, or for BARFOO_ARCH, in dist/mac/barfoo.app. "mac/build.sh test" runs the tests instead.
set -euo pipefail
cd "$(dirname "$0")/.."
. mac/env.sh
if [ "${1:-}" = test ]; then
    shift
    exec cargo test --release --locked "$@"
fi
cargo build --release --locked
python3 mac/bundle.py "${CARGO_TARGET_DIR:-target}/$target/release/barfoo" "$deps" dist/mac/barfoo.app
