//! Persistent Chrome DevTools Protocol WebSocket transport, tab socket pool,
//! and native event-driven JS dialog healer.
//!
//! v2 fixes:
//! - Fixes `alive_bg.store(false)` on main-tab disconnect so `/health` & `/status` never lie.
//! - Reuses a shared `OnceLock<reqwest::Client>` (zero per-call connection pool churn).
//! - Routes CDP `Page.javascriptDialogOpening` events directly in the WebSocket reader,
//!   auto-dismissing dialogs on leased tabs without client polling (`2,959x` error storm eliminated).
//! - Separates `NOT_SENT` (pre-write transport failure) from post-write timeout/close so
//!   mutating calls are never blindly retried after dispatch.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;
use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use tokio::sync::{mpsc, oneshot, Mutex};
use tokio_tungstenite::connect_async;
use tokio_tungstenite::tungstenite::Message;

use crate::telemetry::TelemetrySink;

/// Shared lightweight HTTP client for local `:9222/json*` target queries.
fn cdp_http_client() -> &'static reqwest::Client {
    static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
    CLIENT.get_or_init(|| {
        reqwest::Client::builder()
            .timeout(Duration::from_millis(500))
            .build()
            .unwrap_or_else(|_| reqwest::Client::new())
    })
}

/// Deprecated legacy Main-World script (retained only as a constant for compatibility checks;
/// Station v3 NEVER injects it into Main World and relies strictly on out-of-band CDP
/// `Page.javascriptDialogOpening` handling so `window.addEventListener` / `onbeforeunload`
/// descriptors stay 100% native).
#[allow(dead_code)]
pub const SUPPRESS_BEFOREUNLOAD_INIT_JS: &str = "";

pub struct CdpClient {
    next_id: AtomicU64,
    cmd_tx: mpsc::Sender<(Value, oneshot::Sender<Result<Value, String>>)>,
    alive: Arc<AtomicBool>,
    auto_dismiss_dialogs: Arc<AtomicBool>,
    dialogs_healed: Arc<AtomicU64>,
    /// Monotonically incremented on navigation, crash, or target detach (`Invariant 1`).
    epoch: Arc<AtomicU64>,
    /// Set to `true` on `Target.targetCrashed` / `Inspector.targetCrashed`.
    crashed: Arc<AtomicBool>,
    /// Cached `(epoch, executionContextId)` for `"station_v3_iso"` isolated world (zero `Runtime.enable`).
    isolated_world: Mutex<Option<(u64, i64)>>,
    /// Flattened OOPIF iframe sessions keyed by `sessionId -> url`.
    oopif_sessions: Arc<std::sync::Mutex<HashMap<String, String>>>,
}

/// Persistent pool of CDP WebSocket clients keyed by Chrome `target_id`.
/// Gives background/secondary tabs the same sub-ms persistent WebSocket latency as the main tab.
pub struct CdpTabPool {
    entries: Mutex<HashMap<String, (String, Arc<CdpClient>)>>,
    telemetry: Option<TelemetrySink>,
}

impl CdpTabPool {
    #[allow(dead_code)]
    pub fn new() -> Self {
        Self {
            entries: Mutex::new(HashMap::new()),
            telemetry: None,
        }
    }

    pub fn with_telemetry(telemetry: TelemetrySink) -> Self {
        Self {
            entries: Mutex::new(HashMap::new()),
            telemetry: Some(telemetry),
        }
    }

    pub async fn get_or_connect(&self, target_id: &str, ws_url: &str) -> Result<Arc<CdpClient>, String> {
        {
            let mut map = self.entries.lock().await;
            if let Some((saved_url, client)) = map.get(target_id) {
                if saved_url == ws_url && client.is_alive() {
                    return Ok(Arc::clone(client));
                }
                map.remove(target_id);
            }
            map.retain(|_, (_, c)| c.is_alive());
        }

        let client = Arc::new(
            CdpClient::connect_pinned_with_telemetry(ws_url.to_string(), self.telemetry.clone()).await?,
        );
        let mut map = self.entries.lock().await;
        map.insert(target_id.to_string(), (ws_url.to_string(), Arc::clone(&client)));
        Ok(client)
    }

    pub async fn remove(&self, target_id: &str) {
        self.entries.lock().await.remove(target_id);
    }

    pub async fn active_count(&self) -> usize {
        let mut map = self.entries.lock().await;
        map.retain(|_, (_, c)| c.is_alive());
        map.len()
    }
}

/// Picks the tab whose URL contains `prefer_host` (the host the daemon was started on); falls back to the first page.
async fn resolve_active_ws_url(cdp_port: u16, prefer_host: &str) -> Option<String> {
    let url = format!("http://127.0.0.1:{}/json", cdp_port);
    let resp = cdp_http_client().get(&url).send().await.ok()?;
    let targets: Vec<Value> = resp.json().await.ok()?;
    let pages: Vec<(&str, &str)> = targets
        .iter()
        .filter(|t| t.get("type").and_then(|s| s.as_str()) == Some("page"))
        .filter_map(|t| {
            Some((
                t.get("url").and_then(|s| s.as_str()).unwrap_or(""),
                t.get("webSocketDebuggerUrl").and_then(|s| s.as_str())?,
            ))
        })
        .collect();
    pages
        .iter()
        .find(|(url, _)| !prefer_host.is_empty() && url.contains(prefer_host))
        .or_else(|| pages.first())
        .map(|(_, ws)| ws.to_string())
}

/// Fetches Chrome's browser-level DevTools WebSocket URL from `/json/version`.
async fn resolve_browser_ws_url(cdp_port: u16) -> Option<String> {
    let url = format!("http://127.0.0.1:{}/json/version", cdp_port);
    let resp = cdp_http_client().get(&url).send().await.ok()?;
    let info: Value = resp.json().await.ok()?;
    info.get("webSocketDebuggerUrl")
        .and_then(|s| s.as_str())
        .map(String::from)
}

pub const NOT_SENT: &str = "WebSocket send error";
const NO_TAB: &str = "No browser tab to talk to: the browser window is closed or the browser is not running. Open a tab and try again";
const NO_BROWSER: &str = "Browser-level CDP endpoint is offline: Chrome is not running or CDP port is closed";
const RECONNECT_GRACE: Duration = Duration::from_secs(3);

/// Returns true iff the error occurred strictly BEFORE the CDP frame left the socket.
pub fn is_pre_send_error(err: &str) -> bool {
    err.starts_with(NOT_SENT)
        || err.starts_with("Failed to dispatch command to CDP channel")
        || err.starts_with("Failed to connect to tab WebSocket")
        || err == NO_TAB
        || err == NO_BROWSER
}

fn is_context_reset_error(err: &str) -> bool {
    let low = err.to_ascii_lowercase();
    low.contains("cannot find default execution context")
        || low.contains("execution context was destroyed")
        || low.contains("inspected target navigated")
}

