package dev.phonestation.v2

import android.content.Context
import android.content.Intent
import android.net.Uri
import android.provider.AlarmClock
import android.provider.Settings
import org.json.JSONObject
import java.io.File
import java.net.URLEncoder
import java.util.Locale

/**
 * Super-Hybrid v0.5.0 Intent / Deep-Link First Router:
 * - Zero-click OS intents (alarm, timer, settings, dial, sms, google_search, play_store)
 * - Zero-click app flows (youtube_search, whatsapp, oncf, spotify_search, flights, ryanair, glovo, maps, url)
 * - Samsung One UI + AOSP package resolution via PackageManager.resolveActivity()
 * - Strict Security: rejects USSD/MMI codes (* / #) in dial, enforces SafetyPolicy denylist & scope containment
 * - Optional parallel volume_percent execution alongside app launch
 */
object DeepLinkRouter {

    private val SAFE_DIAL_REGEX = Regex("^[+]?[0-9\\s\\-().]{3,20}$")

    fun isSafeDialNumber(raw: String): Boolean {
        val trimmed = raw.trim()
        if (trimmed.contains("*") || trimmed.contains("#")) return false
        return SAFE_DIAL_REGEX.matches(trimmed)
    }

    fun settingsActionFor(section: String): String {
        return when (section.trim().lowercase(Locale.US)) {
            "wifi", "wi-fi" -> Settings.ACTION_WIFI_SETTINGS
            "bluetooth", "bt" -> Settings.ACTION_BLUETOOTH_SETTINGS
            "sound", "volume", "audio" -> Settings.ACTION_SOUND_SETTINGS
            "display", "brightness", "screen" -> Settings.ACTION_DISPLAY_SETTINGS
            "battery", "power" -> Settings.ACTION_BATTERY_SAVER_SETTINGS
            "location", "gps" -> Settings.ACTION_LOCATION_SOURCE_SETTINGS
            "apps", "applications" -> Settings.ACTION_APPLICATION_SETTINGS
            "airplane" -> Settings.ACTION_AIRPLANE_MODE_SETTINGS
            "date", "time" -> Settings.ACTION_DATE_SETTINGS
            else -> Settings.ACTION_SETTINGS
        }
    }

    fun isBrowserPackage(pkg: String?): Boolean {
        val p = (pkg ?: "").trim().lowercase(Locale.US)
        return p == "com.android.chrome" ||
            p == "com.sec.android.app.sbrowser" ||
            p == "org.mozilla.firefox" ||
            p == "com.brave.browser"
    }

    fun openAppOrDeepLink(
        context: Context,
        pkg: String,
        deepLink: String,
        taskAllowedPackages: Set<String> = emptySet()
    ): Pair<Int, JSONObject> {
        val cleanPkg = pkg.trim()
        val cleanUrl = deepLink.trim()

        val decision = SafetyPolicy.evaluateAction(
            activePackage = null,
            targetPackage = cleanPkg.ifEmpty { null },
            action = "open_app",
            targetLabel = cleanUrl.ifEmpty { cleanPkg },
            targetResourceId = "",
            screenIsCheckout = false,
            taskAllowedPackages = taskAllowedPackages
        )
        if (decision.verdict != PolicyVerdict.ALLOW) {
            return 403 to JSONObject()
                .put("ok", false)
                .put("verdict", decision.verdict.name)
                .put("error_code", decision.code)
                .put("error", decision.reason)
        }

        if (cleanPkg.isNotEmpty()) {
            val pm = context.packageManager
            val appInfo = try {
                pm.getApplicationInfo(cleanPkg, 0)
            } catch (_: Exception) {
                return 404 to JSONObject()
                    .put("ok", false)
                    .put("error_code", "ERR_APP_NOT_INSTALLED")
                    .put("error", "Package '$cleanPkg' is not installed on this device.")
            }
            val baseSize = File(appInfo.sourceDir).length()
            val hasSplits = !appInfo.splitSourceDirs.isNullOrEmpty()
            if (baseSize < 1_000_000L && !hasSplits) {
                return 409 to JSONObject()
                    .put("ok", false)
                    .put("error_code", "ERR_APP_ARCHIVED")
                    .put("error", "Package '$cleanPkg' is a Google Play auto-archived stub (${baseSize}B). Restore it first or use Chrome.")
            }
        }

        val intent = if (cleanUrl.isNotEmpty()) {
            Intent(Intent.ACTION_VIEW, Uri.parse(cleanUrl)).apply {
                if (cleanPkg.isNotEmpty()) setPackage(cleanPkg)
                addFlags(Intent.FLAG_ACTIVITY_NEW_TASK)
            }
        } else {
            context.packageManager.getLaunchIntentForPackage(cleanPkg)?.apply {
                addFlags(Intent.FLAG_ACTIVITY_NEW_TASK)
            }
        } ?: return 404 to JSONObject()
            .put("ok", false)
            .put("error_code", "ERR_NO_INTENT")
            .put("error", "No launchable intent found for package='$cleanPkg' url='$cleanUrl'.")

        return launchResolvedIntent(context, intent, cleanPkg, cleanUrl, taskAllowedPackages, skipUiWait = false)
    }

