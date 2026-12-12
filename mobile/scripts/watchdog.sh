#!/usr/bin/env bash
# Phone Station v2 — 24/7 Self-Healing Mac Watchdog (0 LLM tokens, runs every 60s via launchd)
# Checks & heals:
#   1) Local MCP Gateway (127.0.0.1:19829/health) -> launchctl kickstart if dead
#   2) Tailscale daemon + all 3 required Funnel paths (without touching /, :8443, :10000)
#   3) Public HTTPS health check ($PUBLIC_HEALTH_URL)
#   4) Companion Mac Station (:19826/ping)
#   5) Log file size cap (rotates > 10MB)

set -u
export PATH="${NODE_BIN_DIR:-$HOME/.local/bin}:/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin:$PATH"

UID_NUM="$(id -u)"
SOCK="${TAILSCALE_SOCK:-$HOME/.local/share/tailscale/tailscaled.sock}"
GW_LABEL="${GW_LABEL:-com.station.phone-gateway}"
GW_PLIST="${GW_PLIST:-$HOME/Library/LaunchAgents/${GW_LABEL}.plist}"
TS_LABEL="${TS_LABEL:-com.station.tailscaled}"
STATION_LABEL="${STATION_LABEL:-com.station.daemon}"
PUBLIC_HEALTH_URL="${PUBLIC_HEALTH_URL:-https://your-node.tailnet.ts.net/phone-station/health}"
LOG_DIR="${LOG_DIR:-$HOME/Library/Logs/station}"
LOG_FILE="${LOG_DIR}/phone-station-watchdog.log"
mkdir -p "$LOG_DIR"

log() {
  echo "$(date -u +"%Y-%m-%dT%H:%M:%SZ") [watchdog] $*" >> "$LOG_FILE"
}

# Rotate watchdog log if > 5 MB
if [[ -f "$LOG_FILE" ]] && [[ $(stat -f%z "$LOG_FILE" 2>/dev/null || echo 0) -gt 5242880 ]]; then
  mv "$LOG_FILE" "${LOG_FILE}.1"
fi

HEALED=0

# 1) Verify local MCP Gateway on 127.0.0.1:19829
if ! curl -sf --max-time 3 "http://127.0.0.1:19829/health" >/dev/null 2>&1; then
  log "HEAL: MCP Gateway offline on :19829 — restarting ${GW_LABEL}"
  launchctl kickstart -k "gui/${UID_NUM}/${GW_LABEL}" 2>/dev/null || \
    launchctl bootstrap "gui/${UID_NUM}" "$GW_PLIST" 2>/dev/null || true
  sleep 1.5
  HEALED=1
fi

# 2) Verify Tailscale daemon socket exists
if [[ ! -S "$SOCK" ]]; then
  log "HEAL: tailscaled socket missing — kickstarting ${TS_LABEL}"
  launchctl kickstart -k "gui/${UID_NUM}/${TS_LABEL}" 2>/dev/null || true
  sleep 2
  HEALED=1
fi

# 3) Verify all 3 Tailscale Funnel routes exist (non-destructive; never touches /, :8443, :10000)
if [[ -S "$SOCK" ]]; then
  FSTATUS="$(tailscale --socket="$SOCK" funnel status 2>/dev/null || true)"
  if ! echo "$FSTATUS" | grep -q "/phone-station"; then
    log "HEAL: restoring Tailscale Funnel /phone-station -> :19829"
    tailscale --socket="$SOCK" funnel --bg --set-path=/phone-station http://127.0.0.1:19829 >/dev/null 2>&1 || true
    HEALED=1
  fi
  if ! echo "$FSTATUS" | grep -q "/.well-known/oauth-protected-resource"; then
    log "HEAL: restoring Tailscale Funnel /.well-known/oauth-protected-resource"
    tailscale --socket="$SOCK" funnel --bg --set-path=/.well-known/oauth-protected-resource http://127.0.0.1:19829/.well-known/oauth-protected-resource >/dev/null 2>&1 || true
    HEALED=1
  fi
  if ! echo "$FSTATUS" | grep -q "/.well-known/oauth-authorization-server"; then
    log "HEAL: restoring Tailscale Funnel /.well-known/oauth-authorization-server"
    tailscale --socket="$SOCK" funnel --bg --set-path=/.well-known/oauth-authorization-server http://127.0.0.1:19829/.well-known/oauth-authorization-server >/dev/null 2>&1 || true
    HEALED=1
  fi
fi

# 4) Verify public HTTPS health end-to-end
PUB_HEALTH="$(curl -sf --max-time 6 "$PUBLIC_HEALTH_URL" 2>/dev/null || true)"
if [[ -z "$PUB_HEALTH" ]]; then
  log "WARN: public HTTPS health check failed after heal pass (network/internet may be briefly down)"
elif [[ "$HEALED" -eq 1 ]]; then
  log "OK: self-heal succeeded -> ${PUB_HEALTH}"
fi

# 5) Check companion Mac Station (:19826)
if ! curl -sf --max-time 2 "http://127.0.0.1:19826/ping" >/dev/null 2>&1; then
  log "HEAL: companion Mac Station :19826 offline — kickstarting ${STATION_LABEL}"
  launchctl kickstart -k "gui/${UID_NUM}/${STATION_LABEL}" 2>/dev/null || true
fi

exit 0
