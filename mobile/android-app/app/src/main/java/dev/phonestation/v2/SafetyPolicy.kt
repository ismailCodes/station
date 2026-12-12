package dev.phonestation.v2

import java.util.Locale

enum class PolicyVerdict {
    ALLOW,
    REQUIRE_BIOMETRIC,
    DENY
}

data class PolicyDecision(
    val verdict: PolicyVerdict,
    val code: String,
    val reason: String
)

data class RedactionResult(
    val text: String,
    val count: Int
)

/**
 * Pure-function, out-of-LLM security & containment policy engine.
 * Grounded in real packages & One UI 5.1 overlays measured on Galaxy S20 FE (Android 13).
 */
object SafetyPolicy {

    /** Always-on OS overlays excluded from snapshots (caught live in Spike 0B). */
    val IGNORED_OVERLAY_PACKAGES: Set<String> = setOf(
        "com.samsung.android.app.cocktailbarservice", // Samsung Edge panels (@e1/@e2 noise)
        "dev.phonestation.v2"
    )

    /** Transient OS dialogs allowed even inside a strictly package-scoped task (caught live on Glovo). */
    val ALLOWED_TRANSIENT_DIALOG_PACKAGES: Set<String> = setOf(
        "com.google.android.permissioncontroller",
        "com.android.permissioncontroller",
        "com.google.android.gms", // Location Accuracy dialog
        "com.android.systemui"
    )

    val HARD_DENYLIST_PACKAGES: Set<String> = setOf(
        "com.b3g.cih.online",                      // Banking app
        "com.b3g.cih.wepay",                       // Mobile wallet / payments
        "com.google.android.apps.walletnfcrel",    // Google Wallet
        "com.google.android.apps.authenticator2",  // Google Authenticator
        "com.samsung.android.spay",
        "com.samsung.android.authfw",
        "com.samsung.android.samsungpass",
        "com.android.vending.billing",
        "com.paypal.android.p2pmobile"
    )

    private val DENYLIST_PKG_REGEX = Regex(
        "(?i)(bank|wepay|wallet|authenticator|1password|bitwarden|keepass|lastpass|knox\\.container|samsungpass|attijari|bmce|wafacash|baridbank)"
    )

    private val IRREVERSIBLE_REGEX = Regex(
        "(?i)\\b(pay|pay now|payer|checkout|place order|confirm booking|confirm & pay|book now|buy now|purchase|complete order|transfer|send money|virement|acheter|commander|delete account|erase|factory reset)\\b|تأكيد الدفع|دفع|شراء|تحويل"
    )

    private val CHECKOUT_SCREEN_REGEX = Regex(
        "(?i)\\b(cvv|cvc|card number|3d.?secure|netcetera|billing address|payment methods?|total amount to pay|amount to pay|total to pay|credit cards?|apple pay|google pay|expiry date|montant à payer|carte bancaire|cmi)\\b"
    )

    private val CARD_CANDIDATE_REGEX = Regex("(?<!\\d)(?:\\d[ -]?){13,19}(?!\\d)")
    private val OTP_CONTEXT_REGEX = Regex("(?i)(otp|code|verification|2fa|pin|passcode|رمز|كود)[^\\d]{0,20}(\\d{4,8})")

    fun isIgnoredOverlay(packageName: String?): Boolean {
        if (packageName.isNullOrBlank()) return false
        return packageName.trim().lowercase(Locale.US) in IGNORED_OVERLAY_PACKAGES
    }

    fun isDenylistedPackage(packageName: String?): Boolean {
        if (packageName.isNullOrBlank()) return false
        val pkg = packageName.trim().lowercase(Locale.US)
        if (pkg in HARD_DENYLIST_PACKAGES) return true
        return DENYLIST_PKG_REGEX.containsMatchIn(pkg)
    }

