#!/bin/bash
# Install the NZM WASM plugin into Zellij's plugin directory.
#
# Usage: ./install.sh [API_URL]
#   API_URL defaults to http://127.0.0.1:7337

set -euo pipefail

cd "$(dirname "$0")"

PLUGIN_DIR="${HOME}/.local/share/zellij/plugins"
WASM="../target/wasm32-wasip1/release/nzm_plugin.wasm"

if [ ! -f "$WASM" ]; then
    echo "Plugin not built. Run ./build.sh first."
    exit 1
fi

mkdir -p "$PLUGIN_DIR"
cp "$WASM" "$PLUGIN_DIR/nzm_plugin.wasm"
echo "✓ Installed to $PLUGIN_DIR/nzm_plugin.wasm"

API_URL="${1:-http://127.0.0.1:7337}"
echo ""
echo "To use, add to your layout KDL:"
echo ""
echo "  plugin {"
echo "      path \"nzm_plugin.wasm\""
echo "      _ \"api_url=${API_URL}\""
echo "  }"
echo ""
echo "Or load at runtime:"
echo "  zellij action start-or-reload-plugin file:$PLUGIN_DIR/nzm_plugin.wasm"
