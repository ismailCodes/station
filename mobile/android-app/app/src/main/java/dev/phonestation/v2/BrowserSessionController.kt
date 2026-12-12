package dev.phonestation.v2

import android.content.Context
import android.content.Intent
import android.content.IntentFilter
import android.net.Uri
import android.os.BatteryManager
import android.os.Build
import android.os.Bundle
import android.provider.Settings
import org.json.JSONObject
import java.io.File
import java.util.UUID
import java.util.concurrent.atomic.AtomicBoolean
import java.util.concurrent.atomic.AtomicLong

/**
 * Station v3 Android Edge Browser Controller:
 * - Honors `MediaBrowserMutex` (`POST /browser/pause` & `/browser/resume`) so ffmpeg 9:16 encodes
 *   never collide with browser tabs on 6 GB Galaxy S20 FE (`Invariant 5`).
 * - Reads `/proc/meminfo` and battery telemetry via `ACTION_BATTERY_CHANGED` + dynamic sysfs scan.
 * - Launches genuine Chrome Custom Tabs for high-trust OAuth flows (zero `403 disallowed_useragent`).
 * - Provides deterministic per-device identity, anti-DNS-rebinding header checks & `expected_epoch` verification.
 */
object BrowserSessionController {

    private const val PREFS_NAME = "phone_station_cfg"
    private const val KEY_DEVICE_ID = "device_id"

    data class BatteryInfo(
        val tempC: Double?,
        val pct: Int?,
        val plugged: Boolean?,
    )

    private val paused = AtomicBoolean(false)
    private val pauseChangedAtMs = AtomicLong(0L)
    @Volatile
    private var pauseReason: String = ""

    fun isPaused(): Boolean = paused.get()

    /** Pure-Kotlin device ID formatter (JVM unit-testable without Android framework). */
    fun formatDeviceId(model: String?, androidId: String?, fallbackId: String = ""): String {
        val cleanModel = (model ?: "")
            .trim()
            .replace(Regex("[\\s/\\\\]+"), "-")
            .replace(Regex("[^A-Za-z0-9_-]"), "-")
            .replace(Regex("-{2,}"), "-")
            .trim('-')
            .ifEmpty { "Android" }
        val cleanAndroidId = (androidId ?: "")
            .replace(Regex("[^A-Za-z0-9]"), "")
            .uppercase()
            .take(10)
        val suffix = cleanAndroidId.ifEmpty {
            fallbackId.replace(Regex("[^A-Za-z0-9]"), "").uppercase().take(10).ifEmpty { "0000000000" }
        }
        return "$cleanModel-$suffix"
    }

    /** Stable, unique per-device ID persisted across reboots in SharedPreferences. */
    fun deviceId(context: Context): String {
        val prefs = context.getSharedPreferences(PREFS_NAME, Context.MODE_PRIVATE)
        val existing = prefs.getString(KEY_DEVICE_ID, "")?.trim().orEmpty()
        if (existing.isNotEmpty()) return existing
        val androidId = try {
            Settings.Secure.getString(context.contentResolver, Settings.Secure.ANDROID_ID)
        } catch (_: Throwable) {
            null
        }
        val derived = formatDeviceId(
            model = Build.MODEL,
            androidId = androidId,
            fallbackId = UUID.randomUUID().toString().replace("-", ""),
        )
        prefs.edit().putString(KEY_DEVICE_ID, derived).apply()
        return derived
    }

    fun deviceModelLabel(): String {
        val mfg = (Build.MANUFACTURER ?: "").trim()
        val mdl = (Build.MODEL ?: "").trim()
        return when {
            mdl.isEmpty() -> mfg.ifEmpty { "Android" }
            mfg.isEmpty() || mdl.startsWith(mfg, ignoreCase = true) -> mdl
            else -> "$mfg $mdl"
        }
    }

    fun androidVersionLabel(): String = "${Build.VERSION.RELEASE ?: "unknown"} (API ${Build.VERSION.SDK_INT})"

    fun setPausedState(isPaused: Boolean, reason: String = "media_mutex") {
        paused.set(isPaused)
        pauseReason = if (isPaused) reason else ""
        pauseChangedAtMs.set(System.currentTimeMillis())
    }

    fun pause(reason: String = "media_mutex"): JSONObject {
        setPausedState(true, reason)
        return statusJson()
    }

    fun resume(): JSONObject {
        setPausedState(false, "")
        return statusJson()
    }

    fun readMemAvailableMb(meminfoPath: String = "/proc/meminfo"): Int {
        return try {
            val f = File(meminfoPath)
            if (!f.exists()) return -1
            for (line in f.readLines()) {
                if (line.startsWith("MemAvailable:")) {
                    val kb = line.split(Regex("\\s+")).getOrNull(1)?.toLongOrNull() ?: return -1
                    return (kb / 1024L).toInt()
                }
            }
            -1
        } catch (_: Exception) {
            -1
        }
    }

