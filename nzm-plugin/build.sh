#!/bin/bash
# Build the NZM WASM plugin for Zellij.
#
# Outputs: target/wasm32-wasip1/release/nzm_plugin.wasm
#
# Prerequisites:
#   rustup target add wasm32-wasip1

set -euo pipefail

cd "$(dirname "$0")"

echo "Building NZM WASM plugin..."
cargo build -p nzm-plugin --target wasm32-wasip1 --release

WASM="target/wasm32-wasip1/release/nzm_plugin.wasm"
if [ -f "$WASM" ]; then
    SIZE=$(ls -lh "$WASM" | awk '{print $5}')
    echo "✓ Built: $WASM ($SIZE)"
else
    echo "✗ Build failed: $WASM not found"
    exit 1
fi
