#!/usr/bin/env bash
set -euo pipefail
# Start Phone Station v2 MCP Gateway + HTTPS tunnel.
# Modes:
#   1) Cloudflare Named Tunnel (permanent custom domain):
#        TUNNEL_NAME=phone-station PUBLIC_URL=https://mcp.yourdomain.com ./scripts/start_permanent_tunnel.sh
#   2) Tailscale Funnel (permanent *.ts.net URL once Tailscale app is signed in):
#        USE_TAILSCALE=1 ./scripts/start_permanent_tunnel.sh
#   3) Default quick tunnel (trycloudflare.com):
#        ./scripts/start_permanent_tunnel.sh

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
PORT="${PORT:-19829}"

if ! curl -sf "http://127.0.0.1:${PORT}/health" >/dev/null 2>&1; then
  echo "Starting Phone Station MCP Gateway on 127.0.0.1:${PORT}..."
  PORT="$PORT" PUBLIC_URL="${PUBLIC_URL:-}" node "$ROOT/mcp-gateway/server.mjs" >> "$ROOT/mcp-gateway/state/gateway.out.log" 2>&1 &
  sleep 1
fi

if [[ -n "${TUNNEL_NAME:-}" ]]; then
  exec cloudflared tunnel run "$TUNNEL_NAME"
elif [[ "${USE_TAILSCALE:-0}" == "1" ]]; then
  exec tailscale funnel "$PORT"
else
  exec cloudflared tunnel --no-autoupdate --url "http://127.0.0.1:${PORT}"
fi
