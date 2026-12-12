package dev.phonestation.v2

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNotEquals
import org.junit.Assert.assertNotNull
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test
import java.io.File
import java.nio.file.Files

class StationV3EngineTest {

    @Test
    fun loopbackHeaderGuardBlocksDnsRebindingAndCrossOrigin() {
        assertNull(BrowserSessionController.validateLoopbackHeaders("127.0.0.1:19827", null, null))
        assertNull(BrowserSessionController.validateLoopbackHeaders("localhost:19827", null, "none"))
        assertNotNull(BrowserSessionController.validateLoopbackHeaders("evil.attacker.test:19827", null, null))
        assertNotNull(BrowserSessionController.validateLoopbackHeaders("127.0.0.1:19827", "https://evil.com", null))
        assertNotNull(BrowserSessionController.validateLoopbackHeaders("127.0.0.1:19827", null, "cross-site"))
    }

    @Test
    fun epochCheckFailsClosedOnStaleEpoch() {
        assertFalse(BrowserSessionController.isEpochStale(null, 5L))
        assertFalse(BrowserSessionController.isEpochStale(5L, 5L))
        assertTrue(BrowserSessionController.isEpochStale(4L, 5L))
        assertNull(BrowserSessionController.checkEpoch(5L, 5L))
    }

    @Test
    fun pauseAndResumeTrackMediaBrowserMutexState() {
        BrowserSessionController.setPausedState(true, "ffmpeg_9x16")
        assertTrue(BrowserSessionController.isPaused())
        BrowserSessionController.setPausedState(false, "")
        assertFalse(BrowserSessionController.isPaused())
    }

    @Test
    fun deviceIdFormatsCleanlyAndDiffersPerHardware() {
        val s20 = BrowserSessionController.formatDeviceId("SM-G781B", "rfcr708jm5a9999")
        val redmi = BrowserSessionController.formatDeviceId("23106RN0DA / Redmi 13C", "ab12cd34ef56")
        assertEquals("SM-G781B-RFCR708JM5", s20)
        assertEquals("23106RN0DA-Redmi-13C-AB12CD34EF", redmi)
        assertNotEquals(s20, redmi)
        val fallback = BrowserSessionController.formatDeviceId(" ", null, "deadbeef1234")
        assertEquals("Android-DEADBEEF12", fallback)
    }

    @Test
    fun dynamicSysfsScanFindsAlternativePowerSupplyNodes() {
        val root = Files.createTempDirectory("ps_sysfs_test").toFile()
        try {
            val bms = File(root, "bms").apply { mkdirs() }
            File(bms, "temp").writeText("364\n")
            File(bms, "capacity").writeText("84\n")
            assertEquals(36.4, BrowserSessionController.scanSysfsBatteryTempC(root.absolutePath)!!, 0.01)
            assertEquals(84, BrowserSessionController.scanSysfsBatteryPct(root.absolutePath))

            // Millidegree node fallback
            File(bms, "temp").writeText("38250\n")
            assertEquals(38.3, BrowserSessionController.scanSysfsBatteryTempC(root.absolutePath)!!, 0.01)
        } finally {
            root.deleteRecursively()
        }
    }

    @Test
    fun stationFileProviderEnforcesBoundedLruCap() {
        StationFileProvider.clearRegistryForTest()
        val tmpDir = Files.createTempDirectory("sfp_test").toFile()
        try {
            val firstFile = File(tmpDir, "file_0.mp4").apply { writeText("0") }
            val firstSeg = StationFileProvider.registerFileSegment(firstFile)
            for (i in 1..70) {
                val f = File(tmpDir, "file_$i.mp4").apply { writeText("$i") }
                StationFileProvider.registerFileSegment(f)
            }
            assertEquals(StationFileProvider.MAX_REGISTERED_FILES, StationFileProvider.registrySize())
            assertNull("Oldest entry beyond 64 must be evicted", StationFileProvider.resolveSegment(firstSeg))
        } finally {
            StationFileProvider.clearRegistryForTest()
            tmpDir.deleteRecursively()
        }
    }

    @Test
    fun extractDownloadFilenameHandlesDispositionUrlAndFallback() {
        assertEquals(
            "flow_render_42.mp4",
            GeckoBrowserEngine.extractDownloadFilename(
                "attachment; filename=\"flow_render_42.mp4\"",
                "https://storage.googleapis.com/x/y",
                "video/mp4"
            )
        )
        assertEquals(
            "my_clip.mp4",
            GeckoBrowserEngine.extractDownloadFilename(
                "attachment; filename*=UTF-8''my%20clip.mp4",
                "https://example.com/dl",
                "video/mp4"
            )
        )
        assertEquals(
            "scene_01.mp4",
            GeckoBrowserEngine.extractDownloadFilename(
                null,
                "https://cdn.example.com/media/scene_01?token=abc",
                "video/mp4"
            )
        )
        assertEquals(
            "flow_download_12345.mp4",
            GeckoBrowserEngine.extractDownloadFilename(null, "https://example.com/download", "video/mp4", 12345L)
        )
    }

    @Test
    fun stageUploadFileForGeckoCopiesPreservingFilenameAndCleansStale() {
        val root = Files.createTempDirectory("gecko_stage_test").toFile()
        try {
            val srcDir = File(root, "download").apply { mkdirs() }
            val cacheDir = File(root, "cache").apply { mkdirs() }
            val uploadsDir = File(cacheDir, "gecko_uploads").apply { mkdirs() }
            val stale = File(uploadsDir, "old_reel.mp4").apply {
                writeText("stale")
                setLastModified(System.currentTimeMillis() - 60 * 60_000L)
            }
            val src = File(srcDir, "sample_reel_01.mp4").apply {
                writeBytes("fake-mp4-bytes-12345".toByteArray())
            }
            val staged = GeckoBrowserEngine.stageUploadFileForGecko(src, cacheDir, maxAgeMs = 30 * 60_000L)
            assertEquals("sample_reel_01.mp4", staged.name)
            assertTrue(staged.exists())
            assertEquals(src.length(), staged.length())
            assertEquals(uploadsDir.canonicalFile, staged.parentFile?.canonicalFile)
            assertFalse("Stale staged file must be pruned", stale.exists())
        } finally {
            root.deleteRecursively()
        }
    }
}