/// Inspects an incoming CDP event frame (`method` without `id`) and auto-dismisses
/// blocking JS dialogs (`alert`/`confirm`/`prompt`/`beforeunload`) when enabled.
/// Processes unsolicited CDP event frames directly inside the WebSocket reader task:
/// - Auto-dismisses `Page.javascriptDialogOpening` out-of-band (zero Main-World JS tampering).
/// - Atomically bumps `epoch` on navigation/crash/detach (`Invariant 1`).
/// - Tracks flattened OOPIF iframe sessions (`Target.attachedToTarget` / `Target.detachedFromTarget`).
fn handle_cdp_event_frame(
    v: &Value,
    auto_dismiss: &AtomicBool,
    dialogs_healed: &AtomicU64,
    epoch: &AtomicU64,
    crashed: &AtomicBool,
    oopif_sessions: &std::sync::Mutex<HashMap<String, String>>,
    event_cmd_tx: &mpsc::Sender<(Value, oneshot::Sender<Result<Value, String>>)>,
    telemetry: Option<&TelemetrySink>,
) {
    let Some(method) = v.get("method").and_then(|m| m.as_str()) else {
        return;
    };
    match method {
        "Page.frameNavigated" | "Page.navigatedWithinDocument" => {
            // Only bump epoch on top-level frame navigations (no parentId) or SPA history updates
            let is_subframe = v
                .get("params")
                .and_then(|p| p.get("frame"))
                .and_then(|f| f.get("parentId"))
                .is_some();
            if !is_subframe {
                epoch.fetch_add(1, Ordering::SeqCst);
                crashed.store(false, Ordering::Relaxed);
            }
        }
        "Target.targetCrashed" | "Inspector.targetCrashed" => {
            epoch.fetch_add(1, Ordering::SeqCst);
            crashed.store(true, Ordering::SeqCst);
            if let Some(sink) = telemetry {
                sink.record_heal("cdp", "renderer_target_crashed", "epoch_bumped_crashed", Some(0), false);
            }
        }
        "Target.attachedToTarget" => {
            if let Some(params) = v.get("params") {
                let target_type = params
                    .get("targetInfo")
                    .and_then(|t| t.get("type"))
                    .and_then(|s| s.as_str())
                    .unwrap_or("");
                if target_type == "iframe" {
                    if let Some(sid) = params.get("sessionId").and_then(|s| s.as_str()) {
                        let url = params
                            .get("targetInfo")
                            .and_then(|t| t.get("url"))
                            .and_then(|s| s.as_str())
                            .unwrap_or("")
                            .to_string();
                        if let Ok(mut map) = oopif_sessions.lock() {
                            map.insert(sid.to_string(), url);
                        }
                    }
                }
            }
        }
        "Target.detachedFromTarget" => {
            if let Some(sid) = v.get("params").and_then(|p| p.get("sessionId")).and_then(|s| s.as_str()) {
                if let Ok(mut map) = oopif_sessions.lock() {
                    if map.remove(sid).is_some() {
                        epoch.fetch_add(1, Ordering::SeqCst);
                    }
                }
            }
        }
        "Page.javascriptDialogOpening" if auto_dismiss.load(Ordering::Relaxed) => {
            let dialog_type = v
                .get("params")
                .and_then(|p| p.get("type"))
                .and_then(|t| t.as_str())
                .unwrap_or("unknown");
            let (tx, _rx) = oneshot::channel();
            // Must stay within Chrome CDP's signed int32 max (2_147_483_647) while avoiding caller IDs
            let heal_id = 1_000_000_000u64 + (dialogs_healed.fetch_add(1, Ordering::Relaxed) % 1_000_000_000);
            let dismiss_req = json!({
                "id": heal_id,
                "method": "Page.handleJavaScriptDialog",
                "params": { "accept": true },
            });
            let sent = event_cmd_tx.try_send((dismiss_req, tx)).is_ok();
            if let Some(sink) = telemetry {
                sink.record_heal(
                    "cdp",
                    &format!("js_dialog:{}", dialog_type),
                    "event_auto_dismiss",
                    Some(1),
                    sent,
                );
            }
        }
        _ => {}
    }
}

impl CdpClient {
    pub fn is_alive(&self) -> bool {
        self.alive.load(Ordering::Relaxed)
    }

    pub fn current_epoch(&self) -> u64 {
        self.epoch.load(Ordering::SeqCst)
    }

    #[allow(dead_code)]
    pub fn bump_epoch(&self) -> u64 {
        self.epoch.fetch_add(1, Ordering::SeqCst) + 1
    }

    pub fn is_crashed(&self) -> bool {
        self.crashed.load(Ordering::SeqCst)
    }

    pub fn oopif_sessions(&self) -> Vec<(String, String)> {
        self.oopif_sessions
            .lock()
            .map(|m| m.iter().map(|(k, v)| (k.clone(), v.clone())).collect())
            .unwrap_or_default()
    }

    #[allow(dead_code)]
    pub fn set_auto_dismiss_dialogs(&self, enabled: bool) {
        self.auto_dismiss_dialogs.store(enabled, Ordering::Relaxed);
    }

    pub fn dialogs_healed_count(&self) -> u64 {
        self.dialogs_healed.load(Ordering::Relaxed)
    }

    /// Enables out-of-band CDP `Page` domain events for dialog auto-dismissal and epoch tracking.
    /// Station v3 NEVER injects `SUPPRESS_BEFOREUNLOAD_INIT_JS` into Main World (`Invariant 3`).
    pub async fn enable_dialog_healer(&self) {
        self.auto_dismiss_dialogs.store(true, Ordering::Relaxed);
        let _ = self.send_cdp("Page.enable", json!({}), 2000).await;
    }

    /// Persistent auto-reconnecting socket for the daemon's main tab.
    #[allow(dead_code)]
    pub async fn connect(cdp_port: u16, ws_url: String, prefer_host: String) -> Result<Self, String> {
        Self::connect_with_telemetry(cdp_port, ws_url, prefer_host, None).await
    }

