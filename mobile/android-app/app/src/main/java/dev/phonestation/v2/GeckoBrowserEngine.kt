package dev.phonestation.v2

import android.content.Context
import android.graphics.SurfaceTexture
import android.net.Uri
import android.os.Environment
import android.os.Handler
import android.os.Looper
import android.os.SystemClock
import android.util.Log
import android.view.MotionEvent
import android.view.Surface
import org.json.JSONArray
import org.json.JSONObject
import org.mozilla.geckoview.GeckoDisplay
import org.mozilla.geckoview.GeckoResult
import org.mozilla.geckoview.GeckoRuntime
import org.mozilla.geckoview.GeckoRuntimeSettings
import org.mozilla.geckoview.GeckoSession
import org.mozilla.geckoview.GeckoSessionSettings
import org.mozilla.geckoview.WebExtension
import org.mozilla.geckoview.WebRequestError
import org.mozilla.geckoview.WebResponse
import java.io.File
import java.io.FileOutputStream
import java.net.URI
import java.net.URLDecoder
import java.util.concurrent.CompletableFuture
import java.util.concurrent.ConcurrentHashMap
import java.util.concurrent.ConcurrentLinkedDeque
import java.util.concurrent.Executors
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicInteger
import java.util.concurrent.atomic.AtomicLong
import java.util.concurrent.atomic.AtomicReference

/**
 * Station v3 Embedded GeckoView Browser Engine inside `dev.phonestation.v2`.
 * - Zero C++ build (Mozilla GeckoView 140 ESR arm64-v8a Maven AAR).
 * - Built-in Station WebExtension (`assets/station-ext/`) speaking native messaging (`station_v3`)
 *   for zero-mutation WeakMap `@eN` DOM snapshots & incremental diffs.
 * - `PromptDelegate.onFilePrompt`: silent zero-picker file uploads from `/sdcard/Pictures/StationRef`
 *   or queued local paths (eliminates Android DocumentsUI file picker popups!).
 * - `ContentDelegate.onExternalResponse`: atomic `.part` -> `.mp4` downloads straight to `/sdcard/Download/`.
 * - `ContentDelegate.onCrash` / `onKill` + `ProgressDelegate.onPageStop` + `NavigationDelegate.onLoadError`:
 *   self-healing tab recovery without zombie sessions.
 * - Offscreen `SurfaceTexture` `GeckoDisplay`: keeps DOM/JS alive while screen is off inside
 *   `StationForegroundService` (`FOREGROUND_SERVICE_TYPE_SPECIAL_USE`), and immediately suspends
 *   all sessions when `MediaBrowserMutex` calls `POST /browser/pause`.
 */
object GeckoBrowserEngine {

    private const val TAG = "StationGecko"
    private const val EXT_ID = "station@phonestation.dev"
    private const val EXT_LOCATION = "resource://android/assets/station-ext/"
    private const val NATIVE_APP = "station_v3"
    private const val UPLOAD_FALLBACK_TAB = "*"
    private const val MAX_RECENT_DOWNLOADS = 25

    data class TabRecord(
        val id: String,
        val session: GeckoSession,
        @Volatile var url: String = "about:blank",
        @Volatile var title: String = "New Tab",
        @Volatile var canGoBack: Boolean = false,
        @Volatile var canGoForward: Boolean = false,
        @Volatile var contentPort: WebExtension.Port? = null,
        @Volatile var contextId: String? = null,
        @Volatile var lastLoadOk: Boolean = true,
        @Volatile var lastLoadError: String = "",
        @Volatile var lastPageStopMs: Long = 0L,
        @Volatile var crashCount: Int = 0,
    )

    private data class SavedTabSpec(
        val url: String,
        val contextId: String?,
        val active: Boolean,
    )

    private val mainHandler: Handler by lazy { Handler(Looper.getMainLooper()) }
    private val downloadExec = Executors.newCachedThreadPool()
    @Volatile
    private var runtime: GeckoRuntime? = null
    @Volatile
    private var initialized = false
    @Volatile
    private var builtInExtension: WebExtension? = null
    @Volatile
    private var extensionPort: WebExtension.Port? = null
    @Volatile
    private var extensionReadyLatch: CompletableFuture<WebExtension.Port> = CompletableFuture()
    @Volatile
    private var offscreenDisplay: GeckoDisplay? = null
    @Volatile
    private var offscreenDisplaySession: GeckoSession? = null
    @Volatile
    private var offscreenSurface: Surface? = null
    @Volatile
    private var offscreenTexture: SurfaceTexture? = null
    @Volatile
    private var uiAttached = false

    private val tabs = ConcurrentHashMap<String, TabRecord>()
    private val activeTabId = AtomicReference<String>("")
    private val tabSeq = AtomicInteger(0)
    private val browserEpoch = AtomicLong(1L)
    private val reqSeq = AtomicLong(1L)
    private val crashRecoveries = AtomicLong(0L)
    private val filePromptCount = AtomicLong(0L)
    @Volatile
    var lastFilePromptAtMs: Long = 0L
        private set
    @Volatile
    var lastFilePromptOk: Boolean = false
        private set
    @Volatile
    var lastFilePromptError: String = ""
        private set
    @Volatile
    var lastFilePromptFiles: String = ""
        private set
    private val pendingRpc = ConcurrentHashMap<String, CompletableFuture<JSONObject>>()
    private val pendingUploadPathsByTab = ConcurrentHashMap<String, List<String>>()
    @Volatile
    private var savedTabsOnRuntimeShutdown: List<SavedTabSpec> = emptyList()