    private fun launchResolvedIntent(
        context: Context,
        intent: Intent,
        hintPkg: String,
        detail: String,
        taskAllowedPackages: Set<String>,
        skipUiWait: Boolean
    ): Pair<Int, JSONObject> {
        val resolvedPkg = try {
            context.packageManager.resolveActivity(intent, 0)?.activityInfo?.packageName ?: hintPkg
        } catch (_: Exception) { hintPkg }

        val decision = SafetyPolicy.evaluateAction(
            activePackage = null,
            targetPackage = resolvedPkg.ifEmpty { null },
            action = "open_app",
            targetLabel = detail.ifEmpty { resolvedPkg },
            targetResourceId = "",
            screenIsCheckout = false,
            taskAllowedPackages = taskAllowedPackages
        )
        if (decision.verdict != PolicyVerdict.ALLOW) {
            return 403 to JSONObject()
                .put("ok", false)
                .put("verdict", decision.verdict.name)
                .put("error_code", decision.code)
                .put("error", decision.reason)
        }

        return try {
            context.startActivity(intent)
            200 to JSONObject().apply {
                put("ok", true)
                put("action", "open_app")
                put("package", resolvedPkg)
                put("url", detail)
                if (skipUiWait) put("skip_ui_wait", true)
            }
        } catch (e: Exception) {
            422 to JSONObject()
                .put("ok", false)
                .put("error_code", "ERR_START_ACTIVITY")
                .put("error", e.message ?: "startActivity failed")
        }
    }

