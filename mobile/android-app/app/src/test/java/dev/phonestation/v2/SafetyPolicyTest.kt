package dev.phonestation.v2

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test

class SafetyPolicyTest {

    @Test
    fun denylistBlocksInstalledFinancialAndAuthApps() {
        assertTrue(SafetyPolicy.isDenylistedPackage("com.b3g.cih.online"))
        assertTrue(SafetyPolicy.isDenylistedPackage("com.b3g.cih.wepay"))
        assertTrue(SafetyPolicy.isDenylistedPackage("com.google.android.apps.walletnfcrel"))
        assertTrue(SafetyPolicy.isDenylistedPackage("com.google.android.apps.authenticator2"))
        assertTrue(SafetyPolicy.isDenylistedPackage("ma.attijari.bank.mobile"))
        assertFalse(SafetyPolicy.isDenylistedPackage("com.glovo"))
        assertFalse(SafetyPolicy.isDenylistedPackage("com.android.chrome"))
    }

    @Test
    fun redactionMasksPasswordsLuhnCardsAndOtps() {
        val pwd = SafetyPolicy.redact("MySuperSecret!23", isPassword = true)
        assertEquals("[REDACTED_PWD]", pwd.text)
        assertEquals(1, pwd.count)

        // Synthetic Luhn-valid test number (4111...)
        val card = SafetyPolicy.redact("Card: 4111 1111 1111 1111 exp 12/29", isPassword = false)
        assertFalse(card.text.contains("4111"))
        assertTrue(card.text.contains("[REDACTED_CARD]"))

        val otp = SafetyPolicy.redact("Your verification code is 849201 valid 5m", isPassword = false)
        assertFalse(otp.text.contains("849201"))
        assertTrue(otp.text.contains("[REDACTED_OTP]"))
    }

    @Test
    fun blocksIndirectPromptInjectionCrossAppPivot() {
        val decision = SafetyPolicy.evaluateAction(
            activePackage = "com.android.chrome",
            targetPackage = "com.android.settings",
            action = "open_app",
            targetLabel = "Settings",
            targetResourceId = "",
            screenIsCheckout = false,
            taskAllowedPackages = setOf("com.android.chrome", "com.ryanair.cheapflights")
        )
        assertEquals(PolicyVerdict.DENY, decision.verdict)
        assertEquals("ERR_SCOPE_VIOLATION", decision.code)
    }

    @Test
    fun requiresBiometricForPayAndUnlabeledCheckoutCta() {
        val pay = SafetyPolicy.evaluateAction(
            activePackage = "com.glovo",
            targetPackage = null,
            action = "tap",
            targetLabel = "Confirm & Pay 145 DH",
            targetResourceId = "btn_checkout",
            screenIsCheckout = true,
            taskAllowedPackages = setOf("com.glovo")
        )
        assertEquals(PolicyVerdict.REQUIRE_BIOMETRIC, pay.verdict)

        val arabicPay = SafetyPolicy.evaluateAction(
            activePackage = "com.android.chrome",
            targetPackage = null,
            action = "tap",
            targetLabel = "تأكيد الدفع",
            targetResourceId = "",
            screenIsCheckout = false
        )
        assertEquals(PolicyVerdict.REQUIRE_BIOMETRIC, arabicPay.verdict)

        val unlabeledCheckout = SafetyPolicy.evaluateAction(
            activePackage = "com.glovo",
            targetPackage = null,
            action = "tap",
            targetLabel = "",
            targetResourceId = "",
            screenIsCheckout = true,
            taskAllowedPackages = setOf("com.glovo")
        )
        assertEquals(PolicyVerdict.REQUIRE_BIOMETRIC, unlabeledCheckout.verdict)
        assertEquals("CHECKOUT_UNLABELED_CTA_GATE", unlabeledCheckout.code)
    }

    @Test
    fun detectsOncfAndCmiCheckoutWording() {
        assertTrue(SafetyPolicy.isCheckoutScreen("Total amount to pay 50 DH · Payment methods · Credit cards"))
        assertTrue(SafetyPolicy.isCheckoutScreen("Montant à payer 120 MAD via CMI"))
        assertFalse(SafetyPolicy.isCheckoutScreen("CASA VOYAGEURS -> RABAT VILLE · 06:40"))
    }

    @Test
    fun volumePercentMappingClampsCleanly() {
        assertEquals(0, VolumeController.percentToIndex(0, 0, 15))
        assertEquals(15, VolumeController.percentToIndex(100, 0, 15))
        assertEquals(15, VolumeController.percentToIndex(150, 0, 15))
        assertEquals(8, VolumeController.percentToIndex(50, 0, 15))
        assertEquals(100, VolumeController.indexToPercent(15, 0, 15))
        assertEquals(0, VolumeController.indexToPercent(0, 0, 15))
    }

    @Test
    fun otaUpdaterPinsExactGatewayHostAndHttps() {
        val gw = "wss://your-node.tailnet.ts.net/phone-station/ws/device"
        assertTrue(OtaUpdater.isAllowedOtaUrl("https://your-node.tailnet.ts.net/phone-station/ota/latest.apk", gw))
        assertFalse(OtaUpdater.isAllowedOtaUrl("http://your-node.tailnet.ts.net/phone-station/ota/latest.apk", gw))
        assertFalse(OtaUpdater.isAllowedOtaUrl("https://evil.example.com/app.apk", gw))
        assertTrue(OtaUpdater.isAllowedOtaUrl("http://127.0.0.1:19829/ota/latest.apk", "ws://127.0.0.1:19829/ws/device"))
    }

    @Test
    fun smartTargetResolverPrefersInnermostClickableMatch() {
        val r = android.graphics.Rect(0, 0, 100, 50)
        val elements = listOf(
            CapturedElement("e1", "button", "CASA VOYAGEURS", "outer", r, clickable = true, editable = false, scrollable = false, focused = false, password = false, unlabeledClickable = false),
            CapturedElement("e2", "button", "CASA VOYAGEURS", "inner_btn", r, clickable = true, editable = false, scrollable = false, focused = false, password = false, unlabeledClickable = false),
            CapturedElement("e3", "input", "Search YouTube", "search_edit_text", r, clickable = true, editable = true, scrollable = false, focused = false, password = false, unlabeledClickable = false)
        )
        assertEquals("e2", StationAccessibilityService.matchElement(elements, "text:casa voyageurs")?.ref)
        assertEquals("e3", StationAccessibilityService.matchElement(elements, "id:search_edit_text")?.ref)
        assertEquals("e1", StationAccessibilityService.matchElement(elements, "@e1")?.ref)
    }
}
