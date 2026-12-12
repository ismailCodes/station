package dev.phonestation.v2

import android.app.PendingIntent
import android.content.Context
import android.content.Intent
import android.content.pm.PackageInstaller
import android.content.pm.PackageManager
import android.os.Build
import org.json.JSONObject
import java.io.File
import java.io.FileInputStream
import java.io.FileOutputStream
import java.net.HttpURLConnection
import java.net.URI
import java.net.URL
import java.security.MessageDigest
import java.util.Locale
import java.util.concurrent.Executors

/**
 * Authenticated, SHA-256-verified self-hosted OTA updater using Android's official PackageInstaller API.
 * - Strict host pinning: APK download host MUST match the configured Gateway WSS host.
 * - Strict integrity check: computed SHA-256 MUST match expected_sha256 before staging.
 * - Unattended updates on Android 12+ (API 31+) when installed with `-i dev.phonestation.v2`
 *   and granted REQUEST_INSTALL_PACKAGES; falls back to standard system confirmation prompt otherwise.
 */
object OtaUpdater {

    private const val MAX_APK_BYTES = 256L * 1024L * 1024L
    private const val PREFS_NAME = "phone_station_ota"
    private val commitExec = Executors.newSingleThreadExecutor()

    fun isAllowedOtaUrl(apkUrl: String, gatewayUrl: String): Boolean {
        return try {
            val apk = URI(apkUrl.trim())
            val gw = URI(gatewayUrl.trim())
            val apkHost = apk.host?.lowercase(Locale.US) ?: return false
            val gwHost = gw.host?.lowercase(Locale.US) ?: return false
            val scheme = apk.scheme?.lowercase(Locale.US) ?: return false
            val validScheme = scheme == "https" || (scheme == "http" && (apkHost == "127.0.0.1" || apkHost == "localhost"))
            validScheme && apkHost == gwHost
        } catch (_: Exception) {
            false
        }
    }

    fun recordStatus(context: Context, status: String, error: String) {
        val prefs = context.getSharedPreferences(PREFS_NAME, Context.MODE_PRIVATE)
        prefs.edit()
            .putString("last_status", status)
            .putString("last_error", error)
            .putLong("last_ts_ms", System.currentTimeMillis())
            .apply()
    }

    fun lastStatusJson(context: Context): JSONObject {
        val prefs = context.getSharedPreferences(PREFS_NAME, Context.MODE_PRIVATE)
        return JSONObject().apply {
            put("status", prefs.getString("last_status", "IDLE") ?: "IDLE")
            val err = prefs.getString("last_error", "") ?: ""
            if (err.isNotEmpty()) put("error", err)
            put("updated_at_ms", prefs.getLong("last_ts_ms", 0L))
        }
    }

