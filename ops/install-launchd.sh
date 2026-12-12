#!/usr/bin/env bash
# Safe, atomic cutover installer for Station LaunchAgents.
# Backs up existing plists to ~/.station/plist-backups/<ts>/ before installing.
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "$0")/.." && pwd)"
AGENTS_DIR="$HOME/Library/LaunchAgents"
BACKUP_DIR="$HOME/.station/plist-backups/$(date -u +%Y%m%dT%H%M%SZ)"
UID_NUM="$(id -u)"

mkdir -p "$HOME/.station/bin" "$HOME/.station/logs" "$HOME/.station/telemetry" "$AGENTS_DIR" "$BACKUP_DIR"

cp "${ROOT_DIR}/ops/station-supervisor.sh" "$HOME/.station/bin/station-supervisor.sh"
chmod +x "$HOME/.station/bin/station-supervisor.sh"

if [[ ! -x "${ROOT_DIR}/daemon/target/release/station" ]]; then
  echo "ERROR: release binary missing at ${ROOT_DIR}/daemon/target/release/station" >&2
  echo "Run: cargo build --manifest-path \"${ROOT_DIR}/daemon/Cargo.toml\" --release" >&2
  exit 1
fi

escape_sed() {
  printf '%s' "$1" | sed -e 's/[&|\\]/\\&/g'
}

ESC_HOME="$(escape_sed "$HOME")"
ESC_ROOT="$(escape_sed "$ROOT_DIR")"

for src in "${ROOT_DIR}"/ops/launchd/*.plist; do
  [[ -f "$src" ]] || continue
  plist="$(basename "$src")"
  dst="${AGENTS_DIR}/${plist}"
  label="${plist%.plist}"
  if [[ -f "$dst" ]]; then
    cp "$dst" "${BACKUP_DIR}/${plist}"
    launchctl bootout "gui/${UID_NUM}/${label}" 2>/dev/null || true
  fi
  sed -e "s|__HOME__|${ESC_HOME}|g" -e "s|__STATION_ROOT__|${ESC_ROOT}|g" "$src" > "$dst"
  launchctl bootstrap "gui/${UID_NUM}" "$dst"
  echo "Installed & bootstrapped ${label}"
done

echo "Done! Backups saved to ${BACKUP_DIR}"
