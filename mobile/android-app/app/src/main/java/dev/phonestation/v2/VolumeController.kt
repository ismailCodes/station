package dev.phonestation.v2

import android.content.Context
import android.media.AudioManager
import android.os.Build
import org.json.JSONObject
import java.util.Locale
import kotlin.math.roundToInt

/**
 * Native Android AudioManager controller for cable-free wireless volume adjustments.
 */
object VolumeController {

    fun percentToIndex(percent: Int, min: Int, max: Int): Int {
        if (max <= min) return min
        val clamped = percent.coerceIn(0, 100)
        return (min + ((max - min) * (clamped / 100.0))).roundToInt().coerceIn(min, max)
    }

    fun indexToPercent(index: Int, min: Int, max: Int): Int {
        if (max <= min) return 0
        val clamped = index.coerceIn(min, max)
        return (((clamped - min) * 100.0) / (max - min)).roundToInt().coerceIn(0, 100)
    }

    private fun resolveStream(raw: String): Pair<String, Int>? {
        return when (raw.trim().lowercase(Locale.US)) {
            "", "media", "music" -> "media" to AudioManager.STREAM_MUSIC
            "ring", "ringtone" -> "ring" to AudioManager.STREAM_RING
            "notification", "notif", "notifications" -> "notification" to AudioManager.STREAM_NOTIFICATION
            "alarm" -> "alarm" to AudioManager.STREAM_ALARM
            "call", "voice", "voice_call" -> "call" to AudioManager.STREAM_VOICE_CALL
            "system" -> "system" to AudioManager.STREAM_SYSTEM
            else -> null
        }
    }

    private fun streamMin(am: AudioManager, streamType: Int): Int {
        return if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.P) {
            try { am.getStreamMinVolume(streamType) } catch (_: Exception) { 0 }
        } else 0
    }

    private fun snapshotStream(am: AudioManager, streamType: Int): JSONObject {
        val min = streamMin(am, streamType)
        val max = am.getStreamMaxVolume(streamType)
        val cur = am.getStreamVolume(streamType)
        val muted = try { am.isStreamMute(streamType) } catch (_: Exception) { cur == 0 }
        return JSONObject().apply {
            put("level", cur)
            put("min", min)
            put("max", max)
            put("percent", indexToPercent(cur, min, max))
            put("muted", muted)
        }
    }

    fun handleVolume(context: Context, params: JSONObject): Pair<Int, JSONObject> {
        val am = context.getSystemService(Context.AUDIO_SERVICE) as? AudioManager
            ?: return 503 to JSONObject().put("ok", false).put("error", "AudioManager unavailable")

        val streamParam = params.optString("stream", "media")
        val resolved = resolveStream(streamParam)
            ?: return 400 to JSONObject()
                .put("ok", false)
                .put("error_code", "ERR_INVALID_STREAM")
                .put("error", "Unknown stream '$streamParam'. Supported: media, ring, notification, alarm, call, system.")

        val (streamName, streamType) = resolved
        val min = streamMin(am, streamType)
        val max = am.getStreamMaxVolume(streamType)
        val prevLevel = am.getStreamVolume(streamType)
        val prevPercent = indexToPercent(prevLevel, min, max)
        val showUi = params.optBoolean("show_ui", true)
        val flags = if (showUi) AudioManager.FLAG_SHOW_UI else 0

        var mutated = false
        try {
            if (params.has("mute") && !params.isNull("mute")) {
                val mute = params.optBoolean("mute", false)
                am.adjustStreamVolume(
                    streamType,
                    if (mute) AudioManager.ADJUST_MUTE else AudioManager.ADJUST_UNMUTE,
                    flags
                )
                mutated = true
            }

            when {
                params.has("percent") && !params.isNull("percent") -> {
                    val pct = params.optDouble("percent", Double.NaN)
                    if (pct.isNaN()) {
                        return 400 to JSONObject().put("ok", false).put("error", "percent must be numeric (0..100)")
                    }
                    val target = percentToIndex(pct.roundToInt(), min, max)
                    am.setStreamVolume(streamType, target, flags)
                    mutated = true
                }
                params.has("delta") && !params.isNull("delta") -> {
                    val delta = params.optDouble("delta", Double.NaN)
                    if (delta.isNaN()) {
                        return 400 to JSONObject().put("ok", false).put("error", "delta must be numeric (-100..100)")
                    }
                    val targetPct = (prevPercent + delta.roundToInt()).coerceIn(0, 100)
                    val target = percentToIndex(targetPct, min, max)
                    am.setStreamVolume(streamType, target, flags)
                    mutated = true
                }
                params.has("level") && !params.isNull("level") -> {
                    val rawLevel = params.optInt("level", prevLevel).coerceIn(min, max)
                    am.setStreamVolume(streamType, rawLevel, flags)
                    mutated = true
                }
            }
        } catch (e: SecurityException) {
            return 403 to JSONObject()
                .put("ok", false)
                .put("error_code", "ERR_AUDIO_POLICY")
                .put("error", e.message ?: "Do Not Disturb policy blocked stream '$streamName'")
        }

        val nowLevel = am.getStreamVolume(streamType)
        val nowPct = indexToPercent(nowLevel, min, max)
        val nowMuted = try { am.isStreamMute(streamType) } catch (_: Exception) { nowLevel == 0 }

        val streams = JSONObject().apply {
            put("media", snapshotStream(am, AudioManager.STREAM_MUSIC))
            put("ring", snapshotStream(am, AudioManager.STREAM_RING))
            put("notification", snapshotStream(am, AudioManager.STREAM_NOTIFICATION))
            put("alarm", snapshotStream(am, AudioManager.STREAM_ALARM))
        }

        return 200 to JSONObject().apply {
            put("ok", true)
            put("action", if (mutated) "volume_set" else "volume_get")
            put("stream", streamName)
            put("previous_level", prevLevel)
            put("previous_percent", prevPercent)
            put("level", nowLevel)
            put("min", min)
            put("max", max)
            put("percent", nowPct)
            put("muted", nowMuted)
            put("streams", streams)
        }
    }
}