    @Volatile
    var lastDownloadPath: String = ""
        private set
    @Volatile
    var lastDownloadBytes: Long = 0L
        private set
    @Volatile
    var lastDownloadAtMs: Long = 0L
        private set
    @Volatile
    var lastDownloadError: String = ""
        private set
    private val recentDownloads = ConcurrentLinkedDeque<JSONObject>()

    @Volatile
    var onUiStateChanged: (() -> Unit)? = null

    fun currentEpoch(): Long = browserEpoch.get()
    fun isReady(): Boolean = initialized && runtime != null

    /** Pure-Kotlin filename extractor for Content-Disposition / URL / Content-Type (unit-testable). */
    internal fun extractDownloadFilename(
        contentDisposition: String?,
        url: String?,
        contentType: String?,
        nowMs: Long = System.currentTimeMillis()
    ): String {
        var rawName: String? = null
        val cd = contentDisposition?.trim().orEmpty()
        if (cd.isNotEmpty()) {
            val extStar = Regex("filename\\*\\s*=\\s*(?:UTF-8''|utf-8'')?\"?([^;\"\\r\\n]+)\"?", RegexOption.IGNORE_CASE)
                .find(cd)?.groupValues?.getOrNull(1)
            val plain = Regex("filename\\s*=\\s*\"([^\"]+)\"|filename\\s*=\\s*([^;\\r\\n]+)", RegexOption.IGNORE_CASE)
                .find(cd)?.let { m -> m.groupValues[1].ifEmpty { m.groupValues[2] } }
            val candidate = (extStar ?: plain)?.trim()?.trim('"')
            if (!candidate.isNullOrBlank()) {
                rawName = try {
                    URLDecoder.decode(candidate, "UTF-8")
                } catch (_: Throwable) {
                    candidate
                }
            }
        }
        if (rawName.isNullOrBlank() && !url.isNullOrBlank()) {
            val pathSeg = try {
                val p = URI(url).path ?: ""
                p.substringAfterLast('/')
            } catch (_: Throwable) {
                url.substringBefore('?').substringBefore('#').substringAfterLast('/')
            }
            val decoded = try {
                URLDecoder.decode(pathSeg, "UTF-8")
            } catch (_: Throwable) {
                pathSeg
            }.trim()
            if (decoded.isNotBlank() && decoded != "/" && !decoded.equals("download", ignoreCase = true)) {
                rawName = decoded
            }
        }
        var clean = (rawName ?: "")
            .substringAfterLast('/')
            .substringAfterLast('\\')
            .replace(Regex("[^a-zA-Z0-9._-]"), "_")
            .trimStart('.')
        if (clean.isBlank() || clean == "." || clean == "..") {
            clean = "flow_download_$nowMs.mp4"
        } else if (!clean.contains('.')) {
            val ct = contentType?.lowercase().orEmpty()
            val ext = when {
                ct.contains("video/mp4") || ct.contains("video/") -> ".mp4"
                ct.contains("video/webm") -> ".webm"
                ct.contains("image/png") -> ".png"
                ct.contains("image/jpeg") -> ".jpg"
                else -> ".mp4"
            }
            clean += ext
        }
        return clean
    }

    private fun recordDownload(entry: JSONObject) {
        recentDownloads.addFirst(entry)
        while (recentDownloads.size > MAX_RECENT_DOWNLOADS) {
            recentDownloads.pollLast()
        }
    }

