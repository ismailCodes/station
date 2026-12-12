package dev.phonestation.v2

import android.content.BroadcastReceiver
import android.content.Context
import android.content.Intent

/**
 * Automatically resurrects StationForegroundService (and outbound WSS tunnel)
 * after device reboot, quickboot, or APK update — zero manual tap required.
 */
class BootReceiver : BroadcastReceiver() {
    override fun onReceive(context: Context, intent: Intent?) {
        val action = intent?.action ?: return
        if (action == Intent.ACTION_BOOT_COMPLETED ||
            action == Intent.ACTION_MY_PACKAGE_REPLACED ||
            action == "android.intent.action.QUICKBOOT_POWERON" ||
            action == "com.htc.intent.action.QUICKBOOT_POWERON"
        ) {
            try {
                context.startForegroundService(Intent(context, StationForegroundService::class.java))
            } catch (_: Exception) {
                // AccessibilityService.onServiceConnected() also acts as backup launcher
            }
        }
    }
}