    pub async fn connect_with_telemetry(
        cdp_port: u16,
        ws_url: String,
        prefer_host: String,
        telemetry: Option<TelemetrySink>,
    ) -> Result<Self, String> {
        let (cmd_tx, mut cmd_rx) =
            mpsc::channel::<(Value, oneshot::Sender<Result<Value, String>>)>(64);
        let event_cmd_tx = cmd_tx.clone();
        let alive = Arc::new(AtomicBool::new(false));
        let alive_bg = Arc::clone(&alive);
        let auto_dismiss_dialogs = Arc::new(AtomicBool::new(true));
        let auto_dismiss_bg = Arc::clone(&auto_dismiss_dialogs);
        let dialogs_healed = Arc::new(AtomicU64::new(0));
        let dialogs_healed_bg = Arc::clone(&dialogs_healed);
        let epoch = Arc::new(AtomicU64::new(1));
        let epoch_bg = Arc::clone(&epoch);
        let crashed = Arc::new(AtomicBool::new(false));
        let crashed_bg = Arc::clone(&crashed);
        let oopif_sessions: Arc<std::sync::Mutex<HashMap<String, String>>> =
            Arc::new(std::sync::Mutex::new(HashMap::new()));
        let oopif_bg = Arc::clone(&oopif_sessions);
        let mut target_ws_url = ws_url;

        tokio::spawn(async move {
            let pending: Arc<Mutex<HashMap<u64, oneshot::Sender<Result<Value, String>>>>> =
                Arc::new(Mutex::new(HashMap::new()));

            let mut down_since: Option<std::time::Instant> = None;
            loop {
                if let Some(fresh_ws) = resolve_active_ws_url(cdp_port, &prefer_host).await {
                    target_ws_url = fresh_ws;
                }

                let connect_res = if target_ws_url.is_empty() {
                    Err("missing page websocket url".to_string())
                } else {
                    connect_async(&target_ws_url)
                        .await
                        .map_err(|e| e.to_string())
                };

                match connect_res {
                    Ok((ws_stream, _)) => {
                        alive_bg.store(true, Ordering::Relaxed);
                        down_since = None;
                        let (mut write, mut read) = ws_stream.split();
                        let pending_for_read = Arc::clone(&pending);
                        let ad_read = Arc::clone(&auto_dismiss_bg);
                        let dh_read = Arc::clone(&dialogs_healed_bg);
                        let ep_read = Arc::clone(&epoch_bg);
                        let cr_read = Arc::clone(&crashed_bg);
                        let oo_read = Arc::clone(&oopif_bg);
                        let ev_tx_read = event_cmd_tx.clone();
                        let tel_read = telemetry.clone();
                        // Fresh socket connection -> bump epoch, clear stale crash/OOPIF state, and re-enable Page events
                        ep_read.fetch_add(1, Ordering::SeqCst);
                        cr_read.store(false, Ordering::Relaxed);
                        if let Ok(mut m) = oo_read.lock() {
                            m.clear();
                        }

                        let mut reader_handle = tokio::spawn(async move {
                            while let Some(msg_res) = read.next().await {
                                match msg_res {
                                    Ok(Message::Text(text)) => {
                                        if let Ok(v) = serde_json::from_str::<Value>(&text) {
                                            if let Some(id) = v.get("id").and_then(|i| i.as_u64()) {
                                                let mut map = pending_for_read.lock().await;
                                                if let Some(tx) = map.remove(&id) {
                                                    let _ = tx.send(Ok(v));
                                                }
                                            } else {
                                                handle_cdp_event_frame(
                                                    &v,
                                                    &ad_read,
                                                    &dh_read,
                                                    &ep_read,
                                                    &cr_read,
                                                    &oo_read,
                                                    &ev_tx_read,
                                                    tel_read.as_ref(),
                                                );
                                            }
                                        }
                                    }
                                    Ok(Message::Close(_)) | Err(_) => break,
                                    _ => {}
                                }
                            }
                        });

                        // Always re-enable Page lifecycle & JS dialog events on initial connect and every Chrome reconnect.
                        let enable_frame = json!({
                            "id": 0,
                            "method": "Page.enable",
                            "params": {}
                        });
                        let mut keep_running = write
                            .send(Message::Text(enable_frame.to_string()))
                            .await
                            .is_ok();
                        while keep_running {
                            tokio::select! {
                                maybe_cmd = cmd_rx.recv() => {
                                    match maybe_cmd {
                                        Some((msg, resp_tx)) => {
                                            let id = msg.get("id").and_then(|i| i.as_u64()).unwrap_or(0);
                                            {
                                                let mut map = pending.lock().await;
                                                map.insert(id, resp_tx);
                                            }
                                            if let Err(e) = write.send(Message::Text(msg.to_string())).await {
                                                let mut map = pending.lock().await;
                                                if let Some(tx) = map.remove(&id) {
                                                    let _ = tx.send(Err(format!("{}: {}", NOT_SENT, e)));
                                                }
                                                keep_running = false;
                                            }
                                        }
                                        None => return,
                                    }
                                }
                                _ = &mut reader_handle => { keep_running = false; }
                            }
                        }

                        // v2 FIX: immediately mark dead on socket close so /health & /status never lie!
                        alive_bg.store(false, Ordering::Relaxed);
                        reader_handle.abort();
                        for (_, tx) in pending.lock().await.drain() {
                            let _ = tx.send(Err("CDP connection closed before a reply".to_string()));
                        }
                    }
                    Err(_) => {
                        alive_bg.store(false, Ordering::Relaxed);
                        let since = *down_since.get_or_insert_with(std::time::Instant::now);
                        let retry = tokio::time::sleep(Duration::from_millis(400));
                        tokio::pin!(retry);
                        loop {
                            tokio::select! {
                                _ = &mut retry => break,
                                maybe_cmd = cmd_rx.recv(), if since.elapsed() >= RECONNECT_GRACE => {
                                    match maybe_cmd {
                                        Some((_, tx)) => { let _ = tx.send(Err(NO_TAB.to_string())); }
                                        None => return,
                                    }
                                }
                            }
                        }
                    }
                }
            }
        });

        Ok(Self {
            next_id: AtomicU64::new(1),
            cmd_tx,
            alive,
            auto_dismiss_dialogs,
            dialogs_healed,
            epoch,
            crashed,
            isolated_world: Mutex::new(None),
            oopif_sessions,
        })
    }

    /// Persistent socket pinned to a single secondary tab (`CdpTabPool`). Marks itself dead when the tab closes.
    #[allow(dead_code)]
    pub async fn connect_pinned(ws_url: String) -> Result<Self, String> {
        Self::connect_pinned_with_telemetry(ws_url, None).await
    }

    pub async fn connect_pinned_with_telemetry(
        ws_url: String,
        telemetry: Option<TelemetrySink>,
    ) -> Result<Self, String> {
        let (ws_stream, _) = connect_async(&ws_url)
            .await
            .map_err(|e| format!("Failed to connect to tab WebSocket: {}", e))?;

        let (cmd_tx, mut cmd_rx) =
            mpsc::channel::<(Value, oneshot::Sender<Result<Value, String>>)>(32);
        let event_cmd_tx = cmd_tx.clone();
        let alive = Arc::new(AtomicBool::new(true));
        let alive_bg = Arc::clone(&alive);
        let auto_dismiss_dialogs = Arc::new(AtomicBool::new(true));
        let auto_dismiss_bg = Arc::clone(&auto_dismiss_dialogs);
        let dialogs_healed = Arc::new(AtomicU64::new(0));
        let dialogs_healed_bg = Arc::clone(&dialogs_healed);
        let epoch = Arc::new(AtomicU64::new(1));
        let epoch_bg = Arc::clone(&epoch);
        let crashed = Arc::new(AtomicBool::new(false));
        let crashed_bg = Arc::clone(&crashed);
        let oopif_sessions: Arc<std::sync::Mutex<HashMap<String, String>>> =
            Arc::new(std::sync::Mutex::new(HashMap::new()));
        let oopif_bg = Arc::clone(&oopif_sessions);

        tokio::spawn(async move {
            let pending: Arc<Mutex<HashMap<u64, oneshot::Sender<Result<Value, String>>>>> =
                Arc::new(Mutex::new(HashMap::new()));
            let (mut write, mut read) = ws_stream.split();
            let pending_for_read = Arc::clone(&pending);

            let mut reader_handle = tokio::spawn(async move {
                while let Some(msg_res) = read.next().await {
                    match msg_res {
                        Ok(Message::Text(text)) => {
                            if let Ok(v) = serde_json::from_str::<Value>(&text) {
                                if let Some(id) = v.get("id").and_then(|i| i.as_u64()) {
                                    let mut map = pending_for_read.lock().await;
                                    if let Some(tx) = map.remove(&id) {
                                        let _ = tx.send(Ok(v));
                                    }
                                } else {
                                    handle_cdp_event_frame(
                                        &v,
                                        &auto_dismiss_bg,
                                        &dialogs_healed_bg,
                                        &epoch_bg,
                                        &crashed_bg,
                                        &oopif_bg,
                                        &event_cmd_tx,
                                        telemetry.as_ref(),
                                    );
                                }
                            }
                        }
                        Ok(Message::Close(_)) | Err(_) => break,
                        _ => {}
                    }
                }
            });

            let enable_frame = json!({
                "id": 0,
                "method": "Page.enable",
                "params": {}
            });
            let _ = write.send(Message::Text(enable_frame.to_string())).await;

            loop {
                tokio::select! {
                    maybe_cmd = cmd_rx.recv() => {
                        match maybe_cmd {
                            Some((msg, resp_tx)) => {
                                let id = msg.get("id").and_then(|i| i.as_u64()).unwrap_or(0);
                                {
                                    let mut map = pending.lock().await;
                                    map.insert(id, resp_tx);
                                }
                                if let Err(e) = write.send(Message::Text(msg.to_string())).await {
                                    let mut map = pending.lock().await;
                                    if let Some(tx) = map.remove(&id) {
                                        let _ = tx.send(Err(format!("{}: {}", NOT_SENT, e)));
                                    }
                                    break;
                                }
                            }
                            None => break,
                        }
                    }
                    _ = &mut reader_handle => break,
                }
            }

            alive_bg.store(false, Ordering::Relaxed);
            reader_handle.abort();
            for (_, tx) in pending.lock().await.drain() {
                let _ = tx.send(Err("Tab closed before a reply".to_string()));
            }
        });

        Ok(Self {
            next_id: AtomicU64::new(1),
            cmd_tx,
            alive,
            auto_dismiss_dialogs,
            dialogs_healed,
            epoch,
            crashed,
            isolated_world: Mutex::new(None),
            oopif_sessions,
        })
    }