    fun ensureInitialized(context: Context) {
        if (initialized) return
        val latch = CompletableFuture<Unit>()
        runOnMain {
            try {
                if (!initialized) {
                    val appCtx = context.applicationContext
                    val settings = GeckoRuntimeSettings.Builder()
                        .remoteDebuggingEnabled(false)
                        .consoleOutput(false)
                        .javaScriptEnabled(true)
                        .build()
                    val rt = GeckoRuntime.create(appCtx, settings)
                    // A-22: Auto-recover cleanly if Android/One UI terminates the Gecko runtime process
                    rt.delegate = GeckoRuntime.Delegate {
                        Log.w(TAG, "GeckoRuntime shut down — preserving tab URLs for lazy auto-recovery")
                        val curActive = activeTabId.get()
                        savedTabsOnRuntimeShutdown = tabs.values.map {
                            SavedTabSpec(url = it.url, contextId = it.contextId, active = it.id == curActive)
                        }
                        initialized = false
                        runtime = null
                        builtInExtension = null
                        extensionPort = null
                        extensionReadyLatch = CompletableFuture()
                        tabs.clear()
                    }
                    runtime = rt

                    // Install built-in Station v3 WebExtension for native @eN WeakMap snapshots
                    rt.webExtensionController
                        .ensureBuiltIn(EXT_LOCATION, EXT_ID)
                        .accept({ ext ->
                            if (ext != null) {
                                builtInExtension = ext
                                ext.setMessageDelegate(object : WebExtension.MessageDelegate {
                                    override fun onConnect(port: WebExtension.Port) {
                                        extensionPort = port
                                        extensionReadyLatch.complete(port)
                                        port.setDelegate(object : WebExtension.PortDelegate {
                                            override fun onPortMessage(message: Any, p: WebExtension.Port) {
                                                val obj = (message as? JSONObject) ?: return
                                                val rid = obj.optString("req_id", "")
                                                if (rid.isNotEmpty()) {
                                                    pendingRpc.remove(rid)?.complete(obj)
                                                }
                                            }
                                            override fun onDisconnect(p: WebExtension.Port) {
                                                if (extensionPort === p) {
                                                    extensionPort = null
                                                    extensionReadyLatch = CompletableFuture()
                                                }
                                            }
                                        })
                                        Log.i(TAG, "Built-in Station WebExtension connected")
                                    }
                                }, NATIVE_APP)
                                // Bind direct per-session content-script ports for any tabs already created
                                runOnMain {
                                    for (existing in tabs.values) {
                                        bindSessionMessageDelegateOnMain(existing)
                                    }
                                }
                            }
                        }, { err ->
                            Log.w(TAG, "Built-in WebExtension install warning: ${err?.message}")
                        })

                    initialized = true
                    if (tabs.isEmpty()) {
                        val toRestore = savedTabsOnRuntimeShutdown
                        savedTabsOnRuntimeShutdown = emptyList()
                        if (toRestore.isNotEmpty()) {
                            for (spec in toRestore) {
                                createTabOnMain(appCtx, spec.url, makeActive = spec.active, contextId = spec.contextId)
                            }
                        } else {
                            createTabOnMain(appCtx, "https://duckduckgo.com", makeActive = true)
                        }
                    }
                }
            } catch (t: Throwable) {
                Log.e(TAG, "GeckoRuntime init failed: ${t.message}", t)
            } finally {
                latch.complete(Unit)
            }
        }
        try { latch.get(10, TimeUnit.SECONDS) } catch (_: Exception) {}
    }

    private fun recoverCrashedSessionOnMain(rec: TabRecord, reason: String) {
        val total = crashRecoveries.incrementAndGet()
        rec.crashCount += 1
        rec.contentPort = null
        Log.w(TAG, "GeckoSession $reason (${rec.id}, tabCrash=${rec.crashCount}, totalRecoveries=$total); reopening ${rec.url}")
        runOnMain {
            try {
                val rt = runtime ?: return@runOnMain
                if (!tabs.containsKey(rec.id)) return@runOnMain
                if (!rec.session.isOpen) {
                    rec.session.open(rt)
                }
                bindSessionMessageDelegateOnMain(rec)
                rec.session.setActive(!BrowserSessionController.isPaused())
                if (rec.id == activeTabId.get() && !uiAttached) {
                    attachOffscreenDisplayOnMain(rec.session)
                }
                val lastUrl = rec.url.ifBlank { "about:blank" }
                if (lastUrl != "about:blank") {
                    rec.session.loadUri(lastUrl)
                }
                browserEpoch.incrementAndGet()
                onUiStateChanged?.invoke()
            } catch (t: Throwable) {
                Log.e(TAG, "Failed recovering session ${rec.id}: ${t.message}", t)
            }
        }
    }

