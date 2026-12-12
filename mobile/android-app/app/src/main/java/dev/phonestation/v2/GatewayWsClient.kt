package dev.phonestation.v2

import android.content.Context
import org.json.JSONObject
import java.io.BufferedInputStream
import java.io.ByteArrayOutputStream
import java.net.Socket
import java.net.URI
import java.security.SecureRandom
import java.util.Base64
import java.util.concurrent.Executors
import java.util.concurrent.atomic.AtomicBoolean
import java.util.concurrent.atomic.AtomicLong
import javax.net.ssl.SSLSocketFactory

/**
 * Self-healing, zero-dependency RFC 6455 outbound WebSocket client (ws:// or wss://):
 * - Instant wakeup via wakeLock monitor on WiFi<->4G NetworkCallback or /config (zero 15s stall)
 * - Active Pong deadline watchdog (15s ping interval, force-closes zombie TCP sockets at >35s silence)
 * - Exponential backoff (1s -> 2s -> 4s -> max 15s) + permanent Tailscale Funnel default fallback
 */
class GatewayWsClient(
    private val context: Context,
    private val commandHandler: (JSONObject) -> JSONObject
) {
    companion object {
        const val DEFAULT_PERMANENT_WSS = "wss://your-node.tailnet.ts.net/phone-station/ws/device"
        private const val PING_INTERVAL_MS = 15_000L
        private const val ZOMBIE_DEADLINE_MS = 38_000L
        private const val DEFAULT_TX_BUF_BYTES = 16 * 1024
        private const val SHRINK_TX_BUF_THRESHOLD = 64 * 1024

        /** Zero-copy RFC 6455 masked frame encoder using 4-byte-chunked XOR. Returns total bytes written into dst. */
        fun encodeMaskedFrame(
            opcode: Int,
            payload: ByteArray,
            maskInt: Int,
            dst: ByteArray
        ): Int {
            val len = payload.size
            var off = 0
            dst[off++] = (0x80 or (opcode and 0x0F)).toByte()
            when {
                len <= 125 -> dst[off++] = (0x80 or len).toByte()
                len <= 65535 -> {
                    dst[off++] = (0x80 or 126).toByte()
                    dst[off++] = ((len ushr 8) and 0xFF).toByte()
                    dst[off++] = (len and 0xFF).toByte()
                }
                else -> {
                    dst[off++] = (0x80 or 127).toByte()
                    val len64 = len.toLong()
                    for (shift in 56 downTo 0 step 8) {
                        dst[off++] = ((len64 ushr shift) and 0xFFL).toByte()
                    }
                }
            }
            val m0 = (maskInt ushr 24) and 0xFF
            val m1 = (maskInt ushr 16) and 0xFF
            val m2 = (maskInt ushr 8) and 0xFF
            val m3 = maskInt and 0xFF
            dst[off++] = m0.toByte()
            dst[off++] = m1.toByte()
            dst[off++] = m2.toByte()
            dst[off++] = m3.toByte()

            var i = 0
            val fastLimit = len and 3.inv()
            while (i < fastLimit) {
                dst[off++] = (payload[i].toInt() xor m0).toByte()
                dst[off++] = (payload[i + 1].toInt() xor m1).toByte()
                dst[off++] = (payload[i + 2].toInt() xor m2).toByte()
                dst[off++] = (payload[i + 3].toInt() xor m3).toByte()
                i += 4
            }
            while (i < len) {
                val mb = when (i and 3) { 0 -> m0; 1 -> m1; 2 -> m2; else -> m3 }
                dst[off++] = (payload[i].toInt() xor mb).toByte()
                i++
            }
            return off
        }

        fun unmaskInPlace(data: ByteArray, maskKey: ByteArray) {
            val m0 = maskKey[0].toInt() and 0xFF
            val m1 = maskKey[1].toInt() and 0xFF
            val m2 = maskKey[2].toInt() and 0xFF
            val m3 = maskKey[3].toInt() and 0xFF
            val len = data.size
            var i = 0
            val fastLimit = len and 3.inv()
            while (i < fastLimit) {
                data[i] = (data[i].toInt() xor m0).toByte()
                data[i + 1] = (data[i + 1].toInt() xor m1).toByte()
                data[i + 2] = (data[i + 2].toInt() xor m2).toByte()
                data[i + 3] = (data[i + 3].toInt() xor m3).toByte()
                i += 4
            }
            while (i < len) {
                data[i] = (data[i].toInt() xor (maskKey[i and 3].toInt() and 0xFF)).toByte()
                i++
            }
        }
    }

    private val running = AtomicBoolean(false)
    private val connected = AtomicBoolean(false)
    private val lastRxMs = AtomicLong(0L)
    private val reconnectCount = AtomicLong(0L)
    private val wakeMonitor = Object()
    private val exec = Executors.newSingleThreadExecutor()
    private val worker = Executors.newCachedThreadPool()
    private val rng = SecureRandom()

    @Volatile
    private var currentSocket: Socket? = null

    @Volatile
    var gatewayUrl: String = ""
        private set

    @Volatile
    var deviceToken: String = ""
        private set

    @Volatile
    var lastError: String = ""
        private set

    fun isConnected(): Boolean = connected.get()
    fun totalReconnects(): Long = reconnectCount.get()

    fun configureAndStart(url: String, token: String) {
        gatewayUrl = url.trim().ifEmpty { DEFAULT_PERMANENT_WSS }
        deviceToken = token.trim()
        val prefs = context.getSharedPreferences("phone_station_cfg", Context.MODE_PRIVATE)
        prefs.edit()
            .putString("gateway_url", gatewayUrl)
            .putString("device_token", deviceToken)
            .apply()
        reconnectNow()
    }

    fun startFromSavedConfig() {
        val prefs = context.getSharedPreferences("phone_station_cfg", Context.MODE_PRIVATE)
        val savedUrl = prefs.getString("gateway_url", "") ?: ""
        gatewayUrl = savedUrl.ifEmpty { DEFAULT_PERMANENT_WSS }
        deviceToken = prefs.getString("device_token", "") ?: ""
        if (gatewayUrl.isNotEmpty() && deviceToken.isNotEmpty()) {
            startLoop()
        }
    }

    /** Called by ConnectivityManager.NetworkCallback when WiFi/4G comes up or switches. */
    fun onNetworkAvailable() {
        if (!connected.get()) {
            wakeBackoff()
        } else {
            // If network switched underneath us, verify socket liveness promptly
            val silentMs = System.currentTimeMillis() - lastRxMs.get()
            if (silentMs > 12_000L) {
                reconnectNow()
            }
        }
    }

    /** Called by periodic 60s service watchdog. */
    fun checkHealthAndHeal() {
        if (deviceToken.isEmpty()) return
        if (!running.get()) {
            startLoop()
            return
        }
        if (connected.get()) {
            val silentMs = System.currentTimeMillis() - lastRxMs.get()
            if (silentMs > ZOMBIE_DEADLINE_MS) {
                lastError = "Watchdog evicted zombie socket (${silentMs}ms silence)"
                reconnectNow()
            }
        } else {
            wakeBackoff()
        }
    }

    fun reconnectNow() {
        try { currentSocket?.close() } catch (_: Exception) {}
        if (gatewayUrl.isNotEmpty() && deviceToken.isNotEmpty()) {
            startLoop()
            wakeBackoff()
        }
    }

    private fun wakeBackoff() {
        synchronized(wakeMonitor) {
            wakeMonitor.notifyAll()
        }
    }

    fun stop() {
        running.set(false)
        connected.set(false)
        try { currentSocket?.close() } catch (_: Exception) {}
        wakeBackoff()
    }

    private fun startLoop() {
        if (!running.compareAndSet(false, true)) return
        exec.execute {
            var backoffMs = 1000L
            while (running.get()) {
                val url = gatewayUrl
                val token = deviceToken
                if (url.isEmpty() || token.isEmpty()) {
                    sleepInterruptible(3000L)
                    continue
                }
                val connectStart = System.currentTimeMillis()
                try {
                    connectOnce(url, token)
                    backoffMs = 1000L
                } catch (e: Throwable) {
                    lastError = e.message ?: e.javaClass.simpleName
                    // If the session stayed healthy > 20s before dropping, reset backoff immediately
                    if (System.currentTimeMillis() - connectStart > 20_000L) {
                        backoffMs = 1000L
                    }
                } finally {
                    connected.set(false)
                    try { currentSocket?.close() } catch (_: Throwable) {}
                    currentSocket = null
                }
                if (running.get()) {
                    reconnectCount.incrementAndGet()
                    sleepInterruptible(backoffMs)
                    backoffMs = (backoffMs * 2).coerceAtMost(15_000L)
                }
            }
        }
    }

    private fun sleepInterruptible(ms: Long) {
        synchronized(wakeMonitor) {
            try {
                wakeMonitor.wait(ms)
            } catch (_: InterruptedException) {}
        }
    }

    private fun connectOnce(rawUrl: String, token: String) {
        val uri = URI(rawUrl)
        val isTls = uri.scheme.equals("wss", true) || uri.scheme.equals("https", true)
        val host = uri.host ?: throw IllegalArgumentException("Invalid gateway host")
        val port = if (uri.port > 0) uri.port else if (isTls) 443 else 80
        val path = buildString {
            append(if (uri.rawPath.isNullOrEmpty()) "/ws/device" else uri.rawPath)
            if (!uri.rawQuery.isNullOrEmpty()) append("?${uri.rawQuery}")
        }

        val sock: Socket = if (isTls) {
            SSLSocketFactory.getDefault().createSocket(host, port)
        } else {
            Socket(host, port)
        }
        sock.keepAlive = true
        sock.tcpNoDelay = true
        sock.soTimeout = ZOMBIE_DEADLINE_MS.toInt()
        currentSocket = sock

        val out = sock.getOutputStream()
        val inp = BufferedInputStream(sock.getInputStream())

        val keyBytes = ByteArray(16).also { rng.nextBytes(it) }
        val wsKey = Base64.getEncoder().encodeToString(keyBytes)
        val hostHdr = if ((isTls && port == 443) || (!isTls && port == 80)) host else "$host:$port"
        val devId = BrowserSessionController.deviceId(context)
        val handshake = "GET $path HTTP/1.1\r\n" +
            "Host: $hostHdr\r\n" +
            "Upgrade: websocket\r\n" +
            "Connection: Upgrade\r\n" +
            "Sec-WebSocket-Key: $wsKey\r\n" +
            "Sec-WebSocket-Version: 13\r\n" +
            "X-Device-Token: $token\r\n" +
            "X-Device-Id: $devId\r\n\r\n"
        out.write(handshake.toByteArray(Charsets.US_ASCII))
        out.flush()

        val statusLine = readHttpLine(inp) ?: throw IllegalStateException("EOF during WS upgrade")
        if (!statusLine.contains("101")) {
            throw IllegalStateException("WS upgrade rejected: $statusLine")
        }
        while (true) {
            val h = readHttpLine(inp) ?: break
            if (h.isEmpty()) break
        }

        lastRxMs.set(System.currentTimeMillis())
        connected.set(true)
        lastError = ""

        val writeLock = Any()
        var txBuf = ByteArray(DEFAULT_TX_BUF_BYTES)
        fun sendFrame(opcode: Int, payload: ByteArray) {
            synchronized(writeLock) {
                val needed = payload.size + 14
                val buf = if (needed <= txBuf.size) {
                    txBuf
                } else {
                    val grown = ByteArray(needed)
                    if (needed <= SHRINK_TX_BUF_THRESHOLD) txBuf = grown
                    grown
                }
                val total = encodeMaskedFrame(opcode, payload, rng.nextInt(), buf)
                out.write(buf, 0, total)
                out.flush()
            }
        }

        val verName = try {
            context.packageManager.getPackageInfo(context.packageName, 0).versionName ?: "0.5.0-hybrid"
        } catch (_: Exception) { "0.5.0-hybrid" }
        val hello = JSONObject()
            .put("type", "hello")
            .put("device_id", devId)
            .put("model", BrowserSessionController.deviceModelLabel())
            .put("manufacturer", android.os.Build.MANUFACTURER ?: "")
            .put("android", BrowserSessionController.androidVersionLabel())
            .put("version", verName)
        sendFrame(0x1, hello.toString().toByteArray(Charsets.UTF_8))

        // Active Ping + Pong Deadline Watchdog thread
        val pingRunning = AtomicBoolean(true)
        worker.execute {
            while (pingRunning.get() && connected.get()) {
                try {
                    Thread.sleep(PING_INTERVAL_MS)
                    if (!pingRunning.get() || !connected.get()) break
                    val silentMs = System.currentTimeMillis() - lastRxMs.get()
                    if (silentMs > ZOMBIE_DEADLINE_MS) {
                        lastError = "Pong deadline exceeded (${silentMs}ms)"
                        try { sock.close() } catch (_: Exception) {}
                        break
                    }
                    sendFrame(0x9, "hb".toByteArray(Charsets.US_ASCII))
                } catch (_: Throwable) {
                    try { sock.close() } catch (_: Throwable) {}
                    break
                }
            }
        }

        try {
            while (running.get() && connected.get()) {
                val b0 = inp.read()
                if (b0 == -1) break
                val b1 = inp.read()
                if (b1 == -1) break
                lastRxMs.set(System.currentTimeMillis())

                val opcode = b0 and 0x0F
                val masked = (b1 and 0x80) != 0
                var len = (b1 and 0x7F).toLong()
                if (len == 126L) {
                    len = ((inp.read() and 0xFF) shl 8 or (inp.read() and 0xFF)).toLong()
                } else if (len == 127L) {
                    len = 0L
                    for (i in 0 until 8) len = (len shl 8) or (inp.read().toLong() and 0xFF)
                }
                if (len > 4 * 1024 * 1024) throw IllegalStateException("Frame too large: $len")
                val maskKey = if (masked) ByteArray(4).also { readExact(inp, it) } else null
                val data = ByteArray(len.toInt())
                readExact(inp, data)
                if (maskKey != null) {
                    unmaskInPlace(data, maskKey)
                }

                when (opcode) {
                    0x8 -> break // Close
                    0x9 -> sendFrame(0xA, data) // Pong
                    0xA -> lastRxMs.set(System.currentTimeMillis()) // Pong received!
                    0x1 -> {
                        val txt = String(data, Charsets.UTF_8)
                        worker.execute {
                            try {
                                val req = JSONObject(txt)
                                val reqId = req.optString("req_id", "")
                                val resp = commandHandler(req)
                                if (reqId.isNotEmpty()) resp.put("req_id", reqId)
                                resp.put("type", "response")
                                sendFrame(0x1, resp.toString().toByteArray(Charsets.UTF_8))
                            } catch (e: Throwable) {
                                val err = JSONObject()
                                    .put("type", "response")
                                    .put("ok", false)
                                    .put("error", e.message ?: e.javaClass.simpleName)
                                try { sendFrame(0x1, err.toString().toByteArray(Charsets.UTF_8)) } catch (_: Throwable) {}
                            }
                        }
                    }
                }
            }
        } finally {
            pingRunning.set(false)
        }
    }

    private fun readHttpLine(inp: BufferedInputStream): String? {
        val sb = StringBuilder()
        while (true) {
            val b = inp.read()
            if (b == -1) return if (sb.isEmpty()) null else sb.toString()
            if (b == '\n'.code) break
            if (b != '\r'.code) sb.append(b.toChar())
        }
        return sb.toString()
    }

    private fun readExact(inp: BufferedInputStream, buf: ByteArray) {
        var off = 0
        while (off < buf.size) {
            val n = inp.read(buf, off, buf.size - off)
            if (n <= 0) throw IllegalStateException("Unexpected EOF reading WS payload")
            off += n
        }
    }
}
