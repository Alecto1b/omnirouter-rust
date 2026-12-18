#!/usr/bin/env bash
# Starts the Node.js OmniRoute dashboard on demand next to the Rust proxy.
# Background services stay off so the dashboard never refreshes Codex/Kiro
# tokens concurrently with the Rust proxy (rotating refresh tokens).
set -euo pipefail

PORT="${OMNIROUTE_UI_PORT:-20129}"
NODE_BIN="${NODE_BIN:-$(command -v node)}"
OMNIROUTE_CLI="${OMNIROUTE_CLI:-$HOME/.npm-global/lib/node_modules/omniroute/bin/omniroute.mjs}"

if [[ ! -f "$OMNIROUTE_CLI" ]]; then
  echo "omniroute CLI not found at $OMNIROUTE_CLI (set OMNIROUTE_CLI)" >&2
  exit 1
fi
if ss -Hltn "sport = :$PORT" | grep -q .; then
  echo "port $PORT is already in use" >&2
  exit 1
fi

echo "OmniRoute dashboard: http://127.0.0.1:$PORT (Ctrl+C to stop)"
export OMNIROUTE_DISABLE_BACKGROUND_SERVICES=1
export PORT
exec "$NODE_BIN" "$OMNIROUTE_CLI" serve --no-open --port "$PORT"