    private fun createTabOnMain(
        context: Context,
        url: String,
        makeActive: Boolean,
        contextId: String? = null
    ): TabRecord {
        val rt = runtime ?: throw IllegalStateException("GeckoRuntime not initialized")
        val id = "tab-${tabSeq.incrementAndGet()}"
        val cleanContextId = contextId?.trim()?.takeIf { it.isNotEmpty() }
        // ONLY set contextId when explicitly passed & non-blank so default container preserves live Meta/Flow cookies!
        val session = if (cleanContextId != null) {
            GeckoSession(GeckoSessionSettings.Builder().contextId(cleanContextId).build())
        } else {
            GeckoSession()
        }
        val rec = TabRecord(id = id, session = session, url = url, contextId = cleanContextId)

        session.navigationDelegate = object : GeckoSession.NavigationDelegate {
            override fun onLocationChange(
                s: GeckoSession,
                newUrl: String?,
                perms: MutableList<GeckoSession.PermissionDelegate.ContentPermission>,
                hasUserGesture: Boolean
            ) {
                if (!newUrl.isNullOrBlank()) {
                    rec.url = newUrl
                    browserEpoch.incrementAndGet()
                    onUiStateChanged?.invoke()
                }
            }
            override fun onCanGoBack(s: GeckoSession, can: Boolean) {
                rec.canGoBack = can
                onUiStateChanged?.invoke()
            }
            override fun onCanGoForward(s: GeckoSession, can: Boolean) {
                rec.canGoForward = can
                onUiStateChanged?.invoke()
            }
            override fun onLoadError(
                s: GeckoSession,
                uri: String?,
                error: WebRequestError
            ): GeckoResult<String>? {
                rec.lastLoadOk = false
                rec.lastLoadError = "category=${error.category},code=${error.code},uri=${uri ?: ""}"
                onUiStateChanged?.invoke()
                return null
            }
        }

        session.progressDelegate = object : GeckoSession.ProgressDelegate {
            override fun onPageStop(s: GeckoSession, success: Boolean) {
                rec.lastPageStopMs = System.currentTimeMillis()
                rec.lastLoadOk = success
                if (success) {
                    rec.lastLoadError = ""
                }
                browserEpoch.incrementAndGet()
                onUiStateChanged?.invoke()
            }
        }

        session.contentDelegate = object : GeckoSession.ContentDelegate {
            override fun onTitleChange(s: GeckoSession, title: String?) {
                if (!title.isNullOrBlank()) {
                    rec.title = title
                    onUiStateChanged?.invoke()
                }
            }

            override fun onCrash(s: GeckoSession) {
                recoverCrashedSessionOnMain(rec, "onCrash")
            }

            override fun onKill(s: GeckoSession) {
                recoverCrashedSessionOnMain(rec, "onKill")
            }

            override fun onExternalResponse(s: GeckoSession, response: WebResponse) {
                val body = response.body
                if (body == null) {
                    val nowMs = System.currentTimeMillis()
                    lastDownloadAtMs = nowMs
                    lastDownloadError = "Empty external response body for ${response.uri}"
                    return
                }
                val cd = response.headers.entries.firstOrNull { it.key.equals("content-disposition", ignoreCase = true) }?.value
                val ct = response.headers.entries.firstOrNull { it.key.equals("content-type", ignoreCase = true) }?.value
                val filename = extractDownloadFilename(cd, response.uri, ct)
                val uriStr = response.uri ?: ""
                val statusCode = response.statusCode
                downloadExec.execute {
                    val startMs = System.currentTimeMillis()
                    val dlDir = try {
                        Environment.getExternalStoragePublicDirectory(Environment.DIRECTORY_DOWNLOADS)
                    } catch (_: Throwable) {
                        null
                    } ?: File("/sdcard/Download")
                    var partFile: File? = null
                    try {
                        if (!dlDir.exists()) dlDir.mkdirs()
                        val destFile = File(dlDir, filename)
                        partFile = File(dlDir, "$filename.part.$startMs")
                        var totalBytes = 0L
                        body.use { inp ->
                            FileOutputStream(partFile).use { out ->
                                val buf = ByteArray(64 * 1024)
                                while (true) {
                                    val n = inp.read(buf)
                                    if (n <= 0) break
                                    out.write(buf, 0, n)
                                    totalBytes += n
                                }
                                out.flush()
                                try { out.fd.sync() } catch (_: Throwable) {}
                            }
                        }
                        if (destFile.exists()) destFile.delete()
                        if (!partFile.renameTo(destFile)) {
                            partFile.copyTo(destFile, overwrite = true)
                            partFile.delete()
                        }
                        val nowMs = System.currentTimeMillis()
                        lastDownloadPath = destFile.absolutePath
                        lastDownloadBytes = totalBytes
                        lastDownloadAtMs = nowMs
                        lastDownloadError = ""
                        recordDownload(
                            JSONObject()
                                .put("ok", true)
                                .put("path", destFile.absolutePath)
                                .put("filename", destFile.name)
                                .put("bytes", totalBytes)
                                .put("url", uriStr)
                                .put("status_code", statusCode)
                                .put("content_type", ct ?: "")
                                .put("ts_ms", nowMs)
                                .put("duration_ms", nowMs - startMs)
                        )
                        Log.i(TAG, "External download saved atomically: ${destFile.absolutePath} ($totalBytes bytes)")
                    } catch (t: Throwable) {
                        try { partFile?.delete() } catch (_: Throwable) {}
                        val nowMs = System.currentTimeMillis()
                        val err = t.message ?: t.javaClass.simpleName
                        lastDownloadError = err
                        lastDownloadAtMs = nowMs
                        recordDownload(
                            JSONObject()
                                .put("ok", false)
                                .put("filename", filename)
                                .put("url", uriStr)
                                .put("status_code", statusCode)
                                .put("content_type", ct ?: "")
                                .put("error", err)
                                .put("ts_ms", nowMs)
                                .put("duration_ms", nowMs - startMs)
                        )
                        Log.w(TAG, "External download failed for $uriStr: $err", t)
                    }
                }
            }
        }

        // Zero-picker silent file upload delegate + auto-allow beforeunload (prevents Meta Reels Composer draft trap!)
        session.promptDelegate = object : GeckoSession.PromptDelegate {
            override fun onBeforeUnloadPrompt(
                s: GeckoSession,
                prompt: GeckoSession.PromptDelegate.BeforeUnloadPrompt
            ): GeckoResult<GeckoSession.PromptDelegate.PromptResponse> {
                Log.i(TAG, "onBeforeUnloadPrompt on ${rec.id}: auto-allowing navigation")
                return GeckoResult.fromValue(prompt.confirm(org.mozilla.geckoview.AllowOrDeny.ALLOW))
            }

            override fun onFilePrompt(
                s: GeckoSession,
                prompt: GeckoSession.PromptDelegate.FilePrompt
            ): GeckoResult<GeckoSession.PromptDelegate.PromptResponse> {
                val promptSeq = filePromptCount.get() + 1L
                lastFilePromptAtMs = System.currentTimeMillis()
                val queued = pendingUploadPathsByTab.remove(rec.id)
                    ?: pendingUploadPathsByTab.remove(UPLOAD_FALLBACK_TAB)
                    ?: emptyList()
                if (queued.isEmpty()) {
                    lastFilePromptOk = false
                    lastFilePromptError = "onFilePrompt #$promptSeq fired with empty queue"
                    lastFilePromptFiles = ""
                    filePromptCount.incrementAndGet()
                    Log.w(TAG, "onFilePrompt #$promptSeq on ${rec.id}: queue empty, dismissing")
                    return GeckoResult.fromValue(prompt.dismiss())
                }
                // GeckoView 140 FilePrompt.getFile() resolves `file://` directly via uri.getPath()
                // in-process (no Android Intent -> zero FileUriExposedException), whereas `content://`
                // depends on IntentUtils.resolveContentUri("_data") and fails with
                // NS_ERROR_FILE_UNRECOGNIZED_PATH if unresolved. Staging into app-private cacheDir
                // preserves the exact filename and guarantees direct POSIX read access without FUSE/Scoped Storage issues.
                val unreadable = mutableListOf<String>()
                val resolvedPaths = mutableListOf<String>()
                val uris = queued.mapNotNull { path ->
                    val f = File(path)
                    if (f.exists() && f.isFile && f.canRead()) {
                        val staged = stageUploadFileForGecko(f, context.cacheDir)
                        resolvedPaths.add(staged.absolutePath)
                        Uri.fromFile(staged)
                    } else {
                        unreadable.add("$path(exists=${f.exists()},canRead=${f.canRead()})")
                        null
                    }
                }.toTypedArray()
                if (uris.isEmpty()) {
                    lastFilePromptOk = false
                    lastFilePromptError = "Unreadable queued files: ${unreadable.joinToString(", ")}"
                    lastFilePromptFiles = ""
                    filePromptCount.incrementAndGet()
                    Log.w(TAG, "onFilePrompt #$promptSeq on ${rec.id}: $lastFilePromptError")
                    return GeckoResult.fromValue(prompt.dismiss())
                }
                lastFilePromptOk = true
                lastFilePromptError = ""
                lastFilePromptFiles = resolvedPaths.joinToString(",")
                // Publish count AFTER telemetry fields so nativeTapNormalized observes consistent state!
                filePromptCount.incrementAndGet()
                Log.i(TAG, "onFilePrompt #$promptSeq on ${rec.id}: confirming ${uris.size} file(s) via file:// -> $lastFilePromptFiles")
                return if (uris.size == 1) {
                    GeckoResult.fromValue(prompt.confirm(context.applicationContext, uris[0]))
                } else {
                    GeckoResult.fromValue(prompt.confirm(context.applicationContext, uris))
                }
            }
        }

        session.open(rt)
        tabs[id] = rec
        bindSessionMessageDelegateOnMain(rec)
        if (makeActive || activeTabId.get().isEmpty()) {
            activeTabId.set(id)
            if (!uiAttached) attachOffscreenDisplayOnMain(session)
        }
        if (url.isNotBlank() && url != "about:blank") {
            session.loadUri(url)
        }
        onUiStateChanged?.invoke()
        return rec
    }

