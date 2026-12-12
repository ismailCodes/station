package dev.phonestation.v2

import android.app.Activity
import android.app.AlertDialog
import android.graphics.Color
import android.os.Bundle
import android.view.Gravity
import android.view.KeyEvent
import android.view.View
import android.view.inputmethod.EditorInfo
import android.widget.Button
import android.widget.EditText
import android.widget.FrameLayout
import android.widget.LinearLayout
import android.widget.TextView
import android.widget.Toast
import org.json.JSONObject
import org.mozilla.geckoview.GeckoView

/**
 * Station v3 Standalone Mobile Browser Activity (1-Handed Pocket Browser + OLED Fleet Dock Mode).
 * Powered directly by embedded Mozilla GeckoView 162 (`GeckoBrowserEngine`).
 */
class PocketBrowserActivity : Activity() {

    private lateinit var geckoView: GeckoView
    private lateinit var urlBar: EditText
    private lateinit var tabCountBtn: Button
    private lateinit var oledOverlay: LinearLayout
    private lateinit var oledStats: TextView
    private var oledDockMode = false

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        GeckoBrowserEngine.ensureInitialized(this)

        val root = LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            setBackgroundColor(Color.parseColor("#07090E"))
        }

        val viewportStack = FrameLayout(this).apply {
            layoutParams = LinearLayout.LayoutParams(
                LinearLayout.LayoutParams.MATCH_PARENT,
                0,
                1f
            )
        }

        geckoView = GeckoView(this).apply {
            layoutParams = FrameLayout.LayoutParams(
                FrameLayout.LayoutParams.MATCH_PARENT,
                FrameLayout.LayoutParams.MATCH_PARENT
            )
        }

        // OLED-safe pixel-dark Fleet Dock HUD overlay (toggled from ⚡ sheet)
        oledStats = TextView(this).apply {
            setTextColor(Color.parseColor("#38BDF8"))
            textSize = 14f
            gravity = Gravity.CENTER
            setPadding(36, 36, 36, 36)
        }
        oledOverlay = LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            gravity = Gravity.CENTER
            setBackgroundColor(Color.parseColor("#07090E"))
            visibility = View.GONE
            layoutParams = FrameLayout.LayoutParams(
                FrameLayout.LayoutParams.MATCH_PARENT,
                FrameLayout.LayoutParams.MATCH_PARENT
            )
            addView(oledStats)
            addView(Button(this@PocketBrowserActivity).apply {
                text = "Exit Fleet OLED Dock"
                setOnClickListener { toggleOledDock(false) }
            })
        }

        viewportStack.addView(geckoView)
        viewportStack.addView(oledOverlay)

        // 1-Handed Bottom Navigation & Omnibar Dock
        val bottomDock = LinearLayout(this).apply {
            orientation = LinearLayout.HORIZONTAL
            gravity = Gravity.CENTER_VERTICAL
            setPadding(16, 12, 16, 18)
            setBackgroundColor(Color.parseColor("#0F172A"))
        }

        val btnBack = Button(this).apply {
            text = "◀"
            textSize = 13f
            setOnClickListener { GeckoBrowserEngine.activeTab()?.session?.goBack() }
        }
        val btnReload = Button(this).apply {
            text = "↻"
            textSize = 14f
            setOnClickListener { GeckoBrowserEngine.activeTab()?.session?.reload() }
        }
        urlBar = EditText(this).apply {
            hint = "URL or search..."
            setTextColor(Color.WHITE)
            setHintTextColor(Color.parseColor("#94A3B8"))
            setSingleLine(true)
            textSize = 13f
            imeOptions = EditorInfo.IME_ACTION_GO
            layoutParams = LinearLayout.LayoutParams(0, LinearLayout.LayoutParams.WRAP_CONTENT, 1f)
            setOnEditorActionListener { _, actionId, event ->
                if (actionId == EditorInfo.IME_ACTION_GO ||
                    (event != null && event.keyCode == KeyEvent.KEYCODE_ENTER && event.action == KeyEvent.ACTION_DOWN)
                ) {
                    val u = text.toString().trim()
                    if (u.isNotEmpty()) GeckoBrowserEngine.navigate(this@PocketBrowserActivity, u)
                    true
                } else false
            }
        }
        tabCountBtn = Button(this).apply {
            text = "1"
            textSize = 12f
            setOnClickListener { showTabSwitcher() }
        }
        val btnStation = Button(this).apply {
            text = "⚡"
            textSize = 14f
            setOnClickListener { showStationActionSheet() }
        }

        val compact = LinearLayout.LayoutParams(110, LinearLayout.LayoutParams.WRAP_CONTENT)
        bottomDock.addView(btnBack, compact)
        bottomDock.addView(btnReload, compact)
        bottomDock.addView(urlBar)
        bottomDock.addView(tabCountBtn, compact)
        bottomDock.addView(btnStation, compact)

        root.addView(viewportStack)
        root.addView(bottomDock)
        setContentView(root)

        val initialUrl = intent?.getStringExtra("url")?.trim().orEmpty()
        if (initialUrl.isNotEmpty()) {
            GeckoBrowserEngine.navigate(this, initialUrl)
        }
        GeckoBrowserEngine.onUiStateChanged = { runOnUiThread { bindActiveSession() } }
    }

    override fun onResume() {
        super.onResume()
        GeckoBrowserEngine.onUiAttached()
        bindActiveSession()
    }

    override fun onPause() {
        super.onPause()
        geckoView.releaseSession()
        GeckoBrowserEngine.onUiDetached()
    }

    override fun onDestroy() {
        GeckoBrowserEngine.onUiStateChanged = null
        super.onDestroy()
    }

    private fun bindActiveSession() {
        val active = GeckoBrowserEngine.activeTab() ?: return
        if (geckoView.session !== active.session) {
            geckoView.setSession(active.session)
        }
        if (!urlBar.hasFocus()) {
            urlBar.setText(active.url)
        }
        val list = GeckoBrowserEngine.listTabsJson()
        tabCountBtn.text = "${list.optInt("count", 1)}"
        if (oledDockMode) refreshOledStats()
    }

    private fun showTabSwitcher() {
        val tabsArr = GeckoBrowserEngine.listTabsJson().optJSONArray("tabs") ?: return
        val labels = mutableListOf("+ New Tab")
        val ids = mutableListOf("__NEW__")
        for (i in 0 until tabsArr.length()) {
            val t = tabsArr.getJSONObject(i)
            val prefix = if (t.optBoolean("active")) "● " else ""
            labels.add("$prefix${t.optString("title").take(28)} — ${t.optString("url").take(34)}")
            ids.add(t.optString("tab_id"))
        }
        AlertDialog.Builder(this)
            .setTitle("Station Pocket Tabs (${tabsArr.length()})")
            .setItems(labels.toTypedArray()) { _, which ->
                val id = ids[which]
                if (id == "__NEW__") {
                    GeckoBrowserEngine.openTab(this, "https://duckduckgo.com", makeActive = true)
                } else {
                    GeckoBrowserEngine.switchTab(id)
                }
                bindActiveSession()
            }
            .show()
    }

    private fun showStationActionSheet() {
        val actions = arrayOf(
            "Capture @eN DOM Snapshot",
            "Open Current URL in Chrome Custom Tab (High-Trust OAuth)",
            if (oledDockMode) "Exit Fleet OLED Dock Mode" else "Enter Fleet OLED Dock Mode (#07090E)",
            "Back to Station Control"
        )
        AlertDialog.Builder(this)
            .setTitle("Station v3 Pocket Actions")
            .setItems(actions) { _, which ->
                when (which) {
                    0 -> Thread {
                        val res = GeckoBrowserEngine.sendExtensionCommand(
                            this,
                            JSONObject().put("cmd", "snapshot").put("diff_only", false)
                        )
                        runOnUiThread {
                            val cnt = res.optInt("element_count", 0)
                            val msg = if (res.optBoolean("ok")) "Captured $cnt @eN refs (epoch ${res.optLong("epoch")})" else res.optString("error", "Failed")
                            Toast.makeText(this, msg, Toast.LENGTH_SHORT).show()
                        }
                    }.start()
                    1 -> {
                        val u = GeckoBrowserEngine.activeTab()?.url ?: ""
                        val (_, r) = BrowserSessionController.launchOAuthCustomTab(this, u)
                        Toast.makeText(this, if (r.optBoolean("ok")) "Opened High-Trust Custom Tab" else r.optString("error"), Toast.LENGTH_SHORT).show()
                    }
                    2 -> toggleOledDock(!oledDockMode)
                    3 -> finish()
                }
            }
            .show()
    }

    private fun toggleOledDock(enable: Boolean) {
        oledDockMode = enable
        oledOverlay.visibility = if (enable) View.VISIBLE else View.GONE
        if (enable) refreshOledStats()
    }

    private fun refreshOledStats() {
        val avail = BrowserSessionController.readMemAvailableMb()
        val temp = BrowserSessionController.readBatteryTempC()
        val paused = BrowserSessionController.isPaused()
        oledStats.text = buildString {
            appendLine("STATION FLEET NODE · OLED DOCK")
            appendLine("Engine: GeckoView 162 (arm64-v8a)")
            appendLine("Epoch: ${GeckoBrowserEngine.currentEpoch()} · Paused: $paused")
            appendLine("MemAvailable: ${avail} MB · Battery: ${temp ?: "?"} °C")
            appendLine("Active URL: ${GeckoBrowserEngine.activeTab()?.url?.take(46) ?: "-"}")
        }
    }
}
