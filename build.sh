#!/bin/sh
# Release build for Linux without the builder's home folder in it. Rust puts the source paths of
# every crate into its error messages, and stripping leaves them there; a plain
# "cargo build --release" works, but carries them. Arguments go to cargo, for example
# ./build.sh --no-default-features
set -eu
cd "$(dirname "$0")"
home=${HOME%/}
export RUSTFLAGS="${RUSTFLAGS:+$RUSTFLAGS }--remap-path-prefix=$home=~"
cargo build --release --locked "$@"

# Where cargo put it, unless told otherwise by --target or --target-dir.
out=${CARGO_TARGET_DIR:-target}/release/barfoo
if grep -aqF "$home/" "$out"; then
    echo "build.sh: $out still contains $home" >&2
    exit 1
fi
echo "Built $out"
