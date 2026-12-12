package dev.phonestation.v2

import android.graphics.Rect
import org.junit.Assert.assertArrayEquals
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test
import java.util.concurrent.atomic.AtomicInteger

class SuperHybridTest {

    private fun mkRect(l: Int, t: Int, r: Int, b: Int): Rect = Rect().apply {
        left = l; top = t; right = r; bottom = b
    }

    @Test
    fun compactGrammarCutsBytesAndPreservesAmbiguityDisambiguators() {
        val els = listOf(
            CapturedElement("e1", "button", "Play Adele - Someone Like You Official Music Video HD 4K Remastered Extended", "play_btn", mkRect(0, 0, 200, 80), true, false, false, false, false, false),
            CapturedElement("e2", "button", "Select", "opt_1", mkRect(0, 100, 200, 180), true, false, false, false, false, false),
            CapturedElement("e3", "button", "Select", "opt_2", mkRect(0, 200, 200, 280), true, false, false, false, false, false),
            CapturedElement("e4", "input", "Search", "search_box", mkRect(0, 300, 400, 360), true, true, false, true, false, false),
            CapturedElement("e5", "text", "Casablanca Voyageurs to Rabat Ville 50 DH", "", mkRect(0, 400, 400, 450), false, false, false, false, false, false)
        )
        val legacy = TreeCompressor.formatSnapshotText("com.example.app", 120, els, 4, 0, compact = false)
        val compact = TreeCompressor.formatSnapshotText("com.example.app", 120, els, 4, 0, compact = true)

        assertTrue("Compact (${compact.length}B) should be significantly smaller than legacy (${legacy.length}B)", compact.length < legacy.length * 0.70)
        // Unique button e1 omits noisy coordinates
        assertTrue(compact.contains("@e1 b "))
        assertFalse(compact.lines().first { it.startsWith("@e1 ") }.contains("(100,40)"))
        // Colliding "Select" buttons e2 & e3 keep #id and (x,y) disambiguators
        assertTrue(compact.contains("@e2 b \"Select\" #opt_1 (100,140)"))
        assertTrue(compact.contains("@e3 b \"Select\" #opt_2 (100,240)"))
        // Editable focused input keeps #id, [edit], [foc]
        assertTrue(compact.contains("@e4 i \"Search\" #search_box [edit] [foc]"))
    }

    @Test
    fun generationNodeCacheDefersRetirementUntilActiveBorrowCompletes() {
        val retiredCount = AtomicInteger(0)
        val cache = GenerationNodeCache<String> { retiredCount.incrementAndGet() }
        cache.replace(mapOf("e1" to "node_v1"))

        val hit = cache.borrow("e1") { borrowed ->
            assertEquals("node_v1", borrowed)
            // Replace generation mid-borrow: must NOT retire node_v1 yet!
            cache.replace(mapOf("e1" to "node_v2"))
            assertEquals(0, retiredCount.get())
            "ok"
        }
        assertEquals("ok", hit)
        // Now that borrow exited, node_v1 must have been cleanly retired once
        assertEquals(1, retiredCount.get())
    }

    @Test
    fun wsZeroCopyFrameCodecRoundTripsAllPayloadLengths() {
        val sizes = intArrayOf(0, 1, 3, 13, 125, 126, 1025, 70000)
        val maskInt = 0x5A3C91E7
        for (sz in sizes) {
            val payload = ByteArray(sz) { ((it * 31) and 0xFF).toByte() }
            val dst = ByteArray(sz + 14)
            val total = GatewayWsClient.encodeMaskedFrame(0x1, payload, maskInt, dst)
            val hdrLen = when {
                sz <= 125 -> 2
                sz <= 65535 -> 4
                else -> 10
            }
            assertEquals(hdrLen + 4 + sz, total)
            val maskKey = dst.copyOfRange(hdrLen, hdrLen + 4)
            val decoded = dst.copyOfRange(hdrLen + 4, total)
            GatewayWsClient.unmaskInPlace(decoded, maskKey)
            assertArrayEquals("Round-trip failed for size=$sz", payload, decoded)
        }
    }

    @Test
    fun deepLinkSecurityBlocksUssdAndAdaptiveSettleProtectsBrowsers() {
        assertTrue(DeepLinkRouter.isSafeDialNumber("+212 6 12-34-56-78"))
        assertTrue(DeepLinkRouter.isSafeDialNumber("0661000000"))
        assertFalse(DeepLinkRouter.isSafeDialNumber("*#06#"))
        assertFalse(DeepLinkRouter.isSafeDialNumber("*123#"))
        assertFalse(DeepLinkRouter.isSafeDialNumber("12"))

        assertTrue(DeepLinkRouter.isBrowserPackage("com.android.chrome"))
        assertFalse(DeepLinkRouter.isBrowserPackage("com.google.android.youtube"))

        val (typeMax, typeSettle) = StationAccessibilityService.settleProfileFor("type")
        assertEquals(200L, typeMax)
        assertEquals(55L, typeSettle)

        val (chromeMax, chromeSettle) = StationAccessibilityService.settleProfileFor("open_preset", "com.android.chrome")
        assertTrue("Browser settle must not clamp prematurely", chromeMax >= 900L && chromeSettle >= 120L)
    }
}
