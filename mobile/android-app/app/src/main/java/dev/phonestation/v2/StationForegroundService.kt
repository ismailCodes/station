package dev.phonestation.v2

import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.app.Service
import android.content.Context
import android.content.Intent
import android.content.pm.ServiceInfo
import android.net.ConnectivityManager
import android.net.Network
import android.os.Build
import android.os.Handler
import android.os.IBinder
import android.os.Looper
import android.os.PowerManager

/**
 * Self-healing sticky ForegroundService:
 * - Registers ConnectivityManager.NetworkCallback for instant WiFi<->4G WSS reconnect
 * - Runs a 60s internal watchdog checking WSS zombie state
 * - Self-restarts onTaskRemoved() if swiped from Samsung One UI Recents
 */
class StationForegroundService : Service() {

    companion object {
        const val ACTION_KILL_SWITCH = "dev.phonestation.v2.ACTION_KILL_SWITCH"
        const val ACTION_CONFIGURE_WSS = "dev.phonestation.v2.ACTION_CONFIGURE_WSS"
        private const val CHANNEL_ID = "phone_station_engine"
        private const val NOTIF_ID = 19827
        @Volatile
        var activeWsClient: GatewayWsClient? = null
            private set
    }

    private var server: LocalHttpServer? = null
    private var wsClient: GatewayWsClient? = null
    private var wakeLock: PowerManager.WakeLock? = null
    private var networkCallback: ConnectivityManager.NetworkCallback? = null
    private val watchdogHandler = Handler(Looper.getMainLooper())
    private val watchdogTask = object : Runnable {
        override fun run() {
            try { server?.ensureRunning() } catch (_: Throwable) {}
            try { wsClient?.checkHealthAndHeal() } catch (_: Throwable) {}
            watchdogHandler.postDelayed(this, 60_000L)
        }
    }

    override fun onCreate() {
        super.onCreate()
        createChannel()
        val notif = buildNotification()
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.UPSIDE_DOWN_CAKE) {
            startForeground(NOTIF_ID, notif, ServiceInfo.FOREGROUND_SERVICE_TYPE_SPECIAL_USE)
        } else {
            startForeground(NOTIF_ID, notif)
        }

        lateinit var localServer: LocalHttpServer
        val client = GatewayWsClient(applicationContext) { req -> localServer.dispatchRpc(req) }
        localServer = LocalHttpServer(applicationContext, client, 19827)
        wsClient = client
        activeWsClient = client
        server = localServer
        localServer.start()
        client.startFromSavedConfig()

        registerNetworkWatcher(client)
        try {
            val pm = getSystemService(POWER_SERVICE) as? PowerManager
            wakeLock = pm?.newWakeLock(PowerManager.PARTIAL_WAKE_LOCK, "dev.phonestation.v2::StationCore")?.apply {
                setReferenceCounted(false)
                acquire()
            }
        } catch (_: Throwable) {}
        watchdogHandler.postDelayed(watchdogTask, 60_000L)
    }

    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
        try { server?.ensureRunning() } catch (_: Throwable) {}
        when (intent?.action) {
            ACTION_KILL_SWITCH -> StationAccessibilityService.instance.get()?.abortAll()
            ACTION_CONFIGURE_WSS -> {
                val url = intent.getStringExtra("gateway_url") ?: ""
                val tok = intent.getStringExtra("device_token") ?: ""
                if (url.isNotEmpty() && tok.isNotEmpty()) {
                    wsClient?.configureAndStart(url, tok)
                }
            }
        }
        return START_STICKY
    }

    override fun onTaskRemoved(rootIntent: Intent?) {
        // Keep engine alive even if user swipes the app card away in One UI Recents
        try {
            startForegroundService(Intent(applicationContext, StationForegroundService::class.java))
        } catch (_: Exception) {}
        super.onTaskRemoved(rootIntent)
    }

    override fun onDestroy() {
        watchdogHandler.removeCallbacks(watchdogTask)
        unregisterNetworkWatcher()
        try { wakeLock?.takeIf { it.isHeld }?.release() } catch (_: Throwable) {}
        wakeLock = null
        wsClient?.stop()
        activeWsClient = null
        server?.stop()
        super.onDestroy()
    }

    override fun onBind(intent: Intent?): IBinder? = null

    private fun registerNetworkWatcher(client: GatewayWsClient) {
        try {
            val cm = getSystemService(Context.CONNECTIVITY_SERVICE) as? ConnectivityManager ?: return
            val cb = object : ConnectivityManager.NetworkCallback() {
                override fun onAvailable(network: Network) {
                    client.onNetworkAvailable()
                }
            }
            cm.registerDefaultNetworkCallback(cb)
            networkCallback = cb
        } catch (_: Exception) {}
    }

    private fun unregisterNetworkWatcher() {
        try {
            val cb = networkCallback ?: return
            val cm = getSystemService(Context.CONNECTIVITY_SERVICE) as? ConnectivityManager ?: return
            cm.unregisterNetworkCallback(cb)
            networkCallback = null
        } catch (_: Exception) {}
    }

    private fun createChannel() {
        val nm = getSystemService(NotificationManager::class.java)
        val ch = NotificationChannel(
            CHANNEL_ID,
            "Phone Station Engine",
            NotificationManager.IMPORTANCE_LOW
        ).apply {
            description = "Keeps Phone Station v2 engine & self-healing WSS tunnel alive on One UI"
        }
        nm.createNotificationChannel(ch)
    }

    private fun buildNotification(): Notification {
        val stopIntent = Intent(this, StationForegroundService::class.java).apply {
            action = ACTION_KILL_SWITCH
        }
        val stopPi = PendingIntent.getService(
            this,
            1,
            stopIntent,
            PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_IMMUTABLE
        )

        return Notification.Builder(this, CHANNEL_ID)
            .setContentTitle("Phone Station v2 · Self-Healing")
            .setContentText("24/7 Accessibility + WSS Watchdog active")
            .setSmallIcon(android.R.drawable.ic_menu_compass)
            .setOngoing(true)
            .addAction(
                Notification.Action.Builder(null, "STOP ALL", stopPi).build()
            )
            .build()
    }
}