    /// Persistent auto-reconnecting socket to Chrome's browser-level DevTools endpoint (`/json/version`).
    pub async fn connect_browser(cdp_port: u16) -> Result<Self, String> {
        let (cmd_tx, mut cmd_rx) =
            mpsc::channel::<(Value, oneshot::Sender<Result<Value, String>>)>(64);
        let alive = Arc::new(AtomicBool::new(false));
        let alive_bg = Arc::clone(&alive);

        let initial_ws = resolve_browser_ws_url(cdp_port).await;
        let (ready_tx, ready_rx) = oneshot::channel::<()>();

        tokio::spawn(async move {
            let pending: Arc<Mutex<HashMap<u64, oneshot::Sender<Result<Value, String>>>>> =
                Arc::new(Mutex::new(HashMap::new()));
            let mut target_ws_url = initial_ws.unwrap_or_default();
            let mut ready_tx = Some(ready_tx);
            let mut down_since: Option<std::time::Instant> = None;

            loop {
                if let Some(fresh_ws) = resolve_browser_ws_url(cdp_port).await {
                    target_ws_url = fresh_ws;
                }

                let connect_res = if target_ws_url.is_empty() {
                    Err("missing browser websocket url".to_string())
                } else {
                    connect_async(&target_ws_url).await.map_err(|e| e.to_string())
                };

                match connect_res {
                    Ok((ws_stream, _)) => {
                        alive_bg.store(true, Ordering::Relaxed);
                        down_since = None;
                        if let Some(tx) = ready_tx.take() {
                            let _ = tx.send(());
                        }
                        let (mut write, mut read) = ws_stream.split();
                        let pending_for_read = Arc::clone(&pending);

                        let mut reader_handle = tokio::spawn(async move {
                            while let Some(msg_res) = read.next().await {
                                match msg_res {
                                    Ok(Message::Text(text)) => {
                                        if let Ok(v) = serde_json::from_str::<Value>(&text) {
                                            if let Some(id) = v.get("id").and_then(|i| i.as_u64()) {
                                                let mut map = pending_for_read.lock().await;
                                                if let Some(tx) = map.remove(&id) {
                                                    let _ = tx.send(Ok(v));
                                                }
                                            }
                                        }
                                    }
                                    Ok(Message::Close(_)) | Err(_) => break,
                                    _ => {}
                                }
                            }
                        });

                        let mut keep_running = true;
                        while keep_running {
                            tokio::select! {
                                maybe_cmd = cmd_rx.recv() => {
                                    match maybe_cmd {
                                        Some((msg, resp_tx)) => {
                                            let id = msg.get("id").and_then(|i| i.as_u64()).unwrap_or(0);
                                            {
                                                let mut map = pending.lock().await;
                                                map.insert(id, resp_tx);
                                            }
                                            if let Err(e) = write.send(Message::Text(msg.to_string())).await {
                                                let mut map = pending.lock().await;
                                                if let Some(tx) = map.remove(&id) {
                                                    let _ = tx.send(Err(format!("{}: {}", NOT_SENT, e)));
                                                }
                                                keep_running = false;
                                            }
                                        }
                                        None => return,
                                    }
                                }
                                _ = &mut reader_handle => { keep_running = false; }
                            }
                        }

                        alive_bg.store(false, Ordering::Relaxed);
                        reader_handle.abort();
                        for (_, tx) in pending.lock().await.drain() {
                            let _ = tx.send(Err("Browser CDP connection closed before a reply".to_string()));
                        }
                    }
                    Err(_) => {
                        alive_bg.store(false, Ordering::Relaxed);
                        if let Some(tx) = ready_tx.take() {
                            let _ = tx.send(());
                        }
                        let since = *down_since.get_or_insert_with(std::time::Instant::now);
                        let retry = tokio::time::sleep(Duration::from_millis(400));
                        tokio::pin!(retry);
                        loop {
                            tokio::select! {
                                _ = &mut retry => break,
                                maybe_cmd = cmd_rx.recv(), if since.elapsed() >= RECONNECT_GRACE => {
                                    match maybe_cmd {
                                        Some((_, tx)) => { let _ = tx.send(Err(NO_BROWSER.to_string())); }
                                        None => return,
                                    }
                                }
                            }
                        }
                    }
                }
            }
        });

        let _ = tokio::time::timeout(Duration::from_millis(1200), ready_rx).await;

        Ok(Self {
            next_id: AtomicU64::new(1),
            cmd_tx,
            alive,
            auto_dismiss_dialogs: Arc::new(AtomicBool::new(false)),
            dialogs_healed: Arc::new(AtomicU64::new(0)),
            epoch: Arc::new(AtomicU64::new(1)),
            crashed: Arc::new(AtomicBool::new(false)),
            isolated_world: Mutex::new(None),
            oopif_sessions: Arc::new(std::sync::Mutex::new(HashMap::new())),
        })
    }

    /// Reads browser-level cookies via `Storage.getCookies` with zero open tabs required (Spike 0A GO).
    pub async fn get_cookies_browser(&self, browser_context_id: Option<&str>) -> Result<Value, String> {
        let mut params = json!({});
        if let Some(ctx) = browser_context_id {
            params["browserContextId"] = json!(ctx);
        }
        self.send_cdp("Storage.getCookies", params, 5000).await
    }

    /// Execute raw Chrome DevTools Protocol method with optional flattened OOPIF `sessionId`.
    pub async fn send_cdp_session(
        &self,
        method: &str,
        params: Value,
        session_id: Option<&str>,
        timeout_ms: u64,
    ) -> Result<Value, String> {
        let resp = self
            .send_raw_command_session(method, params, session_id, timeout_ms)
            .await?;
        if let Some(err) = resp.get("error") {
            let msg = err
                .get("message")
                .and_then(|m| m.as_str())
                .unwrap_or("Unknown CDP error");
            return Err(format!("{}: {}", method, msg));
        }
        Ok(resp.get("result").cloned().unwrap_or(Value::Null))
    }