    internal fun parseBatteryTempRaw(raw: Int): Double? {
        if (raw <= 0) return null
        val c = if (raw > 1000) raw / 1000.0 else raw / 10.0
        if (c < -20.0 || c > 100.0) return null
        return Math.round(c * 10.0) / 10.0
    }

    internal fun scanSysfsBatteryTempC(powerSupplyDir: String = "/sys/class/power_supply"): Double? {
        return try {
            val base = File(powerSupplyDir)
            if (!base.isDirectory) return null
            val preferred = File(base, "battery/temp")
            if (preferred.isFile) {
                preferred.readText().trim().toIntOrNull()?.let { parseBatteryTempRaw(it) }?.let { return it }
            }
            val dirs = base.listFiles()?.filter { it.isDirectory }?.sortedWith(
                compareBy<File>(
                    {
                        val n = it.name.lowercase()
                        when {
                            n == "battery" -> 0
                            n.contains("battery") || n.contains("bms") || n.contains("fg") -> 1
                            else -> 2
                        }
                    },
                    { it.name }
                )
            ) ?: return null
            for (d in dirs) {
                val tf = File(d, "temp")
                if (!tf.isFile) continue
                val raw = try { tf.readText().trim().toIntOrNull() } catch (_: Exception) { null } ?: continue
                parseBatteryTempRaw(raw)?.let { return it }
            }
            null
        } catch (_: Exception) {
            null
        }
    }

    internal fun scanSysfsBatteryPct(powerSupplyDir: String = "/sys/class/power_supply"): Int? {
        return try {
            val base = File(powerSupplyDir)
            if (!base.isDirectory) return null
            val preferred = File(base, "battery/capacity")
            if (preferred.isFile) {
                preferred.readText().trim().toIntOrNull()?.takeIf { it in 0..100 }?.let { return it }
            }
            val dirs = base.listFiles()?.filter { it.isDirectory }?.sortedBy { it.name } ?: return null
            for (d in dirs) {
                val cf = File(d, "capacity")
                if (!cf.isFile) continue
                val v = try { cf.readText().trim().toIntOrNull() } catch (_: Exception) { null }
                if (v != null && v in 0..100) return v
            }
            null
        } catch (_: Exception) {
            null
        }
    }

    internal fun scanSysfsBatteryPlugged(powerSupplyDir: String = "/sys/class/power_supply"): Boolean? {
        return try {
            val base = File(powerSupplyDir)
            if (!base.isDirectory) return null
            val dirs = base.listFiles()?.filter { it.isDirectory } ?: return null
            for (d in dirs) {
                val online = File(d, "online")
                if (online.isFile && d.name.lowercase() != "battery") {
                    val v = try { online.readText().trim() } catch (_: Exception) { "" }
                    if (v == "1") return true
                }
            }
            val status = File(base, "battery/status")
            if (status.isFile) {
                val st = try { status.readText().trim().lowercase() } catch (_: Exception) { "" }
                if (st == "charging" || st == "full") return true
                if (st == "discharging" || st == "not charging") return false
            }
            null
        } catch (_: Exception) {
            null
        }
    }

    fun readBatteryTempC(sysfsTempPath: String = "/sys/class/power_supply/battery/temp"): Double? {
        if (sysfsTempPath != "/sys/class/power_supply/battery/temp") {
            return try {
                val f = File(sysfsTempPath)
                if (!f.exists()) return null
                val raw = f.readText().trim().toIntOrNull() ?: return null
                parseBatteryTempRaw(raw)
            } catch (_: Exception) {
                null
            }
        }
        return scanSysfsBatteryTempC("/sys/class/power_supply")
    }

    fun readBatteryInfo(context: Context): BatteryInfo {
        var tempC: Double? = null
        var pct: Int? = null
        var plugged: Boolean? = null
        try {
            val intent = context.registerReceiver(null, IntentFilter(Intent.ACTION_BATTERY_CHANGED))
            if (intent != null) {
                val rawTemp = intent.getIntExtra(BatteryManager.EXTRA_TEMPERATURE, -1)
                if (rawTemp > 0) {
                    tempC = parseBatteryTempRaw(rawTemp)
                }
                val level = intent.getIntExtra(BatteryManager.EXTRA_LEVEL, -1)
                val scale = intent.getIntExtra(BatteryManager.EXTRA_SCALE, -1)
                if (level >= 0 && scale > 0) {
                    pct = ((level * 100) / scale).coerceIn(0, 100)
                }
                if (intent.hasExtra(BatteryManager.EXTRA_PLUGGED)) {
                    plugged = intent.getIntExtra(BatteryManager.EXTRA_PLUGGED, 0) != 0
                }
            }
        } catch (_: Throwable) {}

        if (tempC == null) tempC = scanSysfsBatteryTempC()
        if (pct == null) pct = scanSysfsBatteryPct()
        if (plugged == null) plugged = scanSysfsBatteryPlugged()
        return BatteryInfo(tempC = tempC, pct = pct, plugged = plugged)
    }

