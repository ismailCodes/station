#!/usr/bin/env bash
set -euo pipefail
# Installs v0.3.0-selfheal APK onto target Android device (preserving saved WSS SharedPreferences)
# and cleanly rebinds StationAccessibilityService so Android 13 Crashed services stays empty.
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
SERIAL="${1:-${ADB_SERIAL:-}}"
ADB=(adb)
if [[ -n "$SERIAL" ]]; then
  ADB+=(-s "$SERIAL")
fi
PKG="dev.phonestation.v2"
APK="${APK_PATH:-${ROOT}/android-app/app/build/outputs/apk/debug/app-debug.apk}"
AUTOCLICKER="${AUTOCLICKER_SERVICE:-com.truedevelopersstudio.automatictap.autoclicker/com.truedevelopersstudio.autoclicker.WorkerService}"
A11Y_SHORT="${PKG}/.StationAccessibilityService"
PUBLIC_URL="${PUBLIC_URL:-https://your-node.tailnet.ts.net/phone-station}"

"${ADB[@]}" install -r -t "$APK"
"${ADB[@]}" shell dumpsys deviceidle whitelist "+${PKG}" >/dev/null 2>&1 || true
"${ADB[@]}" shell settings put secure enabled_accessibility_services "${AUTOCLICKER}"
sleep 1.8
"${ADB[@]}" shell settings put secure enabled_accessibility_services "${AUTOCLICKER}:${A11Y_SHORT}"
"${ADB[@]}" shell settings put secure accessibility_enabled 1
"${ADB[@]}" shell am start -n "${PKG}/${PKG}.MainActivity" >/dev/null
sleep 2.5
curl -sf "${PUBLIC_URL%/}/health" && echo ""