    /// Execute raw Chrome DevTools Protocol method and unwrap `result` or CDP `error.message`.
    pub async fn send_cdp(
        &self,
        method: &str,
        params: Value,
        timeout_ms: u64,
    ) -> Result<Value, String> {
        self.send_cdp_session(method, params, None, timeout_ms).await
    }

    /// Execute raw Chrome DevTools Protocol method. Retries ONCE strictly if failed BEFORE send (`NOT_SENT`).
    pub async fn send_raw_command(
        &self,
        method: &str,
        params: Value,
        timeout_ms: u64,
    ) -> Result<Value, String> {
        self.send_raw_command_session(method, params, None, timeout_ms).await
    }

    pub async fn send_raw_command_session(
        &self,
        method: &str,
        params: Value,
        session_id: Option<&str>,
        timeout_ms: u64,
    ) -> Result<Value, String> {
        match self.send_once(method, params.clone(), session_id, timeout_ms).await {
            Err(e) if e.starts_with(NOT_SENT) => {
                tokio::time::sleep(Duration::from_millis(250)).await;
                self.send_once(method, params, session_id, timeout_ms).await
            }
            other => other,
        }
    }

    async fn send_once(
        &self,
        method: &str,
        params: Value,
        session_id: Option<&str>,
        timeout_ms: u64,
    ) -> Result<Value, String> {
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        let mut req = json!({
            "id": id,
            "method": method,
            "params": params,
        });
        if let Some(sid) = session_id {
            req["sessionId"] = json!(sid);
        }

        let (tx, rx) = oneshot::channel();
        let exchange = async {
            self.cmd_tx
                .send((req, tx))
                .await
                .map_err(|e| format!("Failed to dispatch command to CDP channel: {}", e))?;
            rx.await.map_err(|_| "CDP channel sender dropped".to_string())?
        };
        tokio::time::timeout(Duration::from_millis(timeout_ms), exchange)
            .await
            .unwrap_or_else(|_| Err(format!("CDP command timed out after {}ms", timeout_ms)))
    }

    /// Creates or returns the cached `"station_v3_iso"` Isolated World executionContextId.
    /// Guarantees ZERO `Runtime.enable` calls and ZERO Main-World prototype mutations (`Invariant 3`).
    pub async fn ensure_isolated_world(&self) -> Result<i64, String> {
        let ep = self.current_epoch();
        {
            let guard = self.isolated_world.lock().await;
            if let Some((cached_ep, ctx_id)) = *guard {
                if cached_ep == ep {
                    return Ok(ctx_id);
                }
            }
        }
        let ft = self.send_cdp("Page.getFrameTree", json!({}), 4000).await?;
        let frame_id = ft
            .get("frameTree")
            .and_then(|t| t.get("frame"))
            .and_then(|f| f.get("id"))
            .and_then(|s| s.as_str())
            .ok_or_else(|| "Missing main frameId from Page.getFrameTree".to_string())?;
        let res = self
            .send_cdp(
                "Page.createIsolatedWorld",
                json!({
                    "frameId": frame_id,
                    "worldName": "station_v3_iso",
                    "grantUniveralAccess": true,
                }),
                4000,
            )
            .await?;
        let ctx_id = res
            .get("executionContextId")
            .and_then(|v| v.as_i64())
            .ok_or_else(|| "Missing executionContextId from Page.createIsolatedWorld".to_string())?;
        let mut guard = self.isolated_world.lock().await;
        *guard = Some((self.current_epoch(), ctx_id));
        Ok(ctx_id)
    }

    /// Invalidates cached isolated world (e.g. after navigation or context error).
    pub async fn invalidate_isolated_world(&self) {
        let mut guard = self.isolated_world.lock().await;
        *guard = None;
    }

    /// Evaluates JS inside the isolated `"station_v3_iso"` execution world (invisible to page scripts).
    /// Auto-recreates the isolated world once if the page navigated and invalidated the contextId.
    pub async fn eval_isolated(&self, code: &str, timeout_ms: u64) -> Result<Value, String> {
        for attempt in 0..2 {
            let ctx_id = self.ensure_isolated_world().await?;
            let params = json!({
                "expression": code,
                "contextId": ctx_id,
                "returnByValue": true,
                "awaitPromise": true,
                "userGesture": true,
            });
            match self.send_raw_command("Runtime.evaluate", params, timeout_ms).await {
                Ok(resp) => match extract_eval_result(&resp) {
                    Ok(v) => return Ok(v),
                    Err(e)
                        if attempt == 0
                            && (is_context_reset_error(&e)
                                || e.contains("Cannot find context")
                                || e.contains("uniqueContextId")) =>
                    {
                        self.invalidate_isolated_world().await;
                        continue;
                    }
                    Err(e) => return Err(e),
                },
                Err(e) if attempt == 0 && is_context_reset_error(&e) => {
                    self.invalidate_isolated_world().await;
                    continue;
                }
                Err(e) => return Err(e),
            }
        }
        Err("Isolated world evaluation failed after retry".to_string())
    }