    private fun bindSessionMessageDelegateOnMain(rec: TabRecord) {
        try {
            runtime?.webExtensionController?.setTabActive(rec.session, true)
        } catch (_: Throwable) {}
        val ext = builtInExtension ?: return
        try {
            rec.session.webExtensionController.setMessageDelegate(ext, object : WebExtension.MessageDelegate {
                override fun onConnect(port: WebExtension.Port) {
                    rec.contentPort = port
                    port.setDelegate(object : WebExtension.PortDelegate {
                        override fun onPortMessage(message: Any, p: WebExtension.Port) {
                            val obj = (message as? JSONObject) ?: return
                            val rid = obj.optString("req_id", "")
                            if (rid.isNotEmpty()) {
                                pendingRpc.remove(rid)?.complete(obj)
                            }
                        }
                        override fun onDisconnect(p: WebExtension.Port) {
                            if (rec.contentPort === p) rec.contentPort = null
                        }
                    })
                    Log.i(TAG, "Direct per-session content port connected for ${rec.id}")
                }
            }, NATIVE_APP)
        } catch (t: Throwable) {
            Log.w(TAG, "Session message delegate warning (${rec.id}): ${t.message}")
        }
    }

    private fun attachOffscreenDisplayOnMain(session: GeckoSession) {
        try {
            releaseOffscreenDisplayOnMain()
            val tex = SurfaceTexture(0).apply { setDefaultBufferSize(1080, 2160) }
            val surf = Surface(tex)
            val disp = session.acquireDisplay()
            disp.surfaceChanged(GeckoDisplay.SurfaceInfo.Builder(surf).size(1080, 2160).build())
            session.setActive(!BrowserSessionController.isPaused())
            offscreenTexture = tex
            offscreenSurface = surf
            offscreenDisplay = disp
            offscreenDisplaySession = session
        } catch (t: Throwable) {
            Log.w(TAG, "Offscreen SurfaceTexture attach skipped: ${t.message}")
        }
    }

