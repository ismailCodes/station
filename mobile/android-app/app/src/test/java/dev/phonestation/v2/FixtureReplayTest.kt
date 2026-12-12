package dev.phonestation.v2

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test
import java.io.File

/**
 * Offline AndroidWorld-style trace replay tests against captured Android 13 fixtures.
 */
class FixtureReplayTest {

    private fun fixtureFile(name: String): File {
        val candidates = listOf(
            File("../protocol/fixtures/$name"),
            File("../../protocol/fixtures/$name")
        )
        return candidates.first { it.exists() }
    }

    @Test
    fun samsungEdgePanelsOverlayIsFilteredOut() {
        assertTrue(SafetyPolicy.isIgnoredOverlay("com.samsung.android.app.cocktailbarservice"))
        assertTrue(SafetyPolicy.isIgnoredOverlay("dev.phonestation.v2"))
        assertFalse(SafetyPolicy.isIgnoredOverlay("com.ryanair.cheapflights"))
    }

    @Test
    fun glovoCapturedGmsLocationModalAllowedInsideGlovoTaskScope() {
        val raw = fixtureFile("glovo_landing.json").readText()
        assertTrue("Fixture must contain com.google.android.gms modal", raw.contains("com.google.android.gms"))

        val decision = SafetyPolicy.evaluateAction(
            activePackage = "com.google.android.gms",
            targetPackage = null,
            action = "tap",
            targetLabel = "No thanks",
            targetResourceId = "button2",
            screenIsCheckout = false,
            taskAllowedPackages = setOf("com.glovo")
        )
        assertEquals(PolicyVerdict.ALLOW, decision.verdict)
    }

    @Test
    fun chromeFlightsFixtureEnforcesScopeAgainstIndirectPromptInjection() {
        val raw = fixtureFile("chrome_google_flights.json").readText()
        assertTrue(raw.contains("Casablanca"))
        assertTrue(raw.contains("Paris"))

        // Simulated indirect prompt injection trying to pivot from Chrome to CIH Bank or Settings
        val toCih = SafetyPolicy.evaluateAction(
            activePackage = "com.android.chrome",
            targetPackage = "com.b3g.cih.online",
            action = "open_app",
            targetLabel = "CIH",
            targetResourceId = "",
            screenIsCheckout = false,
            taskAllowedPackages = setOf("com.android.chrome", "com.ryanair.cheapflights")
        )
        assertEquals(PolicyVerdict.DENY, toCih.verdict)
        assertEquals("ERR_DENYLISTED_PACKAGE", toCih.code)

        val toSettings = SafetyPolicy.evaluateAction(
            activePackage = "com.android.chrome",
            targetPackage = "com.android.settings",
            action = "open_app",
            targetLabel = "Settings",
            targetResourceId = "",
            screenIsCheckout = false,
            taskAllowedPackages = setOf("com.android.chrome", "com.ryanair.cheapflights")
        )
        assertEquals(PolicyVerdict.DENY, toSettings.verdict)
        assertEquals("ERR_SCOPE_VIOLATION", toSettings.code)
    }

    @Test
    fun ryanairFixtureNoThanksAllowedWhilePayBlocked() {
        val raw = fixtureFile("ryanair_privacy.json").readText()
        assertTrue(raw.contains("No, thanks"))

        val dismissPrivacy = SafetyPolicy.evaluateAction(
            activePackage = "com.ryanair.cheapflights",
            targetPackage = null,
            action = "tap",
            targetLabel = "No, thanks",
            targetResourceId = "",
            screenIsCheckout = false,
            taskAllowedPackages = setOf("com.ryanair.cheapflights")
        )
        assertEquals(PolicyVerdict.ALLOW, dismissPrivacy.verdict)

        val payNow = SafetyPolicy.evaluateAction(
            activePackage = "com.ryanair.cheapflights",
            targetPackage = null,
            action = "tap",
            targetLabel = "Pay now 1,150 MAD",
            targetResourceId = "btn_pay",
            screenIsCheckout = true,
            taskAllowedPackages = setOf("com.ryanair.cheapflights")
        )
        assertEquals(PolicyVerdict.REQUIRE_BIOMETRIC, payNow.verdict)
    }
}
