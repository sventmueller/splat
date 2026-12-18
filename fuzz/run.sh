#!/usr/bin/env bash
# Homebrew's cargo and rustc come first on the path, and the build needs the nightly compiler.
set -euo pipefail
seconds="${1:-60}"
cd "$(dirname "$0")/.."
nightly="$(rustup which --toolchain nightly rustc)"
build_dir="$(mktemp -d "${TMPDIR:-/tmp}/splat-fuzz-build.XXXXXX")"
trap 'rm -r -- "$build_dir"' EXIT
trap 'exit 130' INT
trap 'exit 143' TERM
export CARGO_BUILD_BUILD_DIR="$build_dir/intermediate" CARGO_INCREMENTAL=0
for target in reparse outputs bridge commands encoding git import notes; do
    RUSTC="$nightly" RUSTUP_TOOLCHAIN=nightly "$(dirname "$nightly")/cargo" fuzz run "$target" \
        --target-dir "$build_dir" --jobs 3 -- \
        -dict=fuzz/markdown.dict -max_len=2048 -max_total_time="$seconds" -print_final_stats=0
done