    /// Dispatches native browser-level mouse events (`event.isTrusted === true`) with subtle
    /// cursor micro-approach and natural human dwell (55–95 ms) (`A-17`).
    pub async fn dispatch_trusted_click(&self, x: f64, y: f64) -> Result<(), String> {
        let jitter = (std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.subsec_nanos())
            .unwrap_or(0) % 41) as u64;
        // Short 2-step micro-approach so cursor doesn't teleport from (0,0) in 0ms
        let pre_x = (x - 6.0 + ((jitter % 13) as f64)).max(1.0);
        let pre_y = (y - 4.0 + (((jitter / 3) % 9) as f64)).max(1.0);
        let _ = self
            .send_cdp("Input.dispatchMouseEvent", json!({"type": "mouseMoved", "x": pre_x, "y": pre_y}), 3000)
            .await;
        tokio::time::sleep(Duration::from_millis(12 + (jitter % 15))).await;
        let _ = self
            .send_cdp("Input.dispatchMouseEvent", json!({"type": "mouseMoved", "x": x, "y": y}), 3000)
            .await;
        tokio::time::sleep(Duration::from_millis(10 + (jitter % 12))).await;
        self.send_cdp(
            "Input.dispatchMouseEvent",
            json!({"type": "mousePressed", "x": x, "y": y, "button": "left", "clickCount": 1}),
            4000,
        )
        .await?;
        tokio::time::sleep(Duration::from_millis(55 + jitter)).await;
        self.send_cdp(
            "Input.dispatchMouseEvent",
            json!({"type": "mouseReleased", "x": x, "y": y, "button": "left", "clickCount": 1}),
            4000,
        )
        .await?;
        Ok(())
    }

    /// Dispatches native Select-All + Backspace (`Meta+A` on macOS, `Ctrl+A` elsewhere) so
    /// React 18/19 controlled inputs & contenteditable clear with `event.isTrusted === true` (`S-14`).
    pub async fn dispatch_trusted_select_all_backspace(&self) -> Result<(), String> {
        // CDP modifiers bitmask: Alt=1, Ctrl=2, Meta=4, Shift=8
        let mods = if cfg!(target_os = "macos") { 4 } else { 2 };
        self.send_cdp(
            "Input.dispatchKeyEvent",
            json!({
                "type": "rawKeyDown",
                "key": "a",
                "code": "KeyA",
                "windowsVirtualKeyCode": 65,
                "nativeVirtualKeyCode": 65,
                "modifiers": mods,
                "commands": ["selectAll"],
            }),
            3000,
        )
        .await?;
        let _ = self
            .send_cdp(
                "Input.dispatchKeyEvent",
                json!({
                    "type": "keyUp",
                    "key": "a",
                    "code": "KeyA",
                    "windowsVirtualKeyCode": 65,
                    "nativeVirtualKeyCode": 65,
                    "modifiers": mods,
                }),
                3000,
            )
            .await;
        self.dispatch_trusted_key("Backspace").await
    }

    /// Dispatches native browser-level hover (`event.isTrusted === true`).
    pub async fn dispatch_trusted_hover(&self, x: f64, y: f64) -> Result<(), String> {
        self.send_cdp("Input.dispatchMouseEvent", json!({"type": "mouseMoved", "x": x, "y": y}), 3000)
            .await?;
        Ok(())
    }

    /// Inserts text via native CDP `Input.insertText` (`event.isTrusted === true`, React/contenteditable safe).
    pub async fn dispatch_trusted_text(&self, text: &str) -> Result<(), String> {
        self.send_cdp("Input.insertText", json!({"text": text}), 5000).await?;
        Ok(())
    }

    /// Dispatches native browser-level key press (`event.isTrusted === true`).
    pub async fn dispatch_trusted_key(&self, key: &str) -> Result<(), String> {
        let (code, vk) = match key {
            "Enter" => ("Enter", 13),
            "Escape" => ("Escape", 27),
            "Tab" => ("Tab", 9),
            "Backspace" => ("Backspace", 8),
            "ArrowDown" => ("ArrowDown", 40),
            "ArrowUp" => ("ArrowUp", 38),
            "ArrowLeft" => ("ArrowLeft", 37),
            "ArrowRight" => ("ArrowRight", 39),
            "Space" | " " => ("Space", 32),
            _ => (key, key.chars().next().map(|c| c as i64).unwrap_or(0)),
        };
        let mut down = json!({
            "type": "rawKeyDown",
            "key": key,
            "code": code,
            "windowsVirtualKeyCode": vk,
            "nativeVirtualKeyCode": vk,
        });
        if key == "Enter" {
            down["text"] = json!("\r");
        } else if key.len() == 1 {
            down["text"] = json!(key);
        }
        self.send_cdp("Input.dispatchKeyEvent", down, 3000).await?;
        self.send_cdp(
            "Input.dispatchKeyEvent",
            json!({
                "type": "keyUp",
                "key": key,
                "code": code,
                "windowsVirtualKeyCode": vk,
                "nativeVirtualKeyCode": vk,
            }),
            3000,
        )
        .await?;
        Ok(())
    }

    /// Native C++ `DOM.setFileInputFiles` — zero base64 V8 heap copy for `<input type="file">`.
    /// Supports CSS selectors, `@ax<backendNodeId>`, `@eN` Isolated-World refs, and Open Shadow DOM (`S-10`).
    pub async fn set_file_input_files(&self, selector: &str, files: &[String]) -> Result<bool, String> {
        let _ = self.send_cdp("DOM.enable", json!({}), 3000).await;
        let trimmed = selector.trim();

        // 1. Direct @ax<backendNodeId> native C++ binding
        if let Some(bid) = crate::dom::parse_ax_ref(trimmed) {
            self.send_cdp(
                "DOM.setFileInputFiles",
                json!({"backendNodeId": bid, "files": files}),
                8000,
            )
            .await?;
            return Ok(true);
        }

        // 2. Resolve @eN or Shadow-DOM CSS selector via Isolated World objectId -> native DOM.setFileInputFiles
        if let Ok(ctx_id) = self.ensure_isolated_world().await {
            let sel_json = serde_json::to_string(trimmed).unwrap_or_else(|_| "\"input[type=file]\"".into());
            let expr = format!(
                r#"(() => {{
                    const t = {sel_json}.trim();
                    const m = t.match(/^@?e(\d+)$/i);
                    if (m) {{
                        const el = window.__stIso?.idToEl?.get(Number(m[1]));
                        if (el && el.isConnected) return el;
                    }}
                    const qShadow = (root, s) => {{
                        try {{
                            const h = root.querySelector(s);
                            if (h) return h;
                            const all = root.querySelectorAll('*');
                            for (let i = 0; i < all.length; i++) {{
                                if (all[i].shadowRoot) {{
                                    const d = qShadow(all[i].shadowRoot, s);
                                    if (d) return d;
                                }}
                            }}
                        }} catch (_) {{}}
                        return null;
                    }};
                    return qShadow(document, t || 'input[type="file"]');
                }})()"#
            );
            if let Ok(resp) = self
                .send_raw_command(
                    "Runtime.evaluate",
                    json!({
                        "expression": expr,
                        "contextId": ctx_id,
                        "returnByValue": false,
                    }),
                    4000,
                )
                .await
            {
                if let Some(oid) = resp
                    .get("result")
                    .and_then(|r| r.get("result"))
                    .and_then(|o| o.get("objectId"))
                    .and_then(|s| s.as_str())
                {
                    if self
                        .send_cdp(
                            "DOM.setFileInputFiles",
                            json!({"objectId": oid, "files": files}),
                            8000,
                        )
                        .await
                        .is_ok()
                    {
                        return Ok(true);
                    }
                }
            }
        }

        // 3. Fallback standard DOM.querySelector on main document
        if trimmed.starts_with('@') {
            return Ok(false);
        }
        let doc = self.send_cdp("DOM.getDocument", json!({"depth": 1, "pierce": true}), 4000).await?;
        let root_id = doc
            .get("root")
            .and_then(|r| r.get("nodeId"))
            .and_then(|n| n.as_i64())
            .ok_or_else(|| "Missing root nodeId from DOM.getDocument".to_string())?;
        let q = self
            .send_cdp(
                "DOM.querySelector",
                json!({"nodeId": root_id, "selector": trimmed}),
                4000,
            )
            .await?;
        let node_id = q.get("nodeId").and_then(|n| n.as_i64()).unwrap_or(0);
        if node_id <= 0 {
            return Ok(false);
        }
        self.send_cdp(
            "DOM.setFileInputFiles",
            json!({"nodeId": node_id, "files": files}),
            8000,
        )
        .await?;
        Ok(true)
    }

    /// Spike 4 winner: Native C++ `Network.setBlockedURLs` (zero CDP per-request round-trip, 2.4x faster loads).
    pub async fn apply_agent_fast_blocking(&self, extra_patterns: &[String]) -> Result<(), String> {
        self.send_cdp("Network.enable", json!({}), 3000).await?;
        let mut urls: Vec<String> = vec![
            "*.png*".into(), "*.jpg*".into(), "*.jpeg*".into(), "*.webp*".into(),
            "*.gif*".into(), "*.ico*".into(), "*.woff*".into(), "*.woff2*".into(),
            "*.ttf*".into(), "*.otf*".into(), "*.mp4*".into(), "*.webm*".into(),
            "*.m3u8*".into(), "*google-analytics.com*".into(), "*doubleclick.net*".into(),
            "*connect.facebook.net*".into(),
        ];
        urls.extend(extra_patterns.iter().cloned());
        self.send_cdp("Network.setBlockedURLs", json!({"urls": urls}), 3000).await?;
        Ok(())
    }

    /// Disables subresource blocking (e.g. when switching a tab back to Human-Interactive tier).
    pub async fn clear_agent_fast_blocking(&self) -> Result<(), String> {
        self.send_cdp("Network.setBlockedURLs", json!({"urls": []}), 3000).await?;
        Ok(())
    }

    /// Freezes or activates a tab's lifecycle (`Page.setWebLifecycleState`).
    pub async fn set_lifecycle_state(&self, frozen: bool) -> Result<(), String> {
        let state = if frozen { "frozen" } else { "active" };
        self.send_cdp("Page.setWebLifecycleState", json!({"state": state}), 3000).await?;
        Ok(())
    }

    /// Queries renderer V8 heap usage in MB via `Performance.getMetrics` (for 30s leak watchdog).
    pub async fn get_js_heap_used_mb(&self) -> Result<f64, String> {
        let _ = self.send_cdp("Performance.enable", json!({}), 2000).await;
        let res = self.send_cdp("Performance.getMetrics", json!({}), 3000).await?;
        let metrics = res
            .get("metrics")
            .and_then(|m| m.as_array())
            .ok_or_else(|| "Missing metrics array".to_string())?;
        for m in metrics {
            if m.get("name").and_then(|n| n.as_str()) == Some("JSHeapUsedSize") {
                if let Some(v) = m.get("value").and_then(|x| x.as_f64()) {
                    return Ok((v / (1024.0 * 1024.0) * 100.0).round() / 100.0);
                }
            }
        }
        Err("JSHeapUsedSize metric not reported".to_string())
    }

    /// Attaches flattened sessions to cross-origin OOPIF iframes (`Target.setAutoAttach(flatten=true)`).
    pub async fn enable_oopif_flatten(&self) -> Vec<(String, String)> {
        let _ = self
            .send_cdp(
                "Target.setAutoAttach",
                json!({
                    "autoAttach": true,
                    "waitForDebuggerOnStart": false,
                    "flatten": true,
                }),
                3000,
            )
            .await;
        tokio::time::sleep(Duration::from_millis(60)).await;
        self.oopif_sessions()
    }

    /// Fetches native C++ Accessibility Tree nodes (pierces Closed Shadow DOM & OOPIFs with zero JS).
    pub async fn fetch_ax_tree_nodes(&self, session_id: Option<&str>) -> Result<Vec<Value>, String> {
        let res = self
            .send_cdp_session("Accessibility.getFullAXTree", json!({}), session_id, 8000)
            .await?;
        Ok(res
            .get("nodes")
            .and_then(|n| n.as_array())
            .cloned()
            .unwrap_or_default())
    }

    /// Scrolls a `backendDOMNodeId` into view and resolves its main-viewport center `(x, y)` via native CDP.
    /// When `session_id` belongs to a cross-origin OOPIF iframe, translates iframe-local coordinates into
    /// top-level viewport coordinates by adding the parent `<iframe>` owner box offset (`S-09`).
    pub async fn resolve_ax_node_center(
        &self,
        backend_node_id: i64,
        session_id: Option<&str>,
    ) -> Result<(f64, f64), String> {
        let mut offset_x = 0.0f64;
        let mut offset_y = 0.0f64;

        if let Some(sid) = session_id {
            // Find the parent iframe's bounding box in the top-level document and scroll it into view
            if let Ok(sub_ft) = self.send_cdp_session("Page.getFrameTree", json!({}), Some(sid), 3000).await {
                if let Some(sub_fid) = sub_ft
                    .get("frameTree")
                    .and_then(|t| t.get("frame"))
                    .and_then(|f| f.get("id"))
                    .and_then(|s| s.as_str())
                {
                    let _ = self.send_cdp("DOM.enable", json!({}), 2000).await;
                    if let Ok(owner) = self
                        .send_cdp("DOM.getFrameOwner", json!({"frameId": sub_fid}), 3000)
                        .await
                    {
                        if let Some(owner_bid) = owner.get("backendNodeId").and_then(|n| n.as_i64()) {
                            let _ = self
                                .send_cdp("DOM.scrollIntoViewIfNeeded", json!({"backendNodeId": owner_bid}), 3000)
                                .await;
                            if let Ok(obm) = self
                                .send_cdp("DOM.getBoxModel", json!({"backendNodeId": owner_bid}), 3000)
                                .await
                            {
                                if let Some(oq) = obm.get("model").and_then(|m| m.get("content")).and_then(|c| c.as_array()) {
                                    if oq.len() >= 2 {
                                        offset_x = oq[0].as_f64().unwrap_or(0.0);
                                        offset_y = oq[1].as_f64().unwrap_or(0.0);
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }

        let _ = self.send_cdp_session("DOM.enable", json!({}), session_id, 2000).await;
        let _ = self
            .send_cdp_session(
                "DOM.scrollIntoViewIfNeeded",
                json!({"backendNodeId": backend_node_id}),
                session_id,
                3000,
            )
            .await;
        let bm = self
            .send_cdp_session(
                "DOM.getBoxModel",
                json!({"backendNodeId": backend_node_id}),
                session_id,
                3000,
            )
            .await?;
        let quad = bm
            .get("model")
            .and_then(|m| m.get("content"))
            .and_then(|c| c.as_array())
            .ok_or_else(|| "Missing content quad in DOM.getBoxModel".to_string())?;
        if quad.len() < 8 {
            return Err("Invalid box model quad".to_string());
        }
        let x0 = quad[0].as_f64().unwrap_or(0.0);
        let y0 = quad[1].as_f64().unwrap_or(0.0);
        let x2 = quad[4].as_f64().unwrap_or(x0);
        let y2 = quad[5].as_f64().unwrap_or(y0);
        Ok((offset_x + (x0 + x2) / 2.0, offset_y + (y0 + y2) / 2.0))
    }

    /// Evaluates JavaScript expression via Runtime.evaluate (no blind retry for mutating JS).
    pub async fn eval_js(&self, code: &str, timeout_ms: u64) -> Result<Value, String> {
        let params = json!({
            "expression": code,
            "returnByValue": true,
            "awaitPromise": true,
            "userGesture": true,
        });

        let resp = self.send_raw_command("Runtime.evaluate", params, timeout_ms).await?;
        extract_eval_result(&resp)
    }

    /// Evaluates strictly READ-ONLY JavaScript with 1 automatic recovery retry on mid-navigation context reset.
    pub async fn eval_js_readonly(&self, code: &str, timeout_ms: u64) -> Result<Value, String> {
        match self.eval_js(code, timeout_ms).await {
            Err(e) if is_context_reset_error(&e) => {
                tokio::time::sleep(Duration::from_millis(400)).await;
                self.eval_js(code, timeout_ms).await
            }
            other => other,
        }
    }

    /// Navigate tab to a new URL reliably via window.location.href
    pub async fn navigate(&self, url: &str) -> Result<Value, String> {
        if !url.trim().to_ascii_lowercase().starts_with("http") {
            return Err("Only http(s) URLs are allowed".to_string());
        }
        let escaped = serde_json::to_string(url).unwrap_or_else(|_| "\"\"".to_string());
        let js = format!("window.location.href = {}; 'navigating'", escaped);
        self.eval_js(&js, 10000).await
    }

    #[allow(dead_code)]
    pub async fn capture_screenshot(&self) -> Result<String, String> {
        self.capture_screenshot_opts("png", false).await
    }

    pub async fn capture_screenshot_opts(&self, format: &str, full_page: bool) -> Result<String, String> {
        let fmt = match format.to_ascii_lowercase().as_str() {
            "jpg" | "jpeg" => "jpeg",
            "webp" => "webp",
            _ => "png",
        };
        let mut params = json!({
            "format": fmt,
            "fromSurface": true,
            "captureBeyondViewport": full_page,
        });
        if fmt != "png" {
            params["quality"] = json!(85);
        }
        let resp = self.send_raw_command("Page.captureScreenshot", params, 15000).await?;
        if let Some(data) = resp.get("result").and_then(|r| r.get("data")).and_then(|d| d.as_str()) {
            Ok(data.to_string())
        } else if let Some(err) = resp.get("error").and_then(|e| e.get("message")).and_then(|m| m.as_str()) {
            Err(err.to_string())
        } else {
            Err("Failed to capture screenshot data from CDP".to_string())
        }
    }
}

/// Turns a Runtime.evaluate reply into the JS value, or the CDP error / thrown exception.
pub fn extract_eval_result(resp: &Value) -> Result<Value, String> {
    if let Some(err) = resp.get("error") {
        let msg = err.get("message").and_then(|m| m.as_str()).unwrap_or("Unknown CDP error");
        return Err(msg.to_string());
    }

    let result_obj = resp.get("result").ok_or_else(|| "Missing result in CDP response".to_string())?;
    if let Some(ex) = result_obj.get("exceptionDetails") {
        let desc = ex
            .get("exception")
            .and_then(|e| e.get("description"))
            .and_then(|d| d.as_str())
            .unwrap_or("JavaScript exception thrown");
        return Err(desc.to_string());
    }

    if let Some(inner) = result_obj.get("result") {
        if let Some(val) = inner.get("value") {
            return Ok(val.clone());
        }
        if let Some(t) = inner.get("type").and_then(|s| s.as_str()) {
            if t == "undefined" {
                return Ok(Value::Null);
            }
        }
    }

    Ok(Value::Null)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn no_tab_fails_fast_and_reports_alive_false() {
        let cdp = Arc::new(
            CdpClient::connect(1, "ws://127.0.0.1:1/devtools/page/gone".to_string(), String::new())
                .await
                .unwrap(),
        );
        assert!(!cdp.is_alive(), "Offline CDP socket MUST report is_alive() == false");
        let started = std::time::Instant::now();
        let calls: Vec<_> = (0..100)
            .map(|_| {
                let cdp = Arc::clone(&cdp);
                tokio::spawn(async move { cdp.send_raw_command("Runtime.evaluate", json!({}), 60_000).await })
            })
            .collect();
        for call in calls {
            assert_eq!(call.await.unwrap(), Err(NO_TAB.to_string()));
        }
        assert!(!cdp.is_alive());
        assert!(started.elapsed() < Duration::from_secs(10), "took {:?}", started.elapsed());
    }

    #[tokio::test]
    async fn event_frame_auto_dismisses_javascript_dialog() {
        let (tx, mut rx) = mpsc::channel(8);
        let ad = AtomicBool::new(true);
        let dh = AtomicU64::new(0);
        let ep = AtomicU64::new(1);
        let cr = AtomicBool::new(false);
        let oo = std::sync::Mutex::new(HashMap::new());
        let ev = json!({
            "method": "Page.javascriptDialogOpening",
            "params": { "type": "beforeunload", "message": "Leave site?" }
        });
        handle_cdp_event_frame(&ev, &ad, &dh, &ep, &cr, &oo, &tx, None);
        let (sent_msg, _) = rx.try_recv().expect("auto-dismiss frame should be enqueued");
        assert_eq!(sent_msg["method"], "Page.handleJavaScriptDialog");
        assert_eq!(sent_msg["params"]["accept"], true);
        assert_eq!(dh.load(Ordering::Relaxed), 1);
        assert_eq!(ep.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn event_frame_bumps_epoch_on_top_nav_crash_and_oopif_detach() {
        let (tx, _rx) = mpsc::channel(8);
        let ad = AtomicBool::new(true);
        let dh = AtomicU64::new(0);
        let ep = AtomicU64::new(1);
        let cr = AtomicBool::new(false);
        let oo = std::sync::Mutex::new(HashMap::new());

        // Subframe nav must NOT invalidate top-level epoch
        let sub_nav = json!({"method": "Page.frameNavigated", "params": {"frame": {"id": "f2", "parentId": "f1"}}});
        handle_cdp_event_frame(&sub_nav, &ad, &dh, &ep, &cr, &oo, &tx, None);
        assert_eq!(ep.load(Ordering::SeqCst), 1);

        // Top-level nav bumps epoch
        let top_nav = json!({"method": "Page.frameNavigated", "params": {"frame": {"id": "f1"}}});
        handle_cdp_event_frame(&top_nav, &ad, &dh, &ep, &cr, &oo, &tx, None);
        assert_eq!(ep.load(Ordering::SeqCst), 2);

        // Renderer crash sets crashed=true and bumps epoch
        let crash = json!({"method": "Target.targetCrashed", "params": {"targetId": "t1"}});
        handle_cdp_event_frame(&crash, &ad, &dh, &ep, &cr, &oo, &tx, None);
        assert_eq!(ep.load(Ordering::SeqCst), 3);
        assert!(cr.load(Ordering::SeqCst));

        // OOPIF attach tracks sessionId; detach removes it & bumps epoch
        let att = json!({"method": "Target.attachedToTarget", "params": {"sessionId": "sid-1", "targetInfo": {"type": "iframe", "url": "https://chat.google.com"}}});
        handle_cdp_event_frame(&att, &ad, &dh, &ep, &cr, &oo, &tx, None);
        assert_eq!(oo.lock().unwrap().len(), 1);
        let det = json!({"method": "Target.detachedFromTarget", "params": {"sessionId": "sid-1"}});
        handle_cdp_event_frame(&det, &ad, &dh, &ep, &cr, &oo, &tx, None);
        assert_eq!(oo.lock().unwrap().len(), 0);
        assert_eq!(ep.load(Ordering::SeqCst), 4);
    }

    #[tokio::test]
    async fn primary_cdp_client_sends_page_enable_on_connect_and_reconnect() {
        use tokio::net::TcpListener;
        use tokio_tungstenite::accept_async;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let ws_url = format!("ws://127.0.0.1:{}/devtools/page/main", port);

        let (seen_tx, mut seen_rx) = mpsc::channel::<String>(4);
        tokio::spawn(async move {
            for _ in 0..2 {
                if let Ok((stream, _)) = listener.accept().await {
                    if let Ok(mut ws) = accept_async(stream).await {
                        if let Some(Ok(Message::Text(txt))) = ws.next().await {
                            let _ = seen_tx.send(txt).await;
                        }
                        let _ = ws.close(None).await;
                    }
                }
            }
        });

        let _client = CdpClient::connect(1, ws_url, String::new()).await.unwrap();
        let first = tokio::time::timeout(Duration::from_secs(3), seen_rx.recv())
            .await
            .unwrap()
            .expect("first connect should send Page.enable");
        let second = tokio::time::timeout(Duration::from_secs(3), seen_rx.recv())
            .await
            .unwrap()
            .expect("reconnect should re-send Page.enable");

        for raw in [first, second] {
            let v: Value = serde_json::from_str(&raw).unwrap();
            assert_eq!(v["method"], "Page.enable");
        }
    }
}