    private fun releaseOffscreenDisplayOnMain() {
        try {
            // S-07: Always release GeckoDisplay on the EXACT GeckoSession that acquired it!
            val owner = offscreenDisplaySession ?: activeTab()?.session
            offscreenDisplay?.let { d ->
                d.surfaceDestroyed()
                owner?.releaseDisplay(d)
            }
            offscreenSurface?.release()
            offscreenTexture?.release()
        } catch (_: Throwable) {
        } finally {
            offscreenDisplay = null
            offscreenDisplaySession = null
            offscreenSurface = null
            offscreenTexture = null
        }
    }

    fun onUiAttached() {
        runOnMain {
            uiAttached = true
            releaseOffscreenDisplayOnMain()
        }
    }

    fun onUiDetached() {
        runOnMain {
            uiAttached = false
            activeTab()?.let { rec ->
                attachOffscreenDisplayOnMain(rec.session)
                try { runtime?.webExtensionController?.setTabActive(rec.session, true) } catch (_: Throwable) {}
            }
            for (t in tabs.values) {
                try {
                    t.session.setActive(!BrowserSessionController.isPaused())
                    runtime?.webExtensionController?.setTabActive(t.session, true)
                } catch (_: Throwable) {}
            }
        }
    }

    fun activeTab(): TabRecord? = tabs[activeTabId.get()] ?: tabs.values.firstOrNull()

    fun setAllActive(active: Boolean) {
        runOnMain {
            for (rec in tabs.values) {
                try { rec.session.setActive(active) } catch (_: Throwable) {}
            }
        }
    }

    fun openTab(
        context: Context,
        url: String,
        makeActive: Boolean = true,
        contextId: String? = null
    ): JSONObject {
        ensureInitialized(context)
        val fut = CompletableFuture<TabRecord>()
        runOnMain {
            try {
                fut.complete(createTabOnMain(context, url, makeActive, contextId))
            } catch (t: Throwable) {
                fut.completeExceptionally(t)
            }
        }
        val rec = fut.get(8, TimeUnit.SECONDS)
        return JSONObject()
            .put("ok", true)
            .put("tab_id", rec.id)
            .put("url", rec.url)
            .put("epoch", browserEpoch.get())
            .apply { if (!rec.contextId.isNullOrEmpty()) put("context_id", rec.contextId) }
    }

    fun navigate(context: Context, url: String, tabId: String? = null): JSONObject {
        ensureInitialized(context)
        val cleanUrl = if (url.startsWith("http://") || url.startsWith("https://") || url.startsWith("about:")) {
            url
        } else if (url.contains(".") && !url.contains(" ")) {
            "https://$url"
        } else {
            "https://duckduckgo.com/?q=${Uri.encode(url)}"
        }
        val rec = (tabId?.let { tabs[it] }) ?: activeTab()
            ?: return JSONObject().put("ok", false).put("error", "No GeckoView tab available")
        runOnMain {
            rec.url = cleanUrl
            rec.session.setActive(!BrowserSessionController.isPaused())
            rec.session.loadUri(cleanUrl)
        }
        return JSONObject()
            .put("ok", true)
            .put("tab_id", rec.id)
            .put("url", cleanUrl)
            .put("epoch", browserEpoch.get())
    }

    fun switchTab(tabId: String): Boolean {
        val rec = tabs[tabId] ?: return false
        activeTabId.set(rec.id)
        runOnMain {
            if (!uiAttached) attachOffscreenDisplayOnMain(rec.session)
            onUiStateChanged?.invoke()
        }
        return true
    }

    fun closeTab(tabId: String): Boolean {
        val rec = tabs.remove(tabId) ?: return false
        runOnMain {
            try { rec.session.close() } catch (_: Throwable) {}
            if (activeTabId.get() == tabId) {
                activeTabId.set(tabs.keys.firstOrNull() ?: "")
            }
            onUiStateChanged?.invoke()
        }
        return true
    }

    fun listTabsJson(): JSONObject {
        val arr = JSONArray()
        val cur = activeTabId.get()
        for (rec in tabs.values) {
            arr.put(
                JSONObject()
                    .put("tab_id", rec.id)
                    .put("url", rec.url)
                    .put("title", rec.title)
                    .put("active", rec.id == cur)
                    .put("direct_port", rec.contentPort != null)
                    .put("last_load_ok", rec.lastLoadOk)
                    .put("last_load_error", rec.lastLoadError)
                    .put("last_page_stop_ms", rec.lastPageStopMs)
                    .put("crash_count", rec.crashCount)
                    .apply { if (!rec.contextId.isNullOrEmpty()) put("context_id", rec.contextId) }
            )
        }
        return JSONObject()
            .put("ok", true)
            .put("engine", "geckoview-140-esr")
            .put("epoch", browserEpoch.get())
            .put("extension_connected", extensionPort != null)
            .put("crash_recoveries", crashRecoveries.get())
            .put("last_download_path", lastDownloadPath)
            .put("last_download_bytes", lastDownloadBytes)
            .put("last_download_at_ms", lastDownloadAtMs)
            .put("last_download_error", lastDownloadError)
            .put("file_prompt_count", filePromptCount.get())
            .put("last_file_prompt_at_ms", lastFilePromptAtMs)
            .put("last_file_prompt_ok", lastFilePromptOk)
            .put("last_file_prompt_error", lastFilePromptError)
            .put("last_file_prompt_files", lastFilePromptFiles)
            .put("count", arr.length())
            .put("tabs", arr)
    }

