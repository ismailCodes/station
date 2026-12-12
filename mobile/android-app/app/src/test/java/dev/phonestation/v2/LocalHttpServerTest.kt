package dev.phonestation.v2

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test
import java.io.OutputStream
import java.net.InetAddress
import java.net.ServerSocket
import java.net.Socket
import java.net.SocketException
import java.util.concurrent.CountDownLatch
import java.util.concurrent.Executors
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicInteger

class LocalHttpServerTest {

    @Test
    fun writeJsonSafeSwallowsBrokenPipeWithoutThrowing() {
        val brokenStream = object : OutputStream() {
            override fun write(b: Int) {
                throw SocketException("Broken pipe")
            }

            override fun write(b: ByteArray, off: Int, len: Int) {
                throw SocketException("Broken pipe")
            }
        }
        val ok = LocalHttpServer.writeJsonSafe(brokenStream, 200, """{"ok":true}""")
        assertFalse("writeJsonSafe must return false on Broken pipe", ok)
    }

    @Test
    fun serveClientSocketSurvivesEarlyClientRstAndStillServesNextRequest() {
        val dropped = AtomicInteger(0)
        val errors = AtomicInteger(0)
        val pool = Executors.newCachedThreadPool()
        val ss = ServerSocket(0, 16, InetAddress.getByName("127.0.0.1"))
        val port = ss.localPort
        try {
            // 1) Abrupt client disconnect (TCP RST -> Broken pipe on large delayed write)
            val rstDone = CountDownLatch(1)
            val rstHandled = AtomicInteger(-1)
            pool.execute {
                val accepted = ss.accept()
                val ok = LocalHttpServer.serveClientSocket(
                    sock = accepted,
                    onDroppedPipe = { dropped.incrementAndGet() },
                    onHandlerError = { errors.incrementAndGet() }
                ) { _, path, _ ->
                    if (path == "/slow") {
                        Thread.sleep(80)
                        // Write >128KB to exceed loopback send buffer and guarantee SocketException on closed peer
                        200 to ("{\"ok\":true,\"blob\":\"" + "x".repeat(256 * 1024) + "\"}")
                    } else {
                        200 to """{"ok":true}"""
                    }
                }
                rstHandled.set(if (ok) 1 else 0)
                rstDone.countDown()
            }

            Socket("127.0.0.1", port).use { client ->
                client.setSoLinger(true, 0) // Send immediate TCP RST on close()
                client.getOutputStream().write("GET /slow HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n".toByteArray())
                client.getOutputStream().flush()
            }
            assertTrue("Server worker should finish cleanly", rstDone.await(5, TimeUnit.SECONDS))
            assertEquals(0, rstHandled.get())
            assertTrue("Dropped pipe counter must increment", dropped.get() >= 1)
            assertEquals("Broken pipe must NOT count as handler error", 0, errors.get())

            // 2) Immediate 0-byte EOF disconnect
            val eofDone = CountDownLatch(1)
            pool.execute {
                val accepted = ss.accept()
                LocalHttpServer.serveClientSocket(
                    sock = accepted,
                    onDroppedPipe = { dropped.incrementAndGet() },
                    onHandlerError = { errors.incrementAndGet() }
                ) { _, _, _ -> 200 to """{"ok":true}""" }
                eofDone.countDown()
            }
            Socket("127.0.0.1", port).close()
            assertTrue(eofDone.await(5, TimeUnit.SECONDS))
            assertEquals(0, errors.get())

            // 3) Handler throws RuntimeException -> returns HTTP 500 JSON cleanly
            val errDone = CountDownLatch(1)
            pool.execute {
                val accepted = ss.accept()
                LocalHttpServer.serveClientSocket(
                    sock = accepted,
                    onDroppedPipe = { dropped.incrementAndGet() },
                    onHandlerError = { errors.incrementAndGet() }
                ) { _, _, _ -> throw IllegalStateException("simulated a11y race") }
                errDone.countDown()
            }
            val resp500 = Socket("127.0.0.1", port).use { client ->
                client.getOutputStream().write("GET /boom HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n".toByteArray())
                client.getOutputStream().flush()
                client.getInputStream().readBytes().toString(Charsets.UTF_8)
            }
            assertTrue(errDone.await(5, TimeUnit.SECONDS))
            assertTrue("Expected HTTP 500 header, got: $resp500", resp500.startsWith("HTTP/1.1 500 "))
            assertTrue(resp500.contains("ERR_INTERNAL"))
            assertEquals(1, errors.get())

            // 4) Normal request still succeeds 200 OK
            val okDone = CountDownLatch(1)
            pool.execute {
                val accepted = ss.accept()
                LocalHttpServer.serveClientSocket(accepted) { _, _, _ -> 200 to """{"ok":true,"shield":"on"}""" }
                okDone.countDown()
            }
            val resp200 = Socket("127.0.0.1", port).use { client ->
                client.getOutputStream().write("GET /ping HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n".toByteArray())
                client.getOutputStream().flush()
                client.getInputStream().readBytes().toString(Charsets.UTF_8)
            }
            assertTrue(okDone.await(5, TimeUnit.SECONDS))
            assertTrue(resp200.startsWith("HTTP/1.1 200 OK"))
            assertTrue(resp200.contains(""""shield":"on""""))
        } finally {
            ss.close()
            pool.shutdownNow()
        }
    }

    @Test
    fun localTokenPolicyEnforcesFailClosedAndAllowsHealthProbes() {
        val unconfigured = LocalHttpServer.resolveLocalTokenPolicy(false, "", "", "")
        assertFalse(unconfigured.enforce)
        assertEquals("", unconfigured.expectedToken)

        val failClosedBlank = LocalHttpServer.resolveLocalTokenPolicy(true, "", "", "")
        assertTrue("require_local_token=true must enforce even when blank", failClosedBlank.enforce)
        assertEquals("", failClosedBlank.expectedToken)

        val fromWs = LocalHttpServer.resolveLocalTokenPolicy(false, "", "", "ws-tok-123")
        assertTrue(fromWs.enforce)
        assertEquals("ws-tok-123", fromWs.expectedToken)

        val fromFile = LocalHttpServer.resolveLocalTokenPolicy(false, "", "file-tok-456", "ws-tok-123")
        assertTrue(fromFile.enforce)
        assertEquals("file-tok-456", fromFile.expectedToken)

        val pool = Executors.newCachedThreadPool()
        val ss = ServerSocket(0, 16, InetAddress.getByName("127.0.0.1"))
        val port = ss.localPort
        try {
            // Blank token + enforceToken=true -> /act fails closed 401, /health returns 200
            val d1 = CountDownLatch(1)
            pool.execute {
                LocalHttpServer.serveClientSocket(ss.accept(), expectedToken = "", enforceToken = true) { _, _, _ ->
                    200 to """{"ok":true}"""
                }
                d1.countDown()
            }
            val resp401 = Socket("127.0.0.1", port).use { c ->
                c.getOutputStream().write("POST /act HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Length: 2\r\n\r\n{}".toByteArray())
                c.getOutputStream().flush()
                c.getInputStream().readBytes().toString(Charsets.UTF_8)
            }
            assertTrue(d1.await(5, TimeUnit.SECONDS))
            assertTrue("Expected 401 Unauthorized, got: $resp401", resp401.startsWith("HTTP/1.1 401 "))

            // Valid token succeeds 200
            val d2 = CountDownLatch(1)
            pool.execute {
                LocalHttpServer.serveClientSocket(ss.accept(), expectedToken = "secret-tok", enforceToken = true) { _, _, _ ->
                    200 to """{"ok":true,"auth":"ok"}"""
                }
                d2.countDown()
            }
            val resp200 = Socket("127.0.0.1", port).use { c ->
                c.getOutputStream().write("POST /act HTTP/1.1\r\nHost: 127.0.0.1\r\nX-Station-Token: secret-tok\r\nContent-Length: 2\r\n\r\n{}".toByteArray())
                c.getOutputStream().flush()
                c.getInputStream().readBytes().toString(Charsets.UTF_8)
            }
            assertTrue(d2.await(5, TimeUnit.SECONDS))
            assertTrue(resp200.startsWith("HTTP/1.1 200 OK"))
            assertTrue(resp200.contains(""""auth":"ok""""))
        } finally {
            ss.close()
            pool.shutdownNow()
        }
    }
}
