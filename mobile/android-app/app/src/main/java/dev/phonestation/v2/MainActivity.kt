package dev.phonestation.v2

import android.app.Activity
import android.content.Intent
import android.graphics.Color
import android.net.Uri
import android.os.Bundle
import android.os.Debug
import android.provider.Settings
import android.text.InputType
import android.widget.Button
import android.widget.EditText
import android.widget.LinearLayout
import android.widget.ScrollView
import android.widget.TextView

class MainActivity : Activity() {

    private lateinit var statusView: TextView
    private lateinit var urlInput: EditText
    private lateinit var tokenInput: EditText

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)

        startForegroundService(Intent(this, StationForegroundService::class.java))

        val prefs = getSharedPreferences("phone_station_cfg", MODE_PRIVATE)

        val root = LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            setPadding(48, 72, 48, 48)
            setBackgroundColor(Color.parseColor("#0B1020"))
        }

        val title = TextView(this).apply {
            text = "Phone Station v3 (GeckoView Browser + Fleet OS)"
            textSize = 20f
            setTextColor(Color.WHITE)
        }
        statusView = TextView(this).apply {
            textSize = 14f
            setTextColor(Color.parseColor("#94A3B8"))
            setPadding(0, 20, 0, 28)
        }

        val cfgLabel = TextView(this).apply {
            text = "Gateway WSS URL & Device Token (Zero-USB Reconfig):"
            textSize = 13f
            setTextColor(Color.parseColor("#38BDF8"))
            setPadding(0, 12, 0, 8)
        }
        urlInput = EditText(this).apply {
            hint = GatewayWsClient.DEFAULT_PERMANENT_WSS
            setText(prefs.getString("gateway_url", GatewayWsClient.DEFAULT_PERMANENT_WSS))
            setTextColor(Color.WHITE)
            setHintTextColor(Color.GRAY)
            textSize = 13f
        }
        tokenInput = EditText(this).apply {
            hint = "Device token (psd_...)"
            setText(prefs.getString("device_token", ""))
            inputType = InputType.TYPE_CLASS_TEXT or InputType.TYPE_TEXT_VARIATION_PASSWORD
            setTextColor(Color.WHITE)
            setHintTextColor(Color.GRAY)
            textSize = 13f
        }

        val btnBrowser = Button(this).apply {
            text = "Launch Station Pocket Browser (GeckoView)"
            setOnClickListener {
                startActivity(Intent(this@MainActivity, PocketBrowserActivity::class.java))
            }
        }
        val btnSave = Button(this).apply {
            text = "Save & Instant Reconnect"
            setOnClickListener {
                val u = urlInput.text.toString().trim()
                val t = tokenInput.text.toString().trim()
                if (u.isNotEmpty() && t.isNotEmpty()) {
                    StationForegroundService.activeWsClient?.configureAndStart(u, t)
                }
                refreshStatus()
            }
        }
        val btnA11y = Button(this).apply {
            text = "Open Accessibility Settings"
            setOnClickListener { startActivity(Intent(Settings.ACTION_ACCESSIBILITY_SETTINGS)) }
        }
        val btnBattery = Button(this).apply {
            text = "Request Unrestricted Battery"
            setOnClickListener {
                startActivity(
                    Intent(
                        Settings.ACTION_REQUEST_IGNORE_BATTERY_OPTIMIZATIONS,
                        Uri.parse("package:$packageName")
                    )
                )
            }
        }
        val btnStop = Button(this).apply {
            text = "KILL SWITCH (STOP ALL)"
            setOnClickListener {
                StationAccessibilityService.instance.get()?.abortAll()
                refreshStatus()
            }
        }

        root.addView(title)
        root.addView(statusView)
        root.addView(cfgLabel)
        root.addView(urlInput)
        root.addView(tokenInput)
        root.addView(btnBrowser)
        root.addView(btnSave)
        root.addView(btnA11y)
        root.addView(btnBattery)
        root.addView(btnStop)

        val scroll = ScrollView(this).apply {
            setBackgroundColor(Color.parseColor("#0B1020"))
            addView(root)
        }
        setContentView(scroll)
    }

    override fun onResume() {
        super.onResume()
        refreshStatus()
    }

    private fun refreshStatus() {
        val svc = StationAccessibilityService.instance.get()
        val ws = StationForegroundService.activeWsClient
        val mem = Debug.MemoryInfo()
        Debug.getMemoryInfo(mem)
        val pssMb = Math.round((mem.totalPss / 1024.0) * 10.0) / 10.0
        statusView.text = buildString {
            appendLine("Accessibility Bound: ${svc != null}")
            appendLine("Remote WSS Gateway: ${if (ws?.isConnected() == true) "CONNECTED" else "RECONNECTING..."}")
            appendLine("Auto-Reconnects: ${ws?.totalReconnects() ?: 0}")
            if (!ws?.lastError.isNullOrEmpty()) appendLine("Last WS Note: ${ws?.lastError}")
            appendLine("Current PSS RAM: $pssMb MB (budget <= 60 MB)")
            appendLine("Self-Healing: BootReceiver + NetworkCallback + 15s Pong Watchdog")
        }
    }
}