    fun currentFilePromptCount(): Long = filePromptCount.get()

    /**
     * Dispatches a genuine trusted Android MotionEvent (ACTION_DOWN -> ACTION_UP) directly into
     * GeckoSession.panZoomController so Firefox/Gecko grants real Transient User Activation
     * (`isTrusted === true`) for detached `<input type="file">.click()` prompts (Meta Reels, Flow).
     */
    fun nativeTapNormalized(
        context: Context,
        tabId: String?,
        nx: Double,
        ny: Double,
        waitAfterMs: Long = 650L
    ): JSONObject {
        ensureInitialized(context)
        val rec = (tabId?.trim()?.takeIf { it.isNotEmpty() }?.let { tabs[it] }) ?: activeTab()
            ?: return JSONObject().put("ok", false).put("error", "No GeckoView tab available")
        val clampedNx = nx.coerceIn(0.01, 0.99)
        val clampedNy = ny.coerceIn(0.01, 0.99)
        val beforeCount = filePromptCount.get()
        val dispW = 1080f
        val dispH = 2160f
        val px = (clampedNx * dispW).toFloat()
        val py = (clampedNy * dispH).toFloat()

        val tapDone = CompletableFuture<Boolean>()
        runOnMain {
            try {
                activeTabId.set(rec.id)
                rec.session.setActive(true)
                if (!uiAttached && offscreenDisplaySession !== rec.session) {
                    attachOffscreenDisplayOnMain(rec.session)
                }
                val downTime = SystemClock.uptimeMillis()
                val downEv = MotionEvent.obtain(downTime, downTime, MotionEvent.ACTION_DOWN, px, py, 0)
                rec.session.panZoomController.onTouchEvent(downEv)
                downEv.recycle()
                mainHandler.postDelayed({
                    try {
                        val upTime = SystemClock.uptimeMillis()
                        val upEv = MotionEvent.obtain(downTime, upTime, MotionEvent.ACTION_UP, px, py, 0)
                        rec.session.panZoomController.onTouchEvent(upEv)
                        upEv.recycle()
                        tapDone.complete(true)
                    } catch (t: Throwable) {
                        tapDone.completeExceptionally(t)
                    }
                }, 45L)
            } catch (t: Throwable) {
                tapDone.completeExceptionally(t)
            }
        }
        try {
            tapDone.get(5, TimeUnit.SECONDS)
        } catch (t: Throwable) {
            return JSONObject().put("ok", false).put("error", "Native tap failed: ${t.message}")
        }
        val waitMs = waitAfterMs.coerceIn(100L, 3000L)
        val deadline = System.currentTimeMillis() + waitMs
        while (System.currentTimeMillis() < deadline) {
            if (filePromptCount.get() > beforeCount) break
            try { Thread.sleep(60L) } catch (_: InterruptedException) { break }
        }
        val afterCount = filePromptCount.get()
        return JSONObject()
            .put("ok", true)
            .put("tab_id", rec.id)
            .put("nx", clampedNx)
            .put("ny", clampedNy)
            .put("px", Math.round(px))
            .put("py", Math.round(py))
            .put("file_prompt_count_before", beforeCount)
            .put("file_prompt_count_after", afterCount)
            .put("file_prompt_fired", afterCount > beforeCount)
            .put("last_file_prompt_ok", lastFilePromptOk)
            .put("last_file_prompt_error", lastFilePromptError)
            .put("last_file_prompt_files", lastFilePromptFiles)
    }

    fun getDownloadsJson(): JSONObject {
        val arr = JSONArray()
        for (item in recentDownloads) {
            arr.put(item)
        }
        return JSONObject()
            .put("ok", true)
            .put("count", arr.length())
            .put("last_download_path", lastDownloadPath)
            .put("last_download_bytes", lastDownloadBytes)
            .put("last_download_at_ms", lastDownloadAtMs)
            .put("last_download_error", lastDownloadError)
            .put("downloads", arr)
    }

