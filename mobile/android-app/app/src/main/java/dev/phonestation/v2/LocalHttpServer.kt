package dev.phonestation.v2

import android.content.Context
import android.content.pm.PackageManager
import android.os.Debug
import android.util.Log
import org.json.JSONArray
import org.json.JSONObject
import java.io.BufferedInputStream
import java.io.File
import java.io.IOException
import java.io.OutputStream
import java.net.InetAddress
import java.net.InetSocketAddress
import java.net.ServerSocket
import java.net.Socket
import java.security.MessageDigest
import java.util.concurrent.Executors
import java.util.concurrent.atomic.AtomicBoolean
import java.util.concurrent.atomic.AtomicLong

/**
 * Shared command dispatcher + zero-dependency loopback HTTP server (127.0.0.1:19827).
 * Both ADB-forwarded HTTP calls and remote WSS gateway commands execute through `dispatchRpc`.
 */
class LocalHttpServer(
    private val context: Context,
    private val wsClient: GatewayWsClient,
    private val port: Int = 19827
) {
    companion object {
        private const val TAG = "LocalHttpServer"
        private const val PREFS_NAME = "phone_station_cfg"
        private const val LOCAL_TOKEN_FILE = "/sdcard/Download/.station_local_token"

        data class LocalTokenPolicy(
            val expectedToken: String,
            val enforce: Boolean,
        )

        internal fun readLocalTokenFile(path: String = LOCAL_TOKEN_FILE): String {
            return try {
                val f = File(path)
                if (!f.exists() || !f.isFile || !f.canRead()) return ""
                f.readText().trim()
            } catch (_: Throwable) {
                ""
            }
        }

        internal fun resolveLocalTokenPolicy(
            requireLocalTokenPref: Boolean,
            localTokenPref: String,
            fileToken: String,
            wsDeviceToken: String,
        ): LocalTokenPolicy {
            val resolvedToken = localTokenPref.trim()
                .ifEmpty { fileToken.trim() }
                .ifEmpty { wsDeviceToken.trim() }
            val enforce = requireLocalTokenPref || resolvedToken.isNotEmpty()
            return LocalTokenPolicy(expectedToken = resolvedToken, enforce = enforce)
        }

        internal fun constantTimeEquals(a: String, b: String): Boolean {
            return MessageDigest.isEqual(
                a.toByteArray(Charsets.UTF_8),
                b.toByteArray(Charsets.UTF_8)
            )
        }

        internal fun readHttpLine(inp: BufferedInputStream): String? {
            val sb = StringBuilder()
            while (true) {
                val b = inp.read()
                if (b == -1) return if (sb.isEmpty()) null else sb.toString()
                if (b == '\n'.code) break
                if (b != '\r'.code) sb.append(b.toChar())
            }
            return sb.toString()
        }

        /**
         * Writes an HTTP/1.1 JSON response without ever propagating SocketException (Broken pipe /
         * Connection reset) when a caller closes its socket early on timeout.
         * Returns true if flushed cleanly, false if the peer disconnected.
         */
        internal fun writeJsonSafe(out: OutputStream, status: Int, body: String): Boolean {
            val bytes = body.toByteArray(Charsets.UTF_8)
            val reason = when (status) {
                200 -> "OK"; 400 -> "Bad Request"; 401 -> "Unauthorized"; 403 -> "Forbidden"; 404 -> "Not Found"
                409 -> "Conflict"; 422 -> "Unprocessable Entity"; 429 -> "Too Many Requests"
                500 -> "Internal Server Error"; 503 -> "Service Unavailable"; else -> "Error"
            }
            val hdr = "HTTP/1.1 $status $reason\r\n" +
                "Content-Type: application/json; charset=utf-8\r\n" +
                "Content-Length: ${bytes.size}\r\n" +
                "Connection: close\r\n\r\n"
            return try {
                out.write(hdr.toByteArray(Charsets.US_ASCII))
                out.write(bytes)
                out.flush()
                true
            } catch (_: IOException) {
                // Client timed out or closed socket before response write finished — normal on loopback.
                false
            } catch (_: Throwable) {
                false
            }
        }

        /**
         * Serves a single HTTP client socket with full IOException + Throwable shielding so no
         * aborted connection or handler failure can ever escape and kill the host process.
         * Returns true if response was delivered cleanly, false on peer disconnect or error.
         */
        internal fun serveClientSocket(
            sock: Socket,
            expectedToken: String = "",
            enforceToken: Boolean = expectedToken.isNotEmpty(),
            onDroppedPipe: () -> Unit = {},
            onHandlerError: (Throwable) -> Unit = {},
            router: (method: String, path: String, bodyStr: String) -> Pair<Int, String>
        ): Boolean {
            return try {
                sock.soTimeout = 50_000
                sock.use { s ->
                    val inp = BufferedInputStream(s.getInputStream())
                    val out = s.getOutputStream()

                    val requestLine = readHttpLine(inp) ?: return false
                    val parts = requestLine.split(" ")
                    if (parts.size < 2) return false
                    val method = parts[0].uppercase()
                    val path = parts[1].substringBefore("?")

                    var contentLength = 0
                    var hostHdr: String? = null
                    var originHdr: String? = null
                    var sfsHdr: String? = null
                    var tokenHdr: String = ""
                    while (true) {
                        val line = readHttpLine(inp) ?: break
                        if (line.isEmpty()) break
                        val colon = line.indexOf(':')
                        if (colon > 0) {
                            val k = line.substring(0, colon).trim().lowercase()
                            val v = line.substring(colon + 1).trim()
                            when (k) {
                                "content-length" -> contentLength = v.toIntOrNull() ?: 0
                                "host" -> hostHdr = v
                                "origin" -> originHdr = v
                                "sec-fetch-site" -> sfsHdr = v
                                "x-station-token" -> tokenHdr = v
                            }
                        }
                    }

                    val hdrErr = BrowserSessionController.validateLoopbackHeaders(hostHdr, originHdr, sfsHdr)
                    if (hdrErr != null) {
                        val safeErr = hdrErr.replace("\\", "\\\\").replace("\"", "'")
                        val errJson = "{\"ok\":false,\"fault_class\":\"POLICY_DENIED\",\"error\":\"$safeErr\"}"
                        val written = writeJsonSafe(out, 403, errJson)
                        if (!written) onDroppedPipe()
                        return written
                    }

                    // S-08 / Rank #14: Enforce X-Station-Token fail-closed on non-probe endpoints
                    val isPublicProbe = method == "GET" && (path == "/ping" || path == "/health")
                    if (!isPublicProbe && enforceToken) {
                        val valid = expectedToken.isNotEmpty() && constantTimeEquals(tokenHdr, expectedToken)
                        if (!valid) {
                            val errMsg = if (expectedToken.isEmpty()) {
                                "Local token required (require_local_token=true) but no token is configured on :19827"
                            } else {
                                "Missing or invalid X-Station-Token on :19827"
                            }
                            val errJson = "{\"ok\":false,\"fault_class\":\"UNAUTHORIZED\",\"error\":\"$errMsg\"}"
                            val written = writeJsonSafe(out, 401, errJson)
                            if (!written) onDroppedPipe()
                            return written
                        }
                    }

                    val bodyStr = if (contentLength > 0 && contentLength < 512_000) {
                        val buf = ByteArray(contentLength)
                        var read = 0
                        while (read < contentLength) {
                            val n = inp.read(buf, read, contentLength - read)
                            if (n <= 0) break
                            read += n
                        }
                        String(buf, 0, read, Charsets.UTF_8)
                    } else ""

                    val (status, respBody) = try {
                        router(method, path, bodyStr)
                    } catch (t: Throwable) {
                        onHandlerError(t)
                        val msg = (t.message ?: t.javaClass.simpleName).replace("\"", "'")
                        500 to "{\"ok\":false,\"error_code\":\"ERR_INTERNAL\",\"error\":\"$msg\"}"
                    }

                    val written = writeJsonSafe(out, status, respBody)
                    if (!written) onDroppedPipe()
                    written
                }
            } catch (_: IOException) {
                onDroppedPipe()
                false
            } catch (t: Throwable) {
                onHandlerError(t)
                false
            } finally {
                try { if (!sock.isClosed) sock.close() } catch (_: Throwable) {}
            }
        }
    }

    private val running = AtomicBoolean(false)
    private val pool = Executors.newCachedThreadPool()
    @Volatile
    private var serverSocket: ServerSocket? = null
    private val startedAtMs = System.currentTimeMillis()
    private val droppedPipes = AtomicLong(0L)
    private val handlerErrors = AtomicLong(0L)

    fun isListening(): Boolean {
        val ss = serverSocket
        return running.get() && ss != null && !ss.isClosed && ss.isBound
    }

    fun ensureRunning() {
        if (!isListening()) {
            stop()
            start()
        }
    }

    fun start() {
        if (!running.compareAndSet(false, true)) return
        pool.execute {
            try {
                val ss = ServerSocket().apply {
                    reuseAddress = true
                    bind(InetSocketAddress(InetAddress.getByName("127.0.0.1"), port), 32)
                }
                serverSocket = ss
                while (running.get()) {
                    val sock = try {
                        ss.accept()
                    } catch (_: Throwable) {
                        if (!running.get() || ss.isClosed) break
                        continue
                    }
                    pool.execute {
                        try {
                            handleClient(sock)
                        } catch (_: IOException) {
                            droppedPipes.incrementAndGet()
                        } catch (t: Throwable) {
                            handlerErrors.incrementAndGet()
                            try { Log.w(TAG, "Worker shield caught ${t.javaClass.simpleName}: ${t.message}") } catch (_: Throwable) {}
                        } finally {
                            try { if (!sock.isClosed) sock.close() } catch (_: Throwable) {}
                        }
                    }
                }
            } catch (t: Throwable) {
                try { Log.w(TAG, "Accept loop exited: ${t.javaClass.simpleName}: ${t.message}") } catch (_: Throwable) {}
            } finally {
                running.set(false)
                try { serverSocket?.close() } catch (_: Throwable) {}
                serverSocket = null
            }
        }
    }

    fun stop() {
        running.set(false)
        try { serverSocket?.close() } catch (_: Throwable) {}
        serverSocket = null
    }

    /** Unified RPC entrypoint used by GatewayWsClient (remote WSS) & LocalHttpServer (ADB). */
    fun dispatchRpc(req: JSONObject): JSONObject {
        return try {
            val cmd = req.optString("cmd", "").lowercase()
            val params = req.optJSONObject("params") ?: req
            val (_, json) = when (cmd) {
                "ping", "status" -> buildPing()
                "apps" -> 200 to listApps(params.optString("filter", ""))
                "snapshot" -> handleSnapshot(params)
                "screenshot" -> handleScreenshot()
                "act" -> handleAct(params)
                "batch" -> handleBatch(params)
                "volume" -> VolumeController.handleVolume(context, params)
                "ota_update" -> OtaUpdater.startUpdate(context, wsClient, params)
                "deep_link", "open_preset" -> handleDeepLink(params)
                // S-05: Full remote WSS Gateway access to embedded GeckoView Browser & OAuth Custom Tabs!
                "browser_tabs" -> 200 to GeckoBrowserEngine.listTabsJson()
                "browser_downloads" -> 200 to GeckoBrowserEngine.getDownloadsJson()
                "browser_open" -> 200 to GeckoBrowserEngine.openTab(
                    context,
                    params.optString("url", "about:blank"),
                    params.optBoolean("active", true),
                    params.optString("context_id", "").trim().ifEmpty { null }
                )
                "browser_navigate" -> 200 to GeckoBrowserEngine.navigate(context, params.optString("url", ""), params.optString("tab_id", "").ifEmpty { null })
                "browser_select" -> {
                    val ok = GeckoBrowserEngine.switchTab(params.optString("tab_id", ""))
                    (if (ok) 200 else 404) to JSONObject().put("ok", ok).put("tab_id", params.optString("tab_id", ""))
                }
                "browser_read" -> {
                    params.put("cmd", "read")
                    val r = GeckoBrowserEngine.sendExtensionCommand(context, params)
                    (if (r.optBoolean("ok")) 200 else 503) to r
                }
                "browser_close" -> {
                    val ok = GeckoBrowserEngine.closeTab(params.optString("tab_id", ""))
                    (if (ok) 200 else 404) to JSONObject().put("ok", ok)
                }
                "browser_snapshot" -> {
                    params.put("cmd", "snapshot")
                    val r = GeckoBrowserEngine.sendExtensionCommand(context, params)
                    (if (r.optBoolean("ok")) 200 else 503) to r
                }
                "browser_act" -> {
                    if (params.has("expected_epoch") && !params.isNull("expected_epoch")) {
                        val stale = BrowserSessionController.checkEpoch(params.optLong("expected_epoch"), GeckoBrowserEngine.currentEpoch())
                        if (stale != null) return stale
                    }
                    params.put("cmd", "act")
                    val r = GeckoBrowserEngine.sendExtensionCommand(context, params)
                    (if (r.optBoolean("ok")) 200 else 422) to r
                }
                "browser_upload" -> {
                    val arr = params.optJSONArray("files") ?: org.json.JSONArray()
                    val files = (0 until arr.length()).mapNotNull { arr.optString(it, "").takeIf { s -> s.isNotEmpty() } }
                    val tabId = params.optString("tab_id", "").trim().ifEmpty { null }
                    val r = GeckoBrowserEngine.queueSilentUpload(files, tabId, context.cacheDir)
                    (if (r.optBoolean("ok")) 200 else 400) to r
                }
                "browser_native_tap" -> handleBrowserNativeTap(params)
                "browser_pause" -> {
                    val r = BrowserSessionController.pause(params.optString("reason", "remote_rpc"))
                    if (GeckoBrowserEngine.isReady()) GeckoBrowserEngine.setAllActive(false)
                    200 to r
                }
                "browser_resume" -> {
                    val r = BrowserSessionController.resume()
                    if (GeckoBrowserEngine.isReady()) GeckoBrowserEngine.setAllActive(true)
                    200 to r
                }
                "oauth_tab" -> BrowserSessionController.launchOAuthCustomTab(context, params.optString("url", ""))
                "stop" -> handleStop()
                else -> 400 to JSONObject().put("ok", false).put("error", "Unknown RPC cmd '$cmd'")
            }
            json
        } catch (t: Throwable) {
            handlerErrors.incrementAndGet()
            JSONObject()
                .put("ok", false)
                .put("error_code", "ERR_INTERNAL")
                .put("error", "${t.javaClass.simpleName}: ${t.message ?: ""}")
        }
    }

    private fun currentLocalTokenPolicy(): LocalTokenPolicy {
        val prefs = context.getSharedPreferences(PREFS_NAME, Context.MODE_PRIVATE)
        val requirePref = prefs.getBoolean("require_local_token", false)
        val localTokenPref = prefs.getString("local_token", "") ?: ""
        val fileToken = readLocalTokenFile()
        return resolveLocalTokenPolicy(
            requireLocalTokenPref = requirePref,
            localTokenPref = localTokenPref,
            fileToken = fileToken,
            wsDeviceToken = wsClient.deviceToken,
        )
    }

    private fun handleClient(sock: Socket) {
        val policy = currentLocalTokenPolicy()
        serveClientSocket(
            sock = sock,
            expectedToken = policy.expectedToken,
            enforceToken = policy.enforce,
            onDroppedPipe = { droppedPipes.incrementAndGet() },
            onHandlerError = { t ->
                handlerErrors.incrementAndGet()
                try { Log.w(TAG, "HTTP handler error: ${t.javaClass.simpleName}: ${t.message}") } catch (_: Throwable) {}
            }
        ) { method, path, bodyStr ->
            val (status, json) = routeHttp(method, path, bodyStr)
            status to json.toString()
        }
    }

    private fun routeHttp(method: String, path: String, bodyStr: String): Pair<Int, JSONObject> {
        if (method == "GET" && (path == "/ping" || path == "/health")) return buildPing()
        if (method == "POST" && path == "/stop") return handleStop()
        if (method == "GET" && path == "/apps") return 200 to listApps("")

        if (method == "POST" && path == "/config") {
            val req = try { JSONObject(bodyStr.ifBlank { "{}" }) } catch (_: Exception) {
                return 400 to JSONObject().put("ok", false).put("error", "Invalid JSON")
            }
            val url = req.optString("gateway_url", "").trim()
            val token = req.optString("device_token", "").trim()
            val hasLocalToken = req.has("local_token")
            val hasRequireLocalToken = req.has("require_local_token")
            val prefs = context.getSharedPreferences(PREFS_NAME, Context.MODE_PRIVATE)
            val editor = prefs.edit()
            if (hasLocalToken) {
                editor.putString("local_token", req.optString("local_token", "").trim())
            }
            if (hasRequireLocalToken) {
                editor.putBoolean("require_local_token", req.optBoolean("require_local_token", false))
            }
            if (hasLocalToken || hasRequireLocalToken) {
                editor.apply()
            }
            val wsRequested = url.isNotEmpty() || token.isNotEmpty()
            if (wsRequested) {
                if (url.isEmpty() || token.isEmpty()) {
                    return 400 to JSONObject().put("ok", false).put("error", "gateway_url and device_token required")
                }
                wsClient.configureAndStart(url, token)
            } else if (!hasLocalToken && !hasRequireLocalToken) {
                return 400 to JSONObject().put("ok", false).put("error", "gateway_url and device_token required")
            }
            val policy = currentLocalTokenPolicy()
            return 200 to JSONObject()
                .put("ok", true)
                .put("gateway_url", if (wsRequested) url else wsClient.gatewayUrl)
                .put("ws_connecting", wsRequested)
                .put("local_token_enforced", policy.enforce)
        }

        if (method == "GET" && path == "/snapshot") return handleSnapshot(JSONObject())
        if (method == "GET" && path == "/screenshot") return handleScreenshot()

        if (method == "POST" && path == "/deep_link") {
            val req = try { JSONObject(bodyStr.ifBlank { "{}" }) } catch (_: Exception) {
                return 400 to JSONObject().put("ok", false).put("error", "Invalid JSON")
            }
            return handleDeepLink(req)
        }

        if (method == "POST" && path == "/act") {
            val req = try { JSONObject(bodyStr.ifBlank { "{}" }) } catch (_: Exception) {
                return 400 to JSONObject().put("ok", false).put("error", "Invalid JSON")
            }
            return handleAct(req)
        }

        if (method == "POST" && path == "/batch") {
            val req = try { JSONObject(bodyStr.ifBlank { "{}" }) } catch (_: Exception) {
                return 400 to JSONObject().put("ok", false).put("error", "Invalid JSON")
            }
            return handleBatch(req)
        }

        if ((method == "GET" || method == "POST") && path == "/volume") {
            val req = try { JSONObject(bodyStr.ifBlank { "{}" }) } catch (_: Exception) {
                return 400 to JSONObject().put("ok", false).put("error", "Invalid JSON")
            }
            return VolumeController.handleVolume(context, req)
        }

        if (method == "POST" && path == "/ota_update") {
            val req = try { JSONObject(bodyStr.ifBlank { "{}" }) } catch (_: Exception) {
                return 400 to JSONObject().put("ok", false).put("error", "Invalid JSON")
            }
            return OtaUpdater.startUpdate(context, wsClient, req)
        }

        if (method == "POST" && path == "/browser/pause") {
            val req = try { JSONObject(bodyStr.ifBlank { "{}" }) } catch (_: Exception) { JSONObject() }
            val res = BrowserSessionController.pause(req.optString("reason", "media_mutex"))
            if (GeckoBrowserEngine.isReady()) GeckoBrowserEngine.setAllActive(false)
            return 200 to res
        }

        if (method == "POST" && path == "/browser/resume") {
            val res = BrowserSessionController.resume()
            if (GeckoBrowserEngine.isReady()) GeckoBrowserEngine.setAllActive(true)
            return 200 to res
        }

        if (method == "GET" && path == "/browser/tabs") {
            return 200 to GeckoBrowserEngine.listTabsJson()
        }

        if (method == "GET" && path == "/browser/downloads") {
            return 200 to GeckoBrowserEngine.getDownloadsJson()
        }

        if (method == "POST" && path == "/browser/open") {
            val req = try { JSONObject(bodyStr.ifBlank { "{}" }) } catch (_: Exception) { JSONObject() }
            val ctxId = req.optString("context_id", "").trim().ifEmpty { null }
            return 200 to GeckoBrowserEngine.openTab(
                context,
                req.optString("url", "about:blank"),
                req.optBoolean("active", true),
                ctxId
            )
        }

        if (method == "POST" && path == "/browser/navigate") {
            val req = try { JSONObject(bodyStr.ifBlank { "{}" }) } catch (_: Exception) { JSONObject() }
            return 200 to GeckoBrowserEngine.navigate(context, req.optString("url", ""), req.optString("tab_id", "").ifEmpty { null })
        }

        if (method == "POST" && path == "/browser/select") {
            val req = try { JSONObject(bodyStr.ifBlank { "{}" }) } catch (_: Exception) { JSONObject() }
            val tid = req.optString("tab_id", "")
            val ok = GeckoBrowserEngine.switchTab(tid)
            return (if (ok) 200 else 404) to JSONObject().put("ok", ok).put("tab_id", tid)
        }

        if (method == "POST" && path == "/browser/read") {
            val req = try { JSONObject(bodyStr.ifBlank { "{}" }) } catch (_: Exception) { JSONObject() }
            req.put("cmd", "read")
            val res = GeckoBrowserEngine.sendExtensionCommand(context, req)
            return (if (res.optBoolean("ok")) 200 else 503) to res
        }

        if (method == "POST" && path == "/browser/close") {
            val req = try { JSONObject(bodyStr.ifBlank { "{}" }) } catch (_: Exception) { JSONObject() }
            val ok = GeckoBrowserEngine.closeTab(req.optString("tab_id", ""))
            return (if (ok) 200 else 404) to JSONObject().put("ok", ok)
        }

        if (method == "POST" && path == "/browser/snapshot") {
            val req = try { JSONObject(bodyStr.ifBlank { "{}" }) } catch (_: Exception) { JSONObject() }
            req.put("cmd", "snapshot")
            val res = GeckoBrowserEngine.sendExtensionCommand(context, req)
            return (if (res.optBoolean("ok")) 200 else 503) to res
        }

        if (method == "POST" && path == "/browser/act") {
            val req = try { JSONObject(bodyStr.ifBlank { "{}" }) } catch (_: Exception) { JSONObject() }
            if (req.has("expected_epoch") && !req.isNull("expected_epoch")) {
                BrowserSessionController.checkEpoch(req.optLong("expected_epoch"), GeckoBrowserEngine.currentEpoch())?.let {
                    return 409 to it
                }
            }
            req.put("cmd", "act")
            val res = GeckoBrowserEngine.sendExtensionCommand(context, req)
            return (if (res.optBoolean("ok")) 200 else 422) to res
        }

        if (method == "POST" && path == "/browser/upload") {
            val req = try { JSONObject(bodyStr.ifBlank { "{}" }) } catch (_: Exception) { JSONObject() }
            val arr = req.optJSONArray("files") ?: org.json.JSONArray()
            val files = (0 until arr.length()).mapNotNull { arr.optString(it, "").takeIf { s -> s.isNotEmpty() } }
            val tabId = req.optString("tab_id", "").trim().ifEmpty { null }
            val res = GeckoBrowserEngine.queueSilentUpload(files, tabId, context.cacheDir)
            return (if (res.optBoolean("ok")) 200 else 400) to res
        }

        if (method == "POST" && path == "/browser/native_tap") {
            val req = try { JSONObject(bodyStr.ifBlank { "{}" }) } catch (_: Exception) { JSONObject() }
            return handleBrowserNativeTap(req)
        }

        if (method == "POST" && path == "/oauth_tab") {
            val req = try { JSONObject(bodyStr.ifBlank { "{}" }) } catch (_: Exception) {
                return 400 to JSONObject().put("ok", false).put("error", "Invalid JSON")
            }
            return BrowserSessionController.launchOAuthCustomTab(context, req.optString("url", ""))
        }

        return 404 to JSONObject().put("ok", false).put("error", "Unknown endpoint $method $path")
    }

    private fun handleBrowserNativeTap(req: JSONObject): Pair<Int, JSONObject> {
        val tabId = req.optString("tab_id", "").trim().ifEmpty { null }
        val waitMs = req.optLong("wait_ms", 900L)
        if (req.has("nx") && req.has("ny")) {
            val res = GeckoBrowserEngine.nativeTapNormalized(context, tabId, req.optDouble("nx", 0.5), req.optDouble("ny", 0.5), waitMs)
            return (if (res.optBoolean("ok")) 200 else 422) to res
        }
        val target = req.optString("target", "").trim()
        val locReq = JSONObject()
            .put("cmd", "act")
            .put("action", if (target.isNotEmpty()) "locate" else "locate_file_trigger")
        if (target.isNotEmpty()) locReq.put("target", target)
        if (tabId != null) locReq.put("tab_id", tabId)
        val locRes = GeckoBrowserEngine.sendExtensionCommand(context, locReq)
        if (!locRes.optBoolean("ok")) {
            return 422 to locRes
        }
        val nx = locRes.optDouble("nx", -1.0)
        val ny = locRes.optDouble("ny", -1.0)
        if (nx < 0.0 || ny < 0.0) {
            return 422 to JSONObject().put("ok", false).put("error", "Invalid located coordinates").put("locate", locRes)
        }
        val effTabId = locRes.optString("tab_id", "").trim().ifEmpty { tabId }
        val tapRes = GeckoBrowserEngine.nativeTapNormalized(context, effTabId, nx, ny, waitMs)
        tapRes.put("located_label", locRes.optString("label", ""))
        tapRes.put("located_tag", locRes.optString("tag", ""))
        return (if (tapRes.optBoolean("ok")) 200 else 422) to tapRes
    }

    private fun buildPing(): Pair<Int, JSONObject> {
        val svc = StationAccessibilityService.instance.get()
        val mem = Debug.MemoryInfo()
        Debug.getMemoryInfo(mem)
        val pkgInfo = try {
            context.packageManager.getPackageInfo(context.packageName, 0)
        } catch (_: Exception) { null }
        val verName = pkgInfo?.versionName ?: "0.3.1-ota"
        val verCode = pkgInfo?.longVersionCode ?: 4L
        val installerPkg = OtaUpdater.installerPackageName(context)
        val policy = currentLocalTokenPolicy()
        val bat = BrowserSessionController.readBatteryInfo(context)
        return 200 to JSONObject().apply {
            put("ok", true)
            put("version", verName)
            put("version_code", verCode)
            put("installer_package", installerPkg)
            put("ota_ready", OtaUpdater.canRequestInstalls(context))
            put("ota_unattended_eligible", installerPkg == context.packageName && OtaUpdater.canRequestInstalls(context))
            put("ota_last", OtaUpdater.lastStatusJson(context))
            put("device_id", BrowserSessionController.deviceId(context))
            put("model", BrowserSessionController.deviceModelLabel())
            put("manufacturer", android.os.Build.MANUFACTURER ?: "")
            put("android", BrowserSessionController.androidVersionLabel())
            put("local_token_enforced", policy.enforce)
            put("a11y_connected", svc != null)
            put("ws_connected", wsClient.isConnected())
            put("ws_reconnects", wsClient.totalReconnects())
            put("gateway_url", wsClient.gatewayUrl)
            if (wsClient.lastError.isNotEmpty()) put("ws_last_error", wsClient.lastError)
            put("foreground_pkg", svc?.lastForegroundPackage ?: "")
            put("device_locked", svc?.isDeviceLocked() ?: false)
            put("screen_interactive", svc?.isScreenInteractive() ?: false)
            put("pss_kb", mem.totalPss)
            put("pss_mb", Math.round((mem.totalPss / 1024.0) * 10.0) / 10.0)
            put("uptime_ms", System.currentTimeMillis() - startedAtMs)
            put("http_listening", isListening())
            put("http_dropped_pipes", droppedPipes.get())
            put("http_handler_errors", handlerErrors.get())
            put("browser_paused", BrowserSessionController.isPaused())
            put("epoch", svc?.currentUiSeq() ?: 0L)
            val availMb = BrowserSessionController.readMemAvailableMb()
            if (availMb >= 0) put("mem_avail_mb", availMb)
            bat.tempC?.let { put("battery_temp_c", it) }
            bat.pct?.let { put("battery_pct", it) }
            bat.plugged?.let { put("battery_plugged", it) }
        }
    }

    private fun handleStop(): Pair<Int, JSONObject> {
        val svc = StationAccessibilityService.instance.get()
        val gen = svc?.abortAll() ?: 0L
        return 200 to JSONObject().put("ok", true).put("aborted", true).put("kill_generation", gen)
    }

    private fun handleSnapshot(req: JSONObject): Pair<Int, JSONObject> {
        val svc = StationAccessibilityService.instance.get()
            ?: return 503 to JSONObject().put("ok", false).put("error_code", "ERR_A11Y_DISCONNECTED").put("error", "StationAccessibilityService is not enabled/bound.")
        val force = req.optBoolean("force", false)
        val compact = req.optBoolean("compact", true)
        val snap = svc.captureSnapshot(forceRefresh = force, compact = compact)
        val json = snap.toJson().apply {
            put("epoch", svc.currentUiSeq())
            put("browser_paused", BrowserSessionController.isPaused())
            put("stuck_count", svc.stuckCount())
            put("stuck", svc.stuckCount() >= 2)
        }
        return (if (snap.ok) 200 else 422) to json
    }

    private fun handleDeepLink(req: JSONObject): Pair<Int, JSONObject> {
        val svc = StationAccessibilityService.instance.get()
        val beforeSeq = svc?.currentUiSeq() ?: 0L
        val preset = req.optString("preset", "")
        val allowed = parseAllowedPackages(req)
        val (status, res) = if (preset.isNotEmpty()) {
            DeepLinkRouter.openPreset(context, preset, req, allowed)
        } else {
            DeepLinkRouter.openAppOrDeepLink(context, req.optString("package", ""), req.optString("url", ""), allowed)
        }
        if (res.optBoolean("ok", false) && svc != null) {
            svc.invalidateSnapshot()
            val skipUiWait = res.optBoolean("skip_ui_wait", false)
            if (!skipUiWait && req.optBoolean("include_snapshot", true)) {
                val pkg = res.optString("package", "")
                val (mw, sw) = StationAccessibilityService.settleProfileFor("open_preset", pkg)
                svc.attachSettledSnapshot(res, beforeSeq, maxWaitMs = mw, settleMs = sw, expectPackage = pkg)
            }
        }
        return status to res
    }

    private fun handleBatch(req: JSONObject): Pair<Int, JSONObject> {
        val svc = StationAccessibilityService.instance.get()
            ?: return 503 to JSONObject().put("ok", false).put("error_code", "ERR_A11Y_DISCONNECTED").put("error", "StationAccessibilityService is not enabled/bound.")
        val steps = req.optJSONArray("steps")
            ?: return 400 to JSONObject().put("ok", false).put("error", "Missing 'steps' array")
        val allowed = parseAllowedPackages(req)
        val interactiveBio = req.optBoolean("interactive_biometric", true)
        val includeSnap = req.optBoolean("include_snapshot", true)
        val res = svc.performBatch(steps, allowed, interactiveBio, includeSnap)
        return (if (res.optBoolean("ok", false)) 200 else 422) to res
    }

    private fun handleScreenshot(): Pair<Int, JSONObject> {
        val svc = StationAccessibilityService.instance.get()
            ?: return 503 to JSONObject().put("ok", false).put("error_code", "ERR_A11Y_DISCONNECTED").put("error", "StationAccessibilityService is not enabled/bound.")
        val res = svc.captureScreenshotBase64()
        return (if (res.optBoolean("ok")) 200 else 429) to res
    }

    private fun handleAct(req: JSONObject): Pair<Int, JSONObject> {
        val svc = StationAccessibilityService.instance.get()
            ?: return 503 to JSONObject().put("ok", false).put("error_code", "ERR_A11Y_DISCONNECTED").put("error", "StationAccessibilityService is not enabled/bound.")
        if (req.has("expected_epoch") && !req.isNull("expected_epoch")) {
            val exp = req.optLong("expected_epoch", -1L)
            if (exp >= 0L) {
                BrowserSessionController.checkEpoch(exp, svc.currentUiSeq())?.let { stale ->
                    return 409 to stale
                }
            }
        }
        val action = req.optString("action", "")
        val allowed = parseAllowedPackages(req)
        val includeSnap = req.optBoolean("include_snapshot", true)
        if (action.equals("scroll_until", true)) {
            val res = svc.runScrollUntil(
                text = req.optString("text", req.optString("value", "")),
                direction = req.optString("direction", "down"),
                maxScrolls = req.optInt("max_scrolls", 5),
                taskAllowedPackages = allowed
            )
            if (includeSnap && res.optBoolean("ok", false)) {
                svc.attachSettledSnapshot(res, svc.currentUiSeq(), maxWaitMs = 120L, settleMs = 40L)
            }
            return (if (res.optBoolean("ok", false)) 200 else 422) to res
        }
        if (action.equals("fill_form", true)) {
            val fields = req.optJSONArray("fields") ?: org.json.JSONArray()
            val res = svc.runFillForm(
                fields = fields,
                submitTarget = req.optString("submit_target", "").takeIf { it.isNotEmpty() },
                taskAllowedPackages = allowed,
                interactiveBiometric = req.optBoolean("interactive_biometric", true)
            )
            if (includeSnap && res.optBoolean("ok", false)) {
                svc.attachSettledSnapshot(res, svc.currentUiSeq(), maxWaitMs = 350L, settleMs = 85L)
            }
            return (if (res.optBoolean("ok", false)) 200 else 422) to res
        }
        if (action.equals("open_app", true)) {
            val beforeSeq = svc.currentUiSeq()
            val (code, res) = DeepLinkRouter.openAppOrDeepLink(
                context = context,
                pkg = req.optString("package", ""),
                deepLink = req.optString("url", ""),
                taskAllowedPackages = allowed
            )
            if (res.optBoolean("ok", false)) {
                svc.invalidateSnapshot()
                if (includeSnap) {
                    val pkg = res.optString("package", "")
                    val (mw, sw) = StationAccessibilityService.settleProfileFor("open_app", pkg)
                    svc.attachSettledSnapshot(res, beforeSeq, maxWaitMs = mw, settleMs = sw, expectPackage = pkg)
                }
            }
            return code to res
        }
        val target = req.optString("target", "").takeIf { it.isNotEmpty() }
        val value = req.optString("value", "").takeIf { it.isNotEmpty() }
        val interactiveBio = req.optBoolean("interactive_biometric", true)
        val submit = req.optBoolean("submit", false)
        val res = svc.performAction(action, target, value, allowed, interactiveBio, submit, includeSnap)
        val status = when {
            res.optBoolean("ok") -> 200
            res.optString("verdict") in setOf("REQUIRE_BIOMETRIC", "DENY", "USER_DENIED_BIOMETRIC") -> 403
            else -> 422
        }
        return status to res
    }

    private fun parseAllowedPackages(req: JSONObject): Set<String> {
        val arr = req.optJSONArray("task_allowed_packages") ?: return emptySet()
        val out = mutableSetOf<String>()
        for (i in 0 until arr.length()) {
            val s = arr.optString(i, "").trim()
            if (s.isNotEmpty()) out.add(s)
        }
        return out
    }

    private fun listApps(filter: String): JSONObject {
        val pm = context.packageManager
        val active = JSONArray()
        val archived = JSONArray()
        val q = filter.trim().lowercase()
        val pkgs = pm.getInstalledApplications(PackageManager.GET_META_DATA)
        for (ai in pkgs) {
            if (pm.getLaunchIntentForPackage(ai.packageName) == null) continue
            val label = pm.getApplicationLabel(ai)?.toString() ?: ""
            if (q.isNotEmpty() && !ai.packageName.lowercase().contains(q) && !label.lowercase().contains(q)) continue
            val size = File(ai.sourceDir).length()
            val hasSplits = !ai.splitSourceDirs.isNullOrEmpty()
            val obj = JSONObject()
                .put("package", ai.packageName)
                .put("label", label)
                .put("denylisted", SafetyPolicy.isDenylistedPackage(ai.packageName))
                .put("base_bytes", size)
            if (size < 1_000_000L && !hasSplits) archived.put(obj) else active.put(obj)
        }
        return JSONObject()
            .put("ok", true)
            .put("active_count", active.length())
            .put("archived_stub_count", archived.length())
            .put("active", active)
            .put("archived_stubs", archived)
    }

    private fun writeJson(out: OutputStream, status: Int, body: String) {
        writeJsonSafe(out, status, body)
    }
}
