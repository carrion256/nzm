#!/bin/sh
set -eu

cd "$(dirname "$0")/.."

cargo build -p nzm-plugin --target wasm32-wasip1 --release

wasm="target/wasm32-wasip1/release/nzm_plugin.wasm"
test -f "$wasm"
printf 'Built: %s (%s bytes)\n' "$wasm" "$(stat -c %s "$wasm")"
