#!/usr/bin/env bash
# Test the profiler without building SDL, Dynarmic, or the guest runtime.
set -euo pipefail
cd "$(dirname "$0")/.."
tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT
cp src/{runtime_profile,env_flags,frame_timing}.rs "$tmp/"
cat > "$tmp/main.rs" <<'RUST'
#![allow(dead_code, unused_macros)]
macro_rules! log {
    ($($arg:tt)*) => { eprintln!($($arg)*); }
}
mod env_flags;
mod runtime_profile;
mod frame_timing;
RUST
# The full project is built separately for Windows and Android by CI.
rustc --edition 2021 --test "$tmp/main.rs" -o "$tmp/profiler-tests"
"$tmp/profiler-tests" --test-threads=1