    fun statusJson(context: Context? = null): JSONObject = JSONObject().apply {
        put("ok", true)
        put("browser_paused", paused.get())
        if (pauseReason.isNotEmpty()) put("pause_reason", pauseReason)
        put("pause_changed_at_ms", pauseChangedAtMs.get())
        val availMb = readMemAvailableMb()
        if (availMb >= 0) put("mem_avail_mb", availMb)
        if (context != null) {
            val bat = readBatteryInfo(context)
            bat.tempC?.let { put("battery_temp_c", it) }
            bat.pct?.let { put("battery_pct", it) }
            bat.plugged?.let { put("battery_plugged", it) }
        } else {
            readBatteryTempC()?.let { put("battery_temp_c", it) }
            scanSysfsBatteryPct()?.let { put("battery_pct", it) }
            scanSysfsBatteryPlugged()?.let { put("battery_plugged", it) }
        }
    }

    /**
     * Invariant 2: Reject non-loopback `Host` headers (DNS rebinding) and any browser `Origin` or
     * cross-site `Sec-Fetch-Site` headers before dispatching `:19827` routes.
     */
    fun validateLoopbackHeaders(host: String?, origin: String?, secFetchSite: String?): String? {
        val h = host?.trim()?.lowercase().orEmpty()
        if (h.isNotEmpty()) {
            val hostOnly = if (h.startsWith("[")) {
                h.substringAfter("[").substringBefore("]")
            } else {
                h.substringBefore(":")
            }
            if (hostOnly != "127.0.0.1" && hostOnly != "localhost" && hostOnly != "::1") {
                return "FORBIDDEN_HOST: rejected non-loopback Host '$h'"
            }
        }
        val orig = origin?.trim().orEmpty()
        if (orig.isNotEmpty()) {
            return "FORBIDDEN_ORIGIN: browser cross-origin request rejected ('$orig')"
        }
        val sfs = secFetchSite?.trim()?.lowercase().orEmpty()
        if (sfs.isNotEmpty() && sfs != "none") {
            return "FORBIDDEN_FETCH_SITE: rejected Sec-Fetch-Site='$sfs'"
        }
        return null
    }

    /** Pure-Kotlin epoch predicate (JVM unit-testable without org.json stubs). */
    fun isEpochStale(expectedEpoch: Long?, currentEpoch: Long): Boolean =
        expectedEpoch != null && expectedEpoch != currentEpoch

    /**
     * Invariant 1: Fail closed if caller supplied `expected_epoch` that disagrees with `currentEpoch`.
     */
    fun checkEpoch(expectedEpoch: Long?, currentEpoch: Long): JSONObject? {
        if (!isEpochStale(expectedEpoch, currentEpoch)) return null
        return JSONObject().apply {
            put("ok", false)
            put("fault_class", "STALE_EPOCH")
            put("expected_epoch", expectedEpoch!!)
            put("current_epoch", currentEpoch)
            put("retryable", false)
            put("error", "UI epoch changed (expected $expectedEpoch, current $currentEpoch). Re-run /snapshot.")
        }
    }

    /**
     * High-Trust OAuth Lane B: opens an https:// URL in genuine Chrome Custom Tabs (zero WebView 403).
     */
    fun launchOAuthCustomTab(context: Context, url: String): Pair<Int, JSONObject> {
        val clean = url.trim()
        if (!clean.startsWith("https://")) {
            return 400 to JSONObject().put("ok", false).put("error", "OAuth Custom Tab requires https:// URL")
        }
        return try {
            val intent = Intent(Intent.ACTION_VIEW, Uri.parse(clean)).apply {
                addFlags(Intent.FLAG_ACTIVITY_NEW_TASK)
                val extras = Bundle()
                extras.putBinder("android.support.customtabs.extra.SESSION", null)
                putExtras(extras)
            }
            context.startActivity(intent)
            200 to JSONObject().put("ok", true).put("lane", "chrome_custom_tabs").put("url", clean)
        } catch (e: Exception) {
            500 to JSONObject().put("ok", false).put("error", "Custom Tab launch failed: ${e.message}")
        }
    }
}