    fun installerPackageName(context: Context): String {
        return try {
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
                context.packageManager.getInstallSourceInfo(context.packageName).installingPackageName ?: ""
            } else {
                @Suppress("DEPRECATION")
                context.packageManager.getInstallerPackageName(context.packageName) ?: ""
            }
        } catch (_: Exception) {
            ""
        }
    }

    fun canRequestInstalls(context: Context): Boolean {
        return try {
            context.packageManager.canRequestPackageInstalls()
        } catch (_: Exception) {
            false
        }
    }

    fun startUpdate(context: Context, wsClient: GatewayWsClient, params: JSONObject): Pair<Int, JSONObject> {
        val apkUrl = params.optString("url", "").trim()
        val expectedSha = params.optString("sha256", "").trim().lowercase(Locale.US)

        if (apkUrl.isEmpty()) {
            return 400 to JSONObject().put("ok", false).put("error_code", "ERR_OTA_URL").put("error", "Missing 'url'")
        }
        if (expectedSha.length != 64 || !expectedSha.all { it in '0'..'9' || it in 'a'..'f' }) {
            return 400 to JSONObject()
                .put("ok", false)
                .put("error_code", "ERR_OTA_SHA_REQUIRED")
                .put("error", "Valid 64-char hex 'sha256' is mandatory for OTA updates.")
        }

        val gwUrl = wsClient.gatewayUrl.ifEmpty { GatewayWsClient.DEFAULT_PERMANENT_WSS }
        if (!isAllowedOtaUrl(apkUrl, gwUrl)) {
            return 403 to JSONObject()
                .put("ok", false)
                .put("error_code", "ERR_OTA_HOST_MISMATCH")
                .put("error", "Refused OTA URL '$apkUrl': must use HTTPS on configured gateway host.")
        }

        if (!canRequestInstalls(context)) {
            return 403 to JSONObject()
                .put("ok", false)
                .put("error_code", "ERR_OTA_PERMISSION_DENIED")
                .put("error", "Install unknown apps permission (REQUEST_INSTALL_PACKAGES) is not granted for ${context.packageName}.")
        }

        val token = wsClient.deviceToken
        if (token.isEmpty()) {
            return 401 to JSONObject().put("ok", false).put("error_code", "ERR_NO_DEVICE_TOKEN").put("error", "Device token not configured.")
        }

        val tempApk = File(context.cacheDir, "station_ota_pending.apk")
        if (tempApk.exists()) tempApk.delete()

        var downloadedBytes = 0L
        val computedSha: String
        try {
            val conn = (URL(apkUrl).openConnection() as HttpURLConnection).apply {
                requestMethod = "GET"
                connectTimeout = 15_000
                readTimeout = 30_000
                setRequestProperty("X-Device-Token", token)
                setRequestProperty("User-Agent", "PhoneStation-OTA")
            }
            val code = conn.responseCode
            if (code != 200) {
                conn.disconnect()
                return 502 to JSONObject()
                    .put("ok", false)
                    .put("error_code", "ERR_OTA_HTTP_$code")
                    .put("error", "OTA download failed with HTTP $code")
            }

            val digest = MessageDigest.getInstance("SHA-256")
            conn.inputStream.use { inp ->
                FileOutputStream(tempApk).use { out ->
                    val buf = ByteArray(16 * 1024)
                    while (true) {
                        val n = inp.read(buf)
                        if (n <= 0) break
                        downloadedBytes += n
                        if (downloadedBytes > MAX_APK_BYTES) {
                            throw IllegalStateException("APK exceeds 32MB safety cap")
                        }
                        digest.update(buf, 0, n)
                        out.write(buf, 0, n)
                    }
                    out.flush()
                }
            }
            conn.disconnect()
            computedSha = digest.digest().joinToString("") { "%02x".format(it) }
        } catch (e: Exception) {
            tempApk.delete()
            recordStatus(context, "DOWNLOAD_FAILED", e.message ?: "download error")
            return 502 to JSONObject()
                .put("ok", false)
                .put("error_code", "ERR_OTA_DOWNLOAD")
                .put("error", e.message ?: "Failed to download APK")
        }

        if (computedSha != expectedSha) {
            tempApk.delete()
            recordStatus(context, "SHA_MISMATCH", "expected=$expectedSha got=$computedSha")
            return 422 to JSONObject()
                .put("ok", false)
                .put("error_code", "ERR_OTA_SHA_MISMATCH")
                .put("error", "SHA-256 mismatch! Expected $expectedSha, got $computedSha")
        }

        var session: PackageInstaller.Session? = null
        val sessionId: Int
        try {
            val pi = context.packageManager.packageInstaller
            val sp = PackageInstaller.SessionParams(PackageInstaller.SessionParams.MODE_FULL_INSTALL).apply {
                setAppPackageName(context.packageName)
                setSize(downloadedBytes)
                if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.S) {
                    setRequireUserAction(PackageInstaller.SessionParams.USER_ACTION_NOT_REQUIRED)
                }
                if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU) {
                    setInstallReason(PackageManager.INSTALL_REASON_USER)
                }
            }
            sessionId = pi.createSession(sp)
            session = pi.openSession(sessionId)

            FileInputStream(tempApk).use { fis ->
                session.openWrite("base.apk", 0, downloadedBytes).use { out ->
                    val buf = ByteArray(16 * 1024)
                    while (true) {
                        val n = fis.read(buf)
                        if (n <= 0) break
                        out.write(buf, 0, n)
                    }
                    session.fsync(out)
                }
            }
            tempApk.delete()

            val callbackIntent = Intent(context, OtaInstallReceiver::class.java).apply {
                action = OtaInstallReceiver.ACTION_OTA_RESULT
            }
            val piFlags = PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_MUTABLE
            val pendingIntent = PendingIntent.getBroadcast(context, sessionId, callbackIntent, piFlags)

            recordStatus(context, "STAGED_COMMITTING", "")
            val sessionToCommit = session
            session = null // ownership handed to background commit thread
            commitExec.execute {
                try {
                    // Flush RPC response over WSS before PackageInstaller replaces our process
                    Thread.sleep(450L)
                    sessionToCommit.commit(pendingIntent.intentSender)
                } catch (e: Exception) {
                    recordStatus(context, "COMMIT_FAILED", e.message ?: "commit error")
                    try { sessionToCommit.abandon() } catch (_: Exception) {}
                } finally {
                    try { sessionToCommit.close() } catch (_: Exception) {}
                }
            }
        } catch (e: Exception) {
            tempApk.delete()
            try { session?.abandon() } catch (_: Exception) {}
            try { session?.close() } catch (_: Exception) {}
            recordStatus(context, "STAGE_FAILED", e.message ?: "stage error")
            return 500 to JSONObject()
                .put("ok", false)
                .put("error_code", "ERR_OTA_STAGE")
                .put("error", e.message ?: "Failed to stage PackageInstaller session")
        }

        val installer = installerPackageName(context)
        val unattendedEligible = Build.VERSION.SDK_INT >= Build.VERSION_CODES.S && installer == context.packageName

        return 200 to JSONObject().apply {
            put("ok", true)
            put("action", "ota_update")
            put("staged", true)
            put("committing_in_ms", 450)
            put("session_id", sessionId)
            put("bytes", downloadedBytes)
            put("sha256", computedSha)
            put("installer_package", installer)
            put("unattended_eligible", unattendedEligible)
        }
    }
}