    fun queueSilentUpload(paths: List<String>, tabId: String? = null, cacheDir: File? = null): JSONObject {
        val valid = paths.filter { val f = File(it); f.exists() && f.isFile && f.canRead() }
        if (valid.isEmpty()) {
            val diag = paths.joinToString(", ") { val f = File(it); "$it(exists=${f.exists()},canRead=${f.canRead()})" }
            return JSONObject().put("ok", false).put("error", "No readable local files found: $diag")
        }
        // Pre-stage onto app-private ext4/f2fs cache on the HTTP worker thread so onFilePrompt runs in <1ms on Main!
        val stagedPaths = if (cacheDir != null) {
            valid.map { p -> stageUploadFileForGecko(File(p), cacheDir).absolutePath }
        } else {
            valid
        }
        val key = tabId?.trim()?.takeIf { it.isNotEmpty() } ?: UPLOAD_FALLBACK_TAB
        pendingUploadPathsByTab[key] = stagedPaths
        return JSONObject()
            .put("ok", true)
            .put("queued_count", stagedPaths.size)
            .put("files", JSONArray(stagedPaths))
            .apply { if (key != UPLOAD_FALLBACK_TAB) put("tab_id", key) }
    }

    fun sendExtensionCommand(context: Context, payload: JSONObject, timeoutMs: Long = 10_000L): JSONObject {
        ensureInitialized(context)
        // S-07: Wait up to 3s for built-in WebExtension port on cold boot (eliminates boot race!)
        val port = extensionPort ?: try {
            extensionReadyLatch.get(3, TimeUnit.SECONDS)
        } catch (_: Exception) {
            null
        } ?: return JSONObject()
            .put("ok", false)
            .put("error", "Built-in Station WebExtension port not yet connected")
        val requestedTabId = payload.optString("tab_id", "").trim().ifEmpty { null }
        val targetRec = if (requestedTabId != null) {
            tabs[requestedTabId] ?: return JSONObject()
                .put("ok", false)
                .put("error", "Unknown tab_id: $requestedTabId")
        } else {
            activeTab()
        }
        if (!payload.has("target_url") && targetRec != null && targetRec.url.startsWith("http")) {
            payload.put("target_url", targetRec.url)
        }
        if (requestedTabId != null) {
            payload.put("require_target_match", true)
        }
        // Prefer direct per-GeckoSession content-script port (immune to browser.tabs.query / Activity pause!)
        val directPort = targetRec?.contentPort
        val chosenPort = directPort ?: port
        val rid = "r${reqSeq.incrementAndGet()}"
        payload.put("req_id", rid)
        val fut = CompletableFuture<JSONObject>()
        pendingRpc[rid] = fut
        runOnMain {
            try {
                if (targetRec != null && !BrowserSessionController.isPaused()) {
                    targetRec.session.setActive(true)
                    try { runtime?.webExtensionController?.setTabActive(targetRec.session, true) } catch (_: Throwable) {}
                    if (!uiAttached && offscreenDisplay == null) {
                        attachOffscreenDisplayOnMain(targetRec.session)
                    }
                }
                chosenPort.postMessage(payload)
            } catch (t: Throwable) {
                pendingRpc.remove(rid)?.completeExceptionally(t)
            }
        }
        return try {
            val res = fut.get(timeoutMs, TimeUnit.MILLISECONDS)
            if (targetRec != null && !res.has("tab_id")) res.put("tab_id", targetRec.id)
            res.put("transport", if (directPort != null) "direct_session_port" else "background_router")
            res.put("epoch", browserEpoch.get())
            res
        } catch (_: Exception) {
            pendingRpc.remove(rid)
            JSONObject().put("ok", false).put("error", "WebExtension command timed out after ${timeoutMs}ms")
        }
    }

    internal fun stageUploadFileForGecko(source: File, cacheDir: File, maxAgeMs: Long = 30 * 60_000L): File {
        val uploadsDir = File(cacheDir, "gecko_uploads")
        return try {
            uploadsDir.mkdirs()
            val now = System.currentTimeMillis()
            uploadsDir.listFiles()?.forEach { child ->
                if (child.isFile && (now - child.lastModified()) > maxAgeMs) {
                    try { child.delete() } catch (_: Throwable) {}
                }
            }
            val canonicalSrc = source.canonicalFile
            val canonicalDir = uploadsDir.canonicalFile
            if (canonicalSrc.parentFile == canonicalDir) {
                return canonicalSrc
            }
            val safeName = source.name.replace(Regex("[^a-zA-Z0-9._-]"), "_").ifBlank { "upload_${now}.bin" }
            val dest = File(uploadsDir, safeName)
            if (dest.exists() && dest.isFile && dest.length() == source.length() && dest.lastModified() >= source.lastModified()) {
                dest.setLastModified(now)
                dest.setReadable(true, false)
                return dest
            }
            val tmp = File(uploadsDir, ".tmp_${now}_$safeName")
            source.inputStream().use { input ->
                FileOutputStream(tmp).use { output ->
                    input.copyTo(output, bufferSize = 64 * 1024)
                    output.flush()
                }
            }
            if (dest.exists()) dest.delete()
            if (!tmp.renameTo(dest)) {
                tmp.copyTo(dest, overwrite = true)
                tmp.delete()
            }
            dest.setReadable(true, false)
            dest.setLastModified(now)
            dest
        } catch (t: Throwable) {
            Log.w(TAG, "stageUploadFileForGecko fallback to original path for ${source.absolutePath}: ${t.message}")
            source.canonicalFile
        }
    }

    private fun runOnMain(block: () -> Unit) {
        if (Looper.myLooper() == Looper.getMainLooper()) block() else mainHandler.post(block)
    }
}
