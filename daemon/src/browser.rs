use std::collections::{BTreeMap, VecDeque};
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;
use futures_util::future::join_all;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::sync::Mutex;

use crate::cdp::CdpClient;
use crate::healer::inspect_and_clean_singleton_lock;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct WindowBounds {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub left: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub top: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub width: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub height: Option<i64>,
    #[serde(rename = "windowState", skip_serializing_if = "Option::is_none")]
    pub window_state: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct CreateWindowOpts {
    pub url: String,
    pub width: Option<i64>,
    pub height: Option<i64>,
    pub left: Option<i64>,
    pub top: Option<i64>,
    pub state: Option<String>,
    pub background: bool,
    pub isolated: bool,
    pub cascade_index: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct CreatedWindow {
    pub target: ChromeTarget,
    pub window_id: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bounds: Option<WindowBounds>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub browser_context_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChromeTarget {
    pub id: String,
    pub title: String,
    #[serde(rename = "type")]
    pub target_type: String,
    pub url: String,
    #[serde(rename = "webSocketDebuggerUrl")]
    pub websocket_debugger_url: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[allow(dead_code)]
pub struct ChromeVersion {
    #[serde(rename = "Browser")]
    pub browser: String,
    #[serde(rename = "Protocol-Version")]
    pub protocol_version: String,
    #[serde(rename = "webSocketDebuggerUrl")]
    pub web_socket_debugger_url: Option<String>,
}

pub struct BrowserManager {
    pub cdp_port: u16,
    pub profile_dir: PathBuf,
    pub initial_url: String,
    pub standard_window: bool,
    pub child_process: StdMutex<Option<Child>>,
    stderr_ring: Arc<StdMutex<VecDeque<String>>>,
    http_short: reqwest::Client,
    http_normal: reqwest::Client,
    /// Serializes window-targeted tab creation so two concurrent AIs never race on active window focus.
    window_spawn_lock: Mutex<()>,
}

impl BrowserManager {
    pub fn new(cdp_port: u16, profile_dir: PathBuf, initial_url: String, standard_window: bool) -> Self {
        let http_short = reqwest::Client::builder()
            .timeout(Duration::from_millis(500))
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        let http_normal = reqwest::Client::builder()
            .timeout(Duration::from_secs(2))
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        Self {
            cdp_port,
            profile_dir,
            initial_url,
            standard_window,
            child_process: StdMutex::new(None),
            stderr_ring: Arc::new(StdMutex::new(VecDeque::with_capacity(128))),
            http_short,
            http_normal,
            window_spawn_lock: Mutex::new(()),
        }
    }

    pub fn stderr_tail(&self, max_lines: usize) -> Vec<String> {
        self.stderr_ring
            .lock()
            .map(|q| q.iter().rev().take(max_lines).rev().cloned().collect())
            .unwrap_or_default()
    }

    /// Check if Chrome with CDP is already active on cdp_port.
    pub async fn is_running(&self) -> bool {
        self.version_info().await.is_ok()
    }

    /// Returns Chrome version metadata from `/json/version` using a shared HTTP pool.
    pub async fn version_info(&self) -> Result<ChromeVersion, String> {
        let url = format!("http://127.0.0.1:{}/json/version", self.cdp_port);
        let resp = self.http_short.get(&url).send().await.map_err(|e| e.to_string())?;
        resp.json::<ChromeVersion>().await.map_err(|e| e.to_string())
    }

    /// Locate Google Chrome, Brave, Edge, or Chromium on macOS, Linux, or Windows
    pub fn find_chrome_binary() -> Result<PathBuf, String> {
        if let Ok(custom) = std::env::var("STATION_CHROME_BIN") {
            let p = PathBuf::from(custom.trim());
            if !custom.trim().is_empty() && p.exists() {
                return Ok(p);
            }
        }

        #[cfg(windows)]
        {
            let mut candidates: Vec<PathBuf> = Vec::new();
            let env_roots = [
                std::env::var("PROGRAMFILES").ok(),
                std::env::var("PROGRAMFILES(X86)").ok(),
                std::env::var("LOCALAPPDATA").ok(),
            ];
            let rel_paths = [
                r"Google\Chrome\Application\chrome.exe",
                r"BraveSoftware\Brave-Browser\Application\brave.exe",
                r"Microsoft\Edge\Application\msedge.exe",
                r"Chromium\Application\chrome.exe",
            ];
            for root in env_roots.into_iter().flatten() {
                let base = PathBuf::from(root);
                for rel in rel_paths {
                    candidates.push(base.join(rel));
                }
            }
            for path in candidates {
                if path.exists() {
                    return Ok(path);
                }
            }
            return Err("No supported Chrome/Brave/Edge browser found. Install Google Chrome or set STATION_CHROME_BIN.".to_string());
        }

        #[cfg(not(windows))]
        {
            let candidate_paths = [
                "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
                "/Applications/Brave Browser.app/Contents/MacOS/Brave Browser",
                "/Applications/Arc.app/Contents/MacOS/Arc",
                "/Applications/Chromium.app/Contents/MacOS/Chromium",
                "/usr/bin/google-chrome",
                "/usr/bin/google-chrome-stable",
                "/usr/bin/chromium",
                "/usr/bin/chromium-browser",
            ];

            for path_str in candidate_paths {
                let path = Path::new(path_str);
                if path.exists() {
                    return Ok(path.to_path_buf());
                }
            }

            Err("No supported Chrome/Chromium browser found. Please install Google Chrome.".to_string())
        }
    }

    /// Spawns Chrome in dedicated minimalist App mode (or standard window) with isolated profile,
    /// Spike 0B anti-throttle flags, SingletonLock inspection, and captured stderr ring buffer.
    pub async fn ensure_browser_running(&self) -> Result<(), String> {
        if self.is_running().await {
            println!("  \x1b[32m✔\x1b[0m Attached to existing Chrome instance on CDP port {}", self.cdp_port);
            return Ok(());
        }

        // Never kill an active user Chrome holding SingletonLock without --remote-debugging-port
        if inspect_and_clean_singleton_lock(&self.profile_dir) {
            return Err(
                "ROGUE_CHROME_NO_CDP: profile SingletonLock is held by a live Chrome process without CDP port"
                    .to_string(),
            );
        }

        let chrome_bin = Self::find_chrome_binary()?;
        std::fs::create_dir_all(&self.profile_dir)
            .map_err(|e| format!("Failed to create profile dir: {}", e))?;

        let mode_desc = if self.standard_window { "Standard Window (Multi-tab)" } else { "Minimalist App Frame" };
        println!("  \x1b[36mℹ\x1b[0m Spawning Universal Browser ({}) -> {}", mode_desc, self.initial_url);
        println!("  \x1b[36mℹ\x1b[0m Isolated Profile: {}", self.profile_dir.display());

        let mut cmd = Command::new(&chrome_bin);
        if self.standard_window {
            cmd.arg(&self.initial_url);
        } else {
            cmd.arg(format!("--app={}", self.initial_url));
        }

        let mut child = cmd
            .arg(format!("--user-data-dir={}", self.profile_dir.display()))
            .arg(format!("--remote-debugging-port={}", self.cdp_port))
            .arg("--remote-allow-origins=http://127.0.0.1")
            .arg("--no-first-run")
            .arg("--no-default-browser-check")
            .arg("--disable-features=Translate")
            // Spike 0B verified GO: eliminates 5s background-tab timer & DataTransfer freeze with navigator.webdriver=false
            .arg("--disable-background-timer-throttling")
            .arg("--disable-renderer-backgrounding")
            .arg("--disable-backgrounding-occluded-windows")
            .arg("--window-size=1280,920")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| format!("Failed to launch Chrome: {}", e))?;

        if let Some(stderr) = child.stderr.take() {
            let ring = Arc::clone(&self.stderr_ring);
            std::thread::spawn(move || {
                let reader = BufReader::new(stderr);
                for line in reader.lines().map_while(Result::ok) {
                    if let Ok(mut q) = ring.lock() {
                        if q.len() >= 128 {
                            q.pop_front();
                        }
                        q.push_back(line.chars().take(300).collect());
                    }
                }
            });
        }

        if let Ok(mut guard) = self.child_process.lock() {
            *guard = Some(child);
        }

        // Wait for CDP endpoint to become ready
        let start = std::time::Instant::now();
        while start.elapsed() < Duration::from_secs(12) {
            if self.is_running().await {
                println!("  \x1b[32m✔\x1b[0m Browser started & CDP online!");
                return Ok(());
            }
            tokio::time::sleep(Duration::from_millis(150)).await;
        }

        Err("Timed out waiting for Chrome CDP port to become active.".to_string())
    }

    /// Fetches all active page targets using the shared HTTP client.
    pub async fn get_all_targets(&self) -> Result<Vec<ChromeTarget>, String> {
        let url = format!("http://127.0.0.1:{}/json/list", self.cdp_port);
        let resp = self
            .http_normal
            .get(&url)
            .send()
            .await
            .map_err(|e| format!("Failed to query targets from CDP: {}", e))?;

        let targets: Vec<ChromeTarget> = resp
            .json()
            .await
            .map_err(|e| format!("Failed to parse targets: {}", e))?;

        Ok(targets.into_iter().filter(|t| t.target_type == "page").collect())
    }

    /// Resolves target dynamically by session name or URL pattern (used at daemon startup)
    pub async fn resolve_target(
        &self,
        session: Option<&str>,
        url_pattern: Option<&str>,
    ) -> Result<ChromeTarget, String> {
        let targets = self.get_all_targets().await?;

        if let Some(pat) = url_pattern {
            if !pat.is_empty() && pat != "about:blank" {
                for target in &targets {
                    if target.url.contains(pat) && target.websocket_debugger_url.is_some() {
                        return Ok(target.clone());
                    }
                }
            }
        }

        if let Some(s) = session {
            let pat = session_pattern(s);
            for target in &targets {
                if target.url.contains(&pat) && target.websocket_debugger_url.is_some() {
                    return Ok(target.clone());
                }
            }
        }

        for target in &targets {
            if (target.url.contains("accounts.google.com") || target.url.contains("login") || target.url.contains("auth"))
                && target.websocket_debugger_url.is_some()
            {
                return Ok(target.clone());
            }
        }

        if let Some(target) = targets.into_iter().find(|t| t.websocket_debugger_url.is_some()) {
            return Ok(target);
        }

        Err("No active browser tab found. Use /navigate or open a website.".to_string())
    }

    /// Resolves a tab strictly by exact `target_id` or `session` alias/host substring.
    pub async fn resolve_strict_target(
        &self,
        target_id: Option<&str>,
        session: Option<&str>,
    ) -> Result<ChromeTarget, String> {
        let targets = self.get_all_targets().await?;
        if let Some(tid) = target_id.filter(|s| !s.trim().is_empty()) {
            return targets
                .into_iter()
                .find(|t| t.id == tid && t.websocket_debugger_url.is_some())
                .ok_or_else(|| format!("No open tab with target_id '{}'. List tabs with GET /tabs.", tid));
        }
        if let Some(s) = session.filter(|s| !s.trim().is_empty()) {
            // Also allow passing a target_id directly inside `session` if it matches an exact tab id
            if let Some(exact) = targets.iter().find(|t| t.id == s && t.websocket_debugger_url.is_some()) {
                return Ok(exact.clone());
            }
            let pat = session_pattern(s);
            return targets
                .into_iter()
                .find(|t| t.url.to_lowercase().contains(&pat) && t.websocket_debugger_url.is_some())
                .ok_or_else(|| format!("No tab open for session '{}'. Open one with POST /tabs/new", s));
        }
        Err("Neither target_id nor session provided".to_string())
    }

    /// Opens a new tab with given URL (optionally in the background without stealing focus).
    pub async fn create_tab_opts(
        &self,
        url: &str,
        background: bool,
        cdp: Option<&CdpClient>,
    ) -> Result<ChromeTarget, String> {
        if background {
            if let Some(client) = cdp {
                if let Ok(res) = client
                    .send_cdp("Target.createTarget", json!({ "url": url, "background": true }), 5000)
                    .await
                {
                    if let Some(tid) = res.get("targetId").and_then(|s| s.as_str()) {
                        return Ok(self.wait_for_target(tid, url).await);
                    }
                }
            }
        }
        self.create_tab(url).await
    }

    /// Waits briefly for Chrome `/json/list` to publish a newly created target ID.
    async fn wait_for_target(&self, tid: &str, fallback_url: &str) -> ChromeTarget {
        for delay_ms in [50u64, 80, 120] {
            tokio::time::sleep(Duration::from_millis(delay_ms)).await;
            if let Ok(targets) = self.get_all_targets().await {
                if let Some(found) = targets.into_iter().find(|t| t.id == tid) {
                    return found;
                }
            }
        }
        ChromeTarget {
            id: tid.to_string(),
            title: String::new(),
            target_type: "page".to_string(),
            url: fallback_url.to_string(),
            websocket_debugger_url: Some(format!("ws://127.0.0.1:{}/devtools/page/{}", self.cdp_port, tid)),
        }
    }

    /// Queries the Chrome window ID and bounds owning `target_id` via browser-level CDP.
    pub async fn get_window_for_target(
        &self,
        browser_cdp: &CdpClient,
        target_id: &str,
    ) -> Result<(i64, WindowBounds), String> {
        let res = browser_cdp
            .send_cdp(
                "Browser.getWindowForTarget",
                json!({ "targetId": target_id }),
                5000,
            )
            .await?;
        let window_id = res
            .get("windowId")
            .and_then(|v| v.as_i64())
            .ok_or_else(|| format!("Browser.getWindowForTarget missing windowId for {}", target_id))?;
        let bounds: WindowBounds = res
            .get("bounds")
            .and_then(|b| serde_json::from_value(b.clone()).ok())
            .unwrap_or_default();
        Ok((window_id, bounds))
    }

    /// Updates bounds/state (left, top, width, height, windowState) of a Chrome window.
    pub async fn set_window_bounds(
        &self,
        browser_cdp: &CdpClient,
        window_id: i64,
        left: Option<i64>,
        top: Option<i64>,
        width: Option<i64>,
        height: Option<i64>,
        state: Option<&str>,
    ) -> Result<WindowBounds, String> {
        let mut bounds_obj = serde_json::Map::new();
        if let Some(st) = state.filter(|s| !s.trim().is_empty()) {
            let norm = st.trim().to_ascii_lowercase();
            if !matches!(norm.as_str(), "normal" | "minimized" | "maximized" | "fullscreen") {
                return Err(format!(
                    "Invalid window state '{}'. Expected normal, minimized, maximized, or fullscreen.",
                    st
                ));
            }
            bounds_obj.insert("windowState".to_string(), json!(norm));
            // Chrome rejects left/top/width/height when windowState != "normal"
            if norm == "normal" {
                if let Some(v) = left { bounds_obj.insert("left".to_string(), json!(v)); }
                if let Some(v) = top { bounds_obj.insert("top".to_string(), json!(v)); }
                if let Some(v) = width { bounds_obj.insert("width".to_string(), json!(v)); }
                if let Some(v) = height { bounds_obj.insert("height".to_string(), json!(v)); }
            }
        } else {
            if let Some(v) = left { bounds_obj.insert("left".to_string(), json!(v)); }
            if let Some(v) = top { bounds_obj.insert("top".to_string(), json!(v)); }
            if let Some(v) = width { bounds_obj.insert("width".to_string(), json!(v)); }
            if let Some(v) = height { bounds_obj.insert("height".to_string(), json!(v)); }
        }
        if bounds_obj.is_empty() {
            return Err("No window bounds fields provided".to_string());
        }
        browser_cdp
            .send_cdp(
                "Browser.setWindowBounds",
                json!({
                    "windowId": window_id,
                    "bounds": Value::Object(bounds_obj.clone()),
                }),
                5000,
            )
            .await?;
        let res = browser_cdp
            .send_cdp("Browser.getWindowBounds", json!({ "windowId": window_id }), 5000)
            .await
            .ok();
        Ok(res
            .and_then(|r| r.get("bounds").cloned())
            .and_then(|b| serde_json::from_value(b).ok())
            .unwrap_or_else(|| serde_json::from_value(Value::Object(bounds_obj)).unwrap_or_default()))
    }

    /// Spawns a brand-new real Chrome window in the same authenticated profile
    /// (or an isolated incognito `BrowserContext` when `opts.isolated == true`).
    pub async fn create_window(
        &self,
        browser_cdp: &CdpClient,
        opts: CreateWindowOpts,
    ) -> Result<CreatedWindow, String> {
        let mut browser_context_id: Option<String> = None;
        if opts.isolated {
            let ctx = browser_cdp
                .send_cdp(
                    "Target.createBrowserContext",
                    json!({ "disposeOnDetach": false }),
                    5000,
                )
                .await?;
            let cid = ctx
                .get("browserContextId")
                .and_then(|v| v.as_str())
                .ok_or_else(|| "Target.createBrowserContext did not return browserContextId".to_string())?;
            browser_context_id = Some(cid.to_string());
        }

        let width = opts.width.unwrap_or(1240).clamp(400, 3840);
        let height = opts.height.unwrap_or(860).clamp(320, 2160);
        let mut params = json!({
            "url": opts.url,
            "newWindow": true,
            "background": opts.background,
            "width": width,
            "height": height,
        });
        if let Some(ref cid) = browser_context_id {
            params["browserContextId"] = json!(cid);
        }

        let res = match browser_cdp.send_cdp("Target.createTarget", params, 8000).await {
            Ok(v) => v,
            Err(e) => {
                if let Some(ref cid) = browser_context_id {
                    let _ = self.dispose_browser_context(browser_cdp, cid).await;
                }
                return Err(e);
            }
        };

        let tid = res
            .get("targetId")
            .and_then(|s| s.as_str())
            .ok_or_else(|| "Target.createTarget did not return targetId".to_string())?;

        let target = self.wait_for_target(tid, &opts.url).await;

        let (window_id, mut bounds) = match self.get_window_for_target(browser_cdp, tid).await {
            Ok((wid, b)) => (Some(wid), Some(b)),
            Err(_) => (None, None),
        };

        if let Some(wid) = window_id {
            // Cascade new windows slightly when caller didn't pass explicit coordinates so multi-AI windows stay visible side by side.
            let cascade_step = (opts.cascade_index % 6) as i64;
            let desired_left = opts.left.or_else(|| Some(60 + cascade_step * 56));
            let desired_top = opts.top.or_else(|| Some(56 + cascade_step * 40));
            if let Ok(updated) = self
                .set_window_bounds(
                    browser_cdp,
                    wid,
                    desired_left,
                    desired_top,
                    Some(width),
                    Some(height),
                    opts.state.as_deref(),
                )
                .await
            {
                bounds = Some(updated);
            }
        }

        Ok(CreatedWindow {
            target,
            window_id,
            bounds,
            browser_context_id,
        })
    }

    /// Opens a new tab inside a specific Chrome `window_id` (serialized to prevent cross-window races).
    pub async fn create_tab_in_window(
        &self,
        browser_cdp: &CdpClient,
        window_id: i64,
        url: &str,
        background: bool,
    ) -> Result<ChromeTarget, String> {
        let _guard = self.window_spawn_lock.lock().await;
        let windows = self.list_windows(browser_cdp).await?;
        let anchor = windows
            .into_iter()
            .find(|(wid, _, _)| *wid == window_id)
            .and_then(|(_, _, tabs)| tabs.into_iter().next())
            .ok_or_else(|| format!("No open Chrome window with window_id {}", window_id))?;

        // Focus a tab in the target window so Chrome attaches the new target to that window.
        let _ = browser_cdp
            .send_cdp("Target.activateTarget", json!({ "targetId": anchor.id }), 3000)
            .await;

        let res = browser_cdp
            .send_cdp(
                "Target.createTarget",
                json!({
                    "url": url,
                    "newWindow": false,
                    "background": background,
                }),
                6000,
            )
            .await?;
        let tid = res
            .get("targetId")
            .and_then(|s| s.as_str())
            .ok_or_else(|| "Target.createTarget did not return targetId".to_string())?;
        Ok(self.wait_for_target(tid, url).await)
    }

    /// Groups all currently open page targets by their Chrome `windowId` and bounds.
    pub async fn list_windows(
        &self,
        browser_cdp: &CdpClient,
    ) -> Result<Vec<(i64, WindowBounds, Vec<ChromeTarget>)>, String> {
        let targets = self.get_all_targets().await?;
        let lookups = join_all(targets.iter().map(|t| async move {
            let info = self.get_window_for_target(browser_cdp, &t.id).await.ok();
            (t.clone(), info)
        }))
        .await;

        let mut grouped: BTreeMap<i64, (WindowBounds, Vec<ChromeTarget>)> = BTreeMap::new();
        for (target, info) in lookups {
            if let Some((wid, bounds)) = info {
                let entry = grouped.entry(wid).or_insert_with(|| (bounds, Vec::new()));
                entry.1.push(target);
            }
        }
        Ok(grouped
            .into_iter()
            .map(|(wid, (bounds, tabs))| (wid, bounds, tabs))
            .collect())
    }

    /// Disposes an isolated incognito `BrowserContext` created by `/windows/new?isolated=true`.
    pub async fn dispose_browser_context(
        &self,
        browser_cdp: &CdpClient,
        browser_context_id: &str,
    ) -> Result<(), String> {
        browser_cdp
            .send_cdp(
                "Target.disposeBrowserContext",
                json!({ "browserContextId": browser_context_id }),
                5000,
            )
            .await?;
        Ok(())
    }

    /// Opens a new foreground tab with given URL
    pub async fn create_tab(&self, url: &str) -> Result<ChromeTarget, String> {
        let endpoint = format!("http://127.0.0.1:{}/json/new?{}", self.cdp_port, escape_query(url));
        let client = reqwest::Client::new();
        let resp = client.put(&endpoint).send().await
            .map_err(|e| format!("Failed to create tab: {}", e))?;

        let target: ChromeTarget = resp.json().await
            .map_err(|e| format!("Failed to parse new tab target: {}", e))?;

        Ok(target)
    }

    /// Brings tab to focus
    pub async fn activate_tab(&self, target_id: &str) -> Result<(), String> {
        let endpoint = format!("http://127.0.0.1:{}/json/activate/{}", self.cdp_port, target_id);
        let client = reqwest::Client::new();
        client.get(&endpoint).send().await.map_err(|e| e.to_string())?;
        Ok(())
    }

    /// Closes tab
    pub async fn close_tab(&self, target_id: &str) -> Result<(), String> {
        let endpoint = format!("http://127.0.0.1:{}/json/close/{}", self.cdp_port, target_id);
        let client = reqwest::Client::new();
        client.get(&endpoint).send().await.map_err(|e| e.to_string())?;
        Ok(())
    }
}

/// Maps a session name to the URL substring of its tab ("instagram" -> "instagram.com").
pub fn session_pattern(s: &str) -> String {
    let lower = s.trim().to_lowercase();
    match lower.as_str() {
        "gemini" => "gemini.google.com",
        "claude" => "claude.ai",
        "chatgpt" | "openai" => "chatgpt.com",
        "perplexity" => "perplexity.ai",
        "colab" => "colab.research.google.com",
        "meta" => "facebook.com/ads/library",
        "facebook" | "fb" => "facebook.com",
        "x" | "twitter" => "x.com",
        "youtube" => "youtube.com",
        "instagram" => "instagram.com",
        "tiktok" => "tiktok.com",
        "github" => "github.com",
        "reddit" => "reddit.com",
        "linkedin" => "linkedin.com",
        "indeed" => "indeed.",
        "wellfound" | "angellist" => "wellfound.com",
        "avito" => "avito.ma",
        "mubawab" => "mubawab.ma",
        other => other,
    }
    .to_string()
}

/// Percent-encodes every byte that is not an unreserved URL character.
fn escape_query(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => (b as char).to_string(),
            _ => format!("%{:02X}", b),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::{escape_query, session_pattern};

    #[test]
    fn escape_query_keeps_nothing_chrome_would_split_on() {
        assert_eq!(escape_query("https://a.ma/x?p=1&q=é#f"), "https%3A%2F%2Fa.ma%2Fx%3Fp%3D1%26q%3D%C3%A9%23f");
    }

    #[test]
    fn session_pattern_maps_aliases() {
        assert_eq!(session_pattern("instagram"), "instagram.com");
        assert_eq!(session_pattern("Gemini"), "gemini.google.com");
        assert_eq!(session_pattern("linkedin"), "linkedin.com");
        assert_eq!(session_pattern("example.org"), "example.org");
    }
}
