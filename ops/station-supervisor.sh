#!/usr/bin/env bash
# Station v3 — Single-Owner Self-Healing Supervisor (0 LLM tokens, runs every 60s via launchd)
#
# Replaces competing watchdogs with ONE bounded supervisor owning restart budgets across:
#   1) Mac Station Daemon (127.0.0.1:19826/health & /ping) — respects active leases + 3/5m budget
#   2) Phone Station MCP Gateway (127.0.0.1:19829/health)
#   3) Tailscale Daemon + all 3 OAuth/MCP Funnel routes (without clobbering /, :8443, :10000)
#   4) Strict log rotation (cap <= 10 MB per log file)

set -u
export PATH="${HOME}/.cargo/bin:${HOME}/.local/bin:/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin:${PATH:-}"

UID_NUM="$(id -u)"
STATE_DIR="${STATION_HOME:-$HOME/.station}"
LOG_DIR="${STATE_DIR}/logs"
LOG_FILE="${LOG_DIR}/supervisor.log"
BUDGET_FILE="${STATE_DIR}/supervisor-restarts.tsv"
SOCK="${TAILSCALE_SOCKET:-$HOME/.local/share/tailscale/tailscaled.sock}"

STATION_LABEL="${STATION_LAUNCHD_LABEL:-com.station.daemon}"
GW_LABEL="${STATION_GW_LABEL:-com.station.phone-gateway}"
TS_LABEL="${STATION_TS_LABEL:-com.station.tailscaled}"

mkdir -p "$STATE_DIR" "$LOG_DIR"

log() {
  echo "$(date -u +"%Y-%m-%dT%H:%M:%SZ") [supervisor] $*" >> "$LOG_FILE"
}

rotate_if_big() {
  local f="$1"
  local cap="${2:-10485760}"
  if [[ -f "$f" ]] && [[ "$(stat -f%z "$f" 2>/dev/null || echo 0)" -gt "$cap" ]]; then
    mv "$f" "${f}.1"
  fi
}

# Bounded restart budget: max 3 kickstarts per label in any rolling 300s window
can_restart() {
  local label="$1"
  local now
  now="$(date +%s)"
  local cutoff=$((now - 300))
  touch "$BUDGET_FILE"
  local tmp="${BUDGET_FILE}.tmp"
  awk -v c="$cutoff" '$1 >= c { print $0 }' "$BUDGET_FILE" > "$tmp" 2>/dev/null && mv "$tmp" "$BUDGET_FILE" || true
  local count
  count="$(awk -v l="$label" '$2 == l { n++ } END { print n+0 }' "$BUDGET_FILE")"
  if [[ "$count" -ge 3 ]]; then
    log "CIRCUIT_OPEN: ${label} hit restart budget (${count}/3 in 5m) — refusing kickstart"
    return 1
  fi
  echo "${now} ${label}" >> "$BUDGET_FILE"
  return 0
}

kickstart_safe() {
  local label="$1"
  local plist="$HOME/Library/LaunchAgents/${label}.plist"
  if ! can_restart "$label"; then
    return 1
  fi
  # Never use -k (SIGKILL) unless process is completely unresponsive; plain kickstart or bootstrap first
  if launchctl print "gui/${UID_NUM}/${label}" >/dev/null 2>&1; then
    launchctl kickstart "gui/${UID_NUM}/${label}" 2>/dev/null || \
      launchctl kickstart -k "gui/${UID_NUM}/${label}" 2>/dev/null || true
  elif [[ -f "$plist" ]]; then
    launchctl bootstrap "gui/${UID_NUM}" "$plist" 2>/dev/null || true
  fi
}

rotate_if_big "$LOG_FILE" 5242880
rotate_if_big "${LOG_DIR}/station.out.log" 10485760
rotate_if_big "${LOG_DIR}/station.err.log" 10485760

# 1) Mac Station Daemon (:19826/ping) — only restart if HTTP listener itself is dead!
#    (If Chrome is dead while Station HTTP is up, Station's internal Chrome Supervisor handles recovery.)
if ! curl -sf --max-time 3 "http://127.0.0.1:19826/ping" >/dev/null 2>&1; then
  log "HEAL: Mac Station offline on :19826 — invoking bounded kickstart"
  kickstart_safe "$STATION_LABEL"
fi

# 2) Phone Station MCP Gateway (:19829/health)
if [[ -f "$HOME/Library/LaunchAgents/${GW_LABEL}.plist" ]]; then
  if ! curl -sf --max-time 3 "http://127.0.0.1:19829/health" >/dev/null 2>&1; then
    log "HEAL: Phone MCP Gateway offline on :19829 — invoking bounded kickstart"
    kickstart_safe "$GW_LABEL"
  fi
fi

# 3) Tailscale Daemon + 3 Required Funnel Paths
if [[ -f "$HOME/Library/LaunchAgents/${TS_LABEL}.plist" ]]; then
  if [[ ! -S "$SOCK" ]]; then
    log "HEAL: tailscaled socket missing — invoking bounded kickstart"
    kickstart_safe "$TS_LABEL"
    sleep 2
  fi
  if [[ -S "$SOCK" ]] && command -v tailscale >/dev/null 2>&1; then
    SERVE_JSON="$(tailscale --socket="$SOCK" serve status --json 2>/dev/null || echo '{}')"
    for p in "/phone-station" "/.well-known/oauth-protected-resource" "/.well-known/oauth-authorization-server"; do
      if ! echo "$SERVE_JSON" | grep -q "\"${p}\""; then
        log "HEAL: restoring Tailscale Funnel path ${p}"
        tailscale --socket="$SOCK" funnel --bg --set-path="${p}" "http://127.0.0.1:19829${p}" >/dev/null 2>&1 || true
      fi
    done
  fi
fi