    /** High-level deterministic deep-link & OS Intent presets verified on SM-G781B (One UI 5.1). */
    fun openPreset(
        context: Context,
        preset: String,
        params: JSONObject,
        taskAllowedPackages: Set<String> = emptySet()
    ): Pair<Int, JSONObject> {
        // Optional Beta parallel volume execution alongside launch
        var parallelVol: JSONObject? = null
        if (params.has("volume_percent") && !params.isNull("volume_percent")) {
            val volReq = JSONObject()
                .put("stream", params.optString("volume_stream", "media"))
                .put("percent", params.optDouble("volume_percent"))
                .put("show_ui", false)
            parallelVol = VolumeController.handleVolume(context, volReq).second
        }

        val enc = { s: String -> URLEncoder.encode(s, "UTF-8") }
        val result: Pair<Int, JSONObject> = when (preset.trim().lowercase(Locale.US)) {
            "flights", "google_flights" -> {
                val origin = params.optString("origin", "Casablanca").trim()
                val dest = params.optString("destination", "Paris").trim()
                val date = params.optString("date", "").trim()
                val q = buildString {
                    append("Flights from $origin to $dest")
                    if (date.isNotEmpty()) append(" on $date")
                }
                openAppOrDeepLink(
                    context,
                    "com.android.chrome",
                    "https://www.google.com/travel/flights?q=${enc(q)}",
                    taskAllowedPackages
                )
            }
            "ryanair" -> openAppOrDeepLink(context, "com.ryanair.cheapflights", "", taskAllowedPackages)
            "glovo" -> openAppOrDeepLink(context, "com.glovo", "glovoapp://open", taskAllowedPackages)
            "maps" -> {
                val q = params.optString("query", "").trim()
                openAppOrDeepLink(context, "", "geo:0,0?q=${enc(q)}", taskAllowedPackages)
            }
            "youtube", "youtube_search" -> {
                val q = params.optString("query", "").trim()
                val rawUrl = params.optString("url", "").trim()
                val targetUrl = when {
                    rawUrl.isNotEmpty() -> rawUrl
                    q.isNotEmpty() -> "https://www.youtube.com/results?search_query=${enc(q)}"
                    else -> ""
                }
                openAppOrDeepLink(context, "com.google.android.youtube", targetUrl, taskAllowedPackages)
            }
            "whatsapp" -> {
                val phone = params.optString("phone", "").filter { it.isDigit() }
                val text = params.optString("text", "").trim()
                val url = when {
                    phone.isNotEmpty() && text.isNotEmpty() -> "https://wa.me/$phone?text=${enc(text)}"
                    phone.isNotEmpty() -> "https://wa.me/$phone"
                    else -> ""
                }
                openAppOrDeepLink(context, "com.whatsapp", url, taskAllowedPackages)
            }
            "oncf" -> openAppOrDeepLink(context, "com.android.chrome", "https://www.oncf-voyages.ma/", taskAllowedPackages)
            "spotify", "spotify_search" -> {
                val q = params.optString("query", "").trim()
                val url = if (q.isNotEmpty()) "spotify:search:${enc(q)}" else ""
                openAppOrDeepLink(context, "com.spotify.music", url, taskAllowedPackages)
            }
            "google_search", "search" -> {
                val q = params.optString("query", "").trim()
                if (q.isEmpty()) 400 to JSONObject().put("ok", false).put("error", "Preset 'google_search' requires 'query'")
                else openAppOrDeepLink(context, "com.android.chrome", "https://www.google.com/search?q=${enc(q)}", taskAllowedPackages)
            }
            "play_store", "playstore" -> {
                val q = params.optString("query", "").trim()
                val url = if (q.isNotEmpty()) "market://search?q=${enc(q)}" else "market://details?id=com.android.vending"
                openAppOrDeepLink(context, "com.android.vending", url, taskAllowedPackages)
            }
            "alarm" -> {
                val hour = params.optInt("hour", -1)
                val minute = params.optInt("minute", 0)
                if (hour !in 0..23 || minute !in 0..59) {
                    400 to JSONObject().put("ok", false).put("error", "Preset 'alarm' requires hour (0..23) and minute (0..59)")
                } else {
                    val label = params.optString("label", params.optString("text", "")).trim()
                    val skipUi = params.optBoolean("skip_ui", true)
                    val intent = Intent(AlarmClock.ACTION_SET_ALARM).apply {
                        putExtra(AlarmClock.EXTRA_HOUR, hour)
                        putExtra(AlarmClock.EXTRA_MINUTES, minute)
                        if (label.isNotEmpty()) putExtra(AlarmClock.EXTRA_MESSAGE, label)
                        putExtra(AlarmClock.EXTRA_SKIP_UI, skipUi)
                        addFlags(Intent.FLAG_ACTIVITY_NEW_TASK)
                    }
                    launchResolvedIntent(context, intent, "com.sec.android.app.clockpackage", "alarm:$hour:${"%02d".format(minute)}", taskAllowedPackages, skipUiWait = skipUi)
                }
            }
            "timer" -> {
                val secs = params.optInt("seconds", -1).let {
                    if (it > 0) it else (params.optDouble("minutes", 0.0) * 60.0).toInt()
                }
                if (secs <= 0 || secs > 86400) {
                    400 to JSONObject().put("ok", false).put("error", "Preset 'timer' requires seconds (1..86400) or minutes (>0)")
                } else {
                    val label = params.optString("label", params.optString("text", "")).trim()
                    val skipUi = params.optBoolean("skip_ui", true)
                    val intent = Intent(AlarmClock.ACTION_SET_TIMER).apply {
                        putExtra(AlarmClock.EXTRA_LENGTH, secs)
                        if (label.isNotEmpty()) putExtra(AlarmClock.EXTRA_MESSAGE, label)
                        putExtra(AlarmClock.EXTRA_SKIP_UI, skipUi)
                        addFlags(Intent.FLAG_ACTIVITY_NEW_TASK)
                    }
                    launchResolvedIntent(context, intent, "com.sec.android.app.clockpackage", "timer:${secs}s", taskAllowedPackages, skipUiWait = skipUi)
                }
            }
            "settings" -> {
                val section = params.optString("section", params.optString("query", "main"))
                val intent = Intent(settingsActionFor(section)).apply {
                    addFlags(Intent.FLAG_ACTIVITY_NEW_TASK)
                }
                launchResolvedIntent(context, intent, "com.android.settings", "settings:$section", taskAllowedPackages, skipUiWait = false)
            }
            "dial" -> {
                val phone = params.optString("phone", "").trim()
                if (!isSafeDialNumber(phone)) {
                    400 to JSONObject().put("ok", false).put("error_code", "ERR_UNSAFE_DIAL").put("error", "Invalid or unsafe dial number (USSD codes with * or # are blocked).")
                } else {
                    val intent = Intent(Intent.ACTION_DIAL, Uri.parse("tel:${Uri.encode(phone)}")).apply {
                        addFlags(Intent.FLAG_ACTIVITY_NEW_TASK)
                    }
                    launchResolvedIntent(context, intent, "com.samsung.android.dialer", "tel:$phone", taskAllowedPackages, skipUiWait = false)
                }
            }
            "sms" -> {
                val phone = params.optString("phone", "").trim()
                val text = params.optString("text", "").trim()
                if (!isSafeDialNumber(phone)) {
                    400 to JSONObject().put("ok", false).put("error_code", "ERR_UNSAFE_SMS").put("error", "Invalid phone number for SMS draft.")
                } else {
                    val intent = Intent(Intent.ACTION_SENDTO, Uri.parse("smsto:${Uri.encode(phone)}")).apply {
                        if (text.isNotEmpty()) putExtra("sms_body", text)
                        addFlags(Intent.FLAG_ACTIVITY_NEW_TASK)
                    }
                    launchResolvedIntent(context, intent, "com.samsung.android.messaging", "smsto:$phone", taskAllowedPackages, skipUiWait = false)
                }
            }
            "url", "web", "chrome" -> {
                val url = params.optString("url", "").trim()
                if (!url.startsWith("http://") && !url.startsWith("https://")) {
                    400 to JSONObject().put("ok", false).put("error", "Preset 'url' requires http(s):// URL")
                } else {
                    openAppOrDeepLink(context, "com.android.chrome", url, taskAllowedPackages)
                }
            }
            else -> 400 to JSONObject()
                .put("ok", false)
                .put("error", "Unknown preset '$preset'. Supported: youtube_search, youtube, whatsapp, oncf, spotify_search, flights, ryanair, glovo, maps, google_search, play_store, alarm, timer, settings, dial, sms, url.")
        }

        if (parallelVol != null) {
            result.second.put("volume", parallelVol)
        }
        return result
    }
}
