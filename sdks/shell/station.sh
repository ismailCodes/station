#!/usr/bin/env bash
# Canonical Station v2 shell CLI wrapper (zero dependencies beyond curl)
set -euo pipefail

BASE_URL="${STATION_URL:-http://127.0.0.1:19826}"
if [[ -n "${STATION_TOKEN_FILE:-}" ]]; then
  TOKEN_FILE="$STATION_TOKEN_FILE"
elif [[ -f "$HOME/.station/station.token" ]]; then
  TOKEN_FILE="$HOME/.station/station.token"
elif [[ -f "$HOME/.flossi/station.token" ]]; then
  TOKEN_FILE="$HOME/.flossi/station.token"
else
  TOKEN_FILE="$HOME/.station/station.token"
fi
AGENT_ID="${STATION_AGENT_ID:-shell-cli}"
TOKEN=""
[[ -f "$TOKEN_FILE" ]] && TOKEN="$(tr -d '\r\n' < "$TOKEN_FILE")"

cmd="${1:-health}"
shift || true

hdrs=(-H "X-Station-Token: ${TOKEN}" -H "X-Station-Agent: ${AGENT_ID}" -H "Content-Type: application/json")

case "$cmd" in
  ping)      curl -sf "${BASE_URL}/ping" ;;
  health)    curl -s "${BASE_URL}/health" ;;
  doctor)    curl -sf "${hdrs[@]}" "${BASE_URL}/doctor" ;;
  tabs)      curl -sf "${hdrs[@]}" "${BASE_URL}/tabs" ;;
  windows)   curl -sf "${hdrs[@]}" "${BASE_URL}/windows" ;;
  leases)    curl -sf "${hdrs[@]}" "${BASE_URL}/leases" ;;
  recipes)   curl -sf "${hdrs[@]}" "${BASE_URL}/recipes" ;;
  insights)  curl -sf "${hdrs[@]}" "${BASE_URL}/telemetry/summary?hours=${1:-24}" ;;
  anomalies) curl -sf "${hdrs[@]}" "${BASE_URL}/telemetry/anomalies?hours=${1:-24}" ;;
  tune)      curl -sf "${hdrs[@]}" -X POST -d '{"dry_run":false}' "${BASE_URL}/evolve/tune" ;;
  tune-dry)  curl -sf "${hdrs[@]}" -X POST -d '{"dry_run":true}' "${BASE_URL}/evolve/tune" ;;
  rollback)  curl -sf "${hdrs[@]}" -X POST -d "{\"ledger_id\":${1:?ledger_id required}}" "${BASE_URL}/evolve/rollback" ;;
  recipe)    curl -s "${hdrs[@]}" -X POST -d "{\"recipe_id\":\"${1:?recipe_id required}\"}" "${BASE_URL}/recipe/run" ;;
  *)
    echo "Usage: $0 {ping|health|doctor|tabs|windows|leases|recipes|insights|anomalies|tune|tune-dry|rollback <id>|recipe <id>}" >&2
    exit 2
    ;;
esac
echo
