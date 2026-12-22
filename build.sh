#!/bin/sh
# Release build for Linux without the builder's home folder in it. Rust puts the source paths of
# every crate into its error messages, and stripping leaves them there; a plain
# "cargo build --release" works, but carries them. Arguments go to cargo, for example
# ./build.sh --no-default-features
set -eu
cd "$(dirname "$0")"
home=${HOME%/}
export RUSTFLAGS="${RUSTFLAGS:+$RUSTFLAGS }--remap-path-prefix=$home=~"

# cargo says where it put the program, which --target, --target-dir and its settings change.
log=$(mktemp)
trap 'rm -f "$log"' EXIT
cargo build --release --locked --message-format=json-render-diagnostics "$@" > "$log"
out=$(sed -n 's/.*"executable":"\([^"]*\)".*/\1/p' "$log" | tail -n 1)
[ -f "$out" ] || { echo "build.sh: cargo built no program" >&2; exit 1; }
./check-personal.sh "$out"
echo "Built $out"