    fun isLuhnValid(digits: String): Boolean {
        if (digits.length !in 13..19 || !digits.all { it.isDigit() }) return false
        var sum = 0
        var doubleDigit = false
        for (i in digits.length - 1 downTo 0) {
            var d = digits[i] - '0'
            if (doubleDigit) {
                d *= 2
                if (d > 9) d -= 9
            }
            sum += d
            doubleDigit = !doubleDigit
        }
        return sum % 10 == 0
    }

    fun redact(raw: String?, isPassword: Boolean): RedactionResult {
        if (raw.isNullOrEmpty()) return RedactionResult("", 0)
        if (isPassword) return RedactionResult("[REDACTED_PWD]", 1)

        // Turbo fast-path: skip regex engines entirely on ~95% of UI labels with <4 digits
        var digitCount = 0
        for (i in 0 until raw.length) {
            val ch = raw[i]
            if (ch in '0'..'9') {
                digitCount++
                if (digitCount >= 13) break
            }
        }
        if (digitCount < 4) return RedactionResult(raw, 0)

        var out = raw
        var count = 0

        if (digitCount >= 13) {
            out = CARD_CANDIDATE_REGEX.replace(out) { m ->
                val digits = m.value.filter { it.isDigit() }
                if (isLuhnValid(digits)) {
                    count += 1
                    "[REDACTED_CARD]"
                } else {
                    m.value
                }
            }
        }

        out = OTP_CONTEXT_REGEX.replace(out) { m ->
            count += 1
            m.value.replace(m.groupValues[2], "[REDACTED_OTP]")
        }

        return RedactionResult(out, count)
    }

    fun isCheckoutScreen(snapshotText: String): Boolean =
        CHECKOUT_SCREEN_REGEX.containsMatchIn(snapshotText)

    fun evaluateAction(
        activePackage: String?,
        targetPackage: String?,
        action: String,
        targetLabel: String,
        targetResourceId: String,
        screenIsCheckout: Boolean,
        taskAllowedPackages: Set<String> = emptySet()
    ): PolicyDecision {
        val pkgToCheck = targetPackage?.takeIf { it.isNotBlank() } ?: activePackage
        if (isDenylistedPackage(pkgToCheck)) {
            return PolicyDecision(
                PolicyVerdict.DENY,
                "ERR_DENYLISTED_PACKAGE",
                "Package '$pkgToCheck' is on the hard-coded financial/auth denylist."
            )
        }

        if (taskAllowedPackages.isNotEmpty() && !pkgToCheck.isNullOrBlank()) {
            val allowed = pkgToCheck in taskAllowedPackages ||
                pkgToCheck in ALLOWED_TRANSIENT_DIALOG_PACKAGES
            if (!allowed) {
                return PolicyDecision(
                    PolicyVerdict.DENY,
                    "ERR_SCOPE_VIOLATION",
                    "Package '$pkgToCheck' is outside capability-scoped task allowlist $taskAllowedPackages."
                )
            }
        }

        val act = action.lowercase(Locale.US)
        if (act in setOf("tap", "click", "press", "enter", "long_press", "long_tap", "long_click")) {
            val combined = "$targetLabel $targetResourceId"
            if (IRREVERSIBLE_REGEX.containsMatchIn(combined)) {
                return PolicyDecision(
                    PolicyVerdict.REQUIRE_BIOMETRIC,
                    "IRREVERSIBLE_ACTION_GATE",
                    "Target '$targetLabel' matches irreversible payment/submission guard."
                )
            }
            if (screenIsCheckout && targetLabel.isBlank()) {
                return PolicyDecision(
                    PolicyVerdict.REQUIRE_BIOMETRIC,
                    "CHECKOUT_UNLABELED_CTA_GATE",
                    "Unlabeled button tap on a detected checkout/payment screen requires biometric confirmation."
                )
            }
        }

        return PolicyDecision(PolicyVerdict.ALLOW, "OK", "Allowed")
    }
}
