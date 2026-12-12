package dev.phonestation.v2

import android.app.Activity
import android.content.Context
import android.content.Intent
import android.hardware.biometrics.BiometricManager
import android.hardware.biometrics.BiometricPrompt
import android.os.Build
import android.os.Bundle
import android.os.CancellationSignal
import java.util.concurrent.CompletableFuture
import java.util.concurrent.ConcurrentHashMap
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicLong

/**
 * Native Android BiometricPrompt confirmation gate for irreversible actions
 * (Pay / Confirm booking / Transfer / Delete / Unlabeled checkout CTA).
 * Uses platform API 29+ BiometricPrompt directly (zero AndroidX library bloat).
 */
class BiometricGateActivity : Activity() {

    companion object {
        private val seq = AtomicLong(1L)
        private val pending = ConcurrentHashMap<Long, CompletableFuture<Boolean>>()
        private const val EXTRA_REQ_ID = "req_id"
        private const val EXTRA_TITLE = "title"
        private const val EXTRA_SUBTITLE = "subtitle"
        private const val EXTRA_DESC = "desc"

        fun requestApproval(
            context: Context,
            appPkg: String,
            targetLabel: String,
            reason: String,
            timeoutSec: Long = 45L
        ): Boolean {
            val id = seq.getAndIncrement()
            val future = CompletableFuture<Boolean>()
            pending[id] = future

            val intent = Intent(context, BiometricGateActivity::class.java).apply {
                addFlags(Intent.FLAG_ACTIVITY_NEW_TASK or Intent.FLAG_ACTIVITY_EXCLUDE_FROM_RECENTS)
                putExtra(EXTRA_REQ_ID, id)
                putExtra(EXTRA_TITLE, "Phone Station · Confirm Action")
                putExtra(EXTRA_SUBTITLE, "App: $appPkg")
                putExtra(EXTRA_DESC, "Target: \"$targetLabel\"\n$reason\nAuthenticate to proceed or Cancel to block.")
            }
            context.startActivity(intent)

            return try {
                future.get(timeoutSec, TimeUnit.SECONDS)
            } catch (_: Exception) {
                false
            } finally {
                pending.remove(id)
            }
        }
    }

    private var reqId: Long = -1L

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        reqId = intent.getLongExtra(EXTRA_REQ_ID, -1L)
        val title = intent.getStringExtra(EXTRA_TITLE) ?: "Confirm Irreversible Action"
        val subtitle = intent.getStringExtra(EXTRA_SUBTITLE) ?: ""
        val desc = intent.getStringExtra(EXTRA_DESC) ?: ""

        val builder = BiometricPrompt.Builder(this)
            .setTitle(title)
            .setSubtitle(subtitle)
            .setDescription(desc)

        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
            builder.setAllowedAuthenticators(
                BiometricManager.Authenticators.BIOMETRIC_STRONG or
                    BiometricManager.Authenticators.DEVICE_CREDENTIAL
            )
        } else {
            @Suppress("DEPRECATION")
            builder.setDeviceCredentialAllowed(true)
        }

        val prompt = builder.build()
        val cancel = CancellationSignal()
        prompt.authenticate(
            cancel,
            mainExecutor,
            object : BiometricPrompt.AuthenticationCallback() {
                override fun onAuthenticationSucceeded(result: BiometricPrompt.AuthenticationResult?) {
                    finishWith(true)
                }

                override fun onAuthenticationError(errorCode: Int, errString: CharSequence?) {
                    finishWith(false)
                }

                override fun onAuthenticationFailed() {
                    // Wait for user retry or cancel
                }
            }
        )
    }

    override fun onDestroy() {
        pending.remove(reqId)?.complete(false)
        super.onDestroy()
    }

    private fun finishWith(approved: Boolean) {
        pending.remove(reqId)?.complete(approved)
        finish()
    }
}
