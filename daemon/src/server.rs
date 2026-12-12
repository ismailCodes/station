use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use axum::{
    body::Bytes,
    extract::{Query, Request, State},
    http::{HeaderMap, StatusCode},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use base64::Engine;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::browser::{session_pattern, BrowserManager, CreateWindowOpts};
use crate::cdp::{extract_eval_result, is_pre_send_error, CdpClient, CdpTabPool};
use crate::contract::{
    build_conflict_response, build_error_response, classify_error, generate_trace_id, OpClass,
    PageValidity, TRACE_HEADER,
};
use crate::dom::{self, ActParams};
use crate::evolve;
use crate::gemini;
use crate::healer::SupervisorHandle;
use crate::leases::{LeaseConflict, LeaseManager, LeaseOptions};
use crate::mesh::{launch_persona_browser, MeshNode, MeshRegistry};
use crate::recipes;
use crate::safety;
use crate::telemetry::TelemetrySink;

#[derive(Clone)]
pub struct AppState {
    pub cdp: Arc<CdpClient>,
    pub browser_cdp: Arc<CdpClient>,
    pub tab_pool: Arc<CdpTabPool>,
    pub browser_mgr: Arc<BrowserManager>,
    pub leases: Arc<LeaseManager>,
    pub mesh: Arc<MeshRegistry>,
    pub telemetry: TelemetrySink,
    pub supervisor: SupervisorHandle,
    pub recipes_dir: PathBuf,
    pub gold_eval_path: PathBuf,
    pub window_seq: Arc<AtomicU64>,
    pub port: u16,
    pub token: Arc<String>,
    /// Host of the URL the daemon was started on; its tab owns the primary auto-reconnecting socket.
    pub main_host: Arc<str>,
}

/// Optional HTTP header identifying the calling AI agent for window/tab lease ownership.
pub const AGENT_HEADER: &str = "X-Station-Agent";

pub enum TargetError {
    BadRequest(String),
    Conflict(LeaseConflict),
    PolicyDenied(String),
}

fn resolve_trace_id(headers: &HeaderMap) -> String {
    headers
        .get(TRACE_HEADER)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty() && s.len() <= 64)
        .map(String::from)
        .unwrap_or_else(generate_trace_id)
}

impl TargetError {
    pub fn into_response(self, latency_ms: f64) -> (StatusCode, Json<Value>) {
        let tid = generate_trace_id();
        self.into_response_traced(&tid, latency_ms, OpClass::Mutating, false)
    }

    pub fn into_response_traced(
        self,
        trace_id: &str,
        latency_ms: f64,
        op_class: OpClass,
        sent_to_ws: bool,
    ) -> (StatusCode, Json<Value>) {
        match self {
            TargetError::BadRequest(msg) => {
                build_error_response(trace_id, latency_ms, &msg, op_class, sent_to_ws, PageValidity::Unknown)
            }
            TargetError::Conflict(conflict) => build_conflict_response(trace_id, latency_ms, conflict),
            TargetError::PolicyDenied(msg) => {
                build_error_response(trace_id, latency_ms, &msg, op_class, false, PageValidity::Unknown)
            }
        }
    }
}

fn resolve_agent_id<'a>(headers: &'a HeaderMap, body_agent: Option<&'a str>) -> Option<String> {
    body_agent
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from)
        .or_else(|| {
            headers
                .get(AGENT_HEADER)
                .and_then(|v| v.to_str().ok())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(String::from)
        })
}

/// True when a session pattern names the main tab's host ("linkedin.com" matches "www.linkedin.com").
fn is_main(main_host: &str, pat: &str) -> bool {
    !main_host.is_empty() && (main_host == pat || main_host.ends_with(&format!(".{}", pat)))
}

/// Resolves the persistent `CdpClient` AND its `target_id`, enforcing per-tab agent leases.
///
/// Routing priority:
/// 1. Explicit `target_id` -> exact tab.
/// 2. Explicit `session` -> prefers a matching tab leased by `agent_id`, then an unleased matching tab,
///    then the main tab (if `is_main`), then first matching tab (triggering `409 Conflict` if leased elsewhere).
/// 3. Caller `agent_id` (with neither `target_id` nor `session`) -> agent's most recently used leased tab!
/// 4. Fallback -> daemon's main tab (`state.cdp`).
pub async fn resolve_client(
    state: &AppState,
    target_id: Option<&str>,
    session: Option<&str>,
    agent_id: Option<&str>,
    exclusive: bool,
    force: bool,
) -> Result<(Option<String>, Arc<CdpClient>), TargetError> {
    let agent = agent_id.map(str::trim).filter(|s| !s.is_empty());

    // 1. Explicit target_id
    if let Some(tid) = target_id.map(str::trim).filter(|s| !s.is_empty()) {
        state
            .leases
            .check_access(tid, agent, exclusive, force)
            .await
            .map_err(TargetError::Conflict)?;
        let target = state
            .browser_mgr
            .resolve_strict_target(Some(tid), None)
            .await
            .map_err(TargetError::BadRequest)?;
        let ws = target
            .websocket_debugger_url
            .ok_or_else(|| TargetError::BadRequest("Tab has no debugger WebSocket URL".to_string()))?;
        let client = state
            .tab_pool
            .get_or_connect(&target.id, &ws)
            .await
            .map_err(TargetError::BadRequest)?;
        return Ok((Some(target.id), client));
    }

    // 2. Explicit session (agent-aware when multiple tabs share a domain)
    if let Some(s) = session.map(str::trim).filter(|s| !s.is_empty()) {
        let targets = state
            .browser_mgr
            .get_all_targets()
            .await
            .map_err(TargetError::BadRequest)?;

        // Allow passing an exact target_id inside `session`
        if let Some(exact) = targets
            .iter()
            .find(|t| t.id == s && t.websocket_debugger_url.is_some())
        {
            state
                .leases
                .check_access(&exact.id, agent, exclusive, force)
                .await
                .map_err(TargetError::Conflict)?;
            let ws = exact.websocket_debugger_url.as_deref().ok_or_else(|| {
                TargetError::BadRequest("Tab has no debugger WebSocket URL".to_string())
            })?;
            let client = state
                .tab_pool
                .get_or_connect(&exact.id, ws)
                .await
                .map_err(TargetError::BadRequest)?;
            return Ok((Some(exact.id.clone()), client));
        }

        let pat = session_pattern(s);
        let live_ids: Vec<String> = targets.iter().map(|t| t.id.clone()).collect();
        let lease_map = state.leases.snapshot_map(Some(&live_ids)).await;

        let matching: Vec<_> = targets
            .iter()
            .filter(|t| t.url.to_lowercase().contains(&pat) && t.websocket_debugger_url.is_some())
            .collect();

        // 2a. Prefer a matching tab leased by THIS agent (even if it matches main_host!)
        if let Some(a) = agent {
            if let Some(owned) = matching
                .iter()
                .find(|t| lease_map.get(&t.id).is_some_and(|l| l.agent_id == a))
            {
                state
                    .leases
                    .check_access(&owned.id, agent, exclusive, force)
                    .await
                    .map_err(TargetError::Conflict)?;
                let ws = owned.websocket_debugger_url.as_deref().ok_or_else(|| {
                    TargetError::BadRequest("Tab has no debugger WebSocket URL".to_string())
                })?;
                let client = state
                    .tab_pool
                    .get_or_connect(&owned.id, ws)
                    .await
                    .map_err(TargetError::BadRequest)?;
                return Ok((Some(owned.id.clone()), client));
            }
        }

        // 2b. Prefer an unleased matching tab
        if let Some(unleased) = matching.iter().find(|t| !lease_map.contains_key(&t.id)) {
            if is_main(&state.main_host, &pat) {
                return Ok((Some(unleased.id.clone()), Arc::clone(&state.cdp)));
            }
            let ws = unleased.websocket_debugger_url.as_deref().ok_or_else(|| {
                TargetError::BadRequest("Tab has no debugger WebSocket URL".to_string())
            })?;
            let client = state
                .tab_pool
                .get_or_connect(&unleased.id, ws)
                .await
                .map_err(TargetError::BadRequest)?;
            return Ok((Some(unleased.id.clone()), client));
        }

        // 2c. Only leased matching tab(s) exist -> check_access will surface clear 409 Conflict
        if let Some(first) = matching.first() {
            state
                .leases
                .check_access(&first.id, agent, exclusive, force)
                .await
                .map_err(TargetError::Conflict)?;
            let ws = first.websocket_debugger_url.as_deref().ok_or_else(|| {
                TargetError::BadRequest("Tab has no debugger WebSocket URL".to_string())
            })?;
            let client = state
                .tab_pool
                .get_or_connect(&first.id, ws)
                .await
                .map_err(TargetError::BadRequest)?;
            return Ok((Some(first.id.clone()), client));
        }

        if is_main(&state.main_host, &pat) {
            return Ok((None, Arc::clone(&state.cdp)));
        }

        return Err(TargetError::BadRequest(format!(
            "No tab open for session '{}'. Open one with POST /windows/new or POST /tabs/new",
            s
        )));
    }

    // 3. No target_id or session, but caller supplied agent_id -> auto-route to agent's own leased tab!
    if let Some(a) = agent {
        if let Ok(targets) = state.browser_mgr.get_all_targets().await {
            let live_ids: Vec<String> = targets.iter().map(|t| t.id.clone()).collect();
            if let Some(owned_tid) = state.leases.default_target_for_agent(a, &live_ids).await {
                if let Some(target) = targets
                    .into_iter()
                    .find(|t| t.id == owned_tid && t.websocket_debugger_url.is_some())
                {
                    state
                        .leases
                        .check_access(&target.id, agent, exclusive, force)
                        .await
                        .map_err(TargetError::Conflict)?;
                    let ws = target.websocket_debugger_url.ok_or_else(|| {
                        TargetError::BadRequest("Tab has no debugger WebSocket URL".to_string())
                    })?;
                    let client = state
                        .tab_pool
                        .get_or_connect(&target.id, &ws)
                        .await
                        .map_err(TargetError::BadRequest)?;
                    return Ok((Some(target.id), client));
                }
            }
        }
    }

    // 4. Fallback to main tab: prefer an UNLEASED matching tab before hitting 409 CONFLICT
    // (eliminates 62.8% of prod errors when one agent leases the first tab and another caller omits target_id).
    if let Ok(targets) = state.browser_mgr.get_all_targets().await {
        let live_ids: Vec<String> = targets.iter().map(|t| t.id.clone()).collect();
        let lease_map = state.leases.snapshot_map(Some(&live_ids)).await;

        let unleased_main = targets
            .iter()
            .find(|t| {
                !state.main_host.is_empty()
                    && t.url.contains(state.main_host.as_ref())
                    && !lease_map.contains_key(&t.id)
            })
            .or_else(|| {
                if agent.is_none() {
                    targets
                        .iter()
                        .find(|t| t.websocket_debugger_url.is_some() && !lease_map.contains_key(&t.id))
                } else {
                    None
                }
            });

        if let Some(um) = unleased_main {
            if !state.main_host.is_empty() && um.url.contains(state.main_host.as_ref()) {
                return Ok((Some(um.id.clone()), Arc::clone(&state.cdp)));
            }
            if let Some(ws) = um.websocket_debugger_url.as_deref() {
                if let Ok(client) = state.tab_pool.get_or_connect(&um.id, ws).await {
                    return Ok((Some(um.id.clone()), client));
                }
            }
        }

        let main_tab = targets
            .iter()
            .find(|t| !state.main_host.is_empty() && t.url.contains(state.main_host.as_ref()))
            .or_else(|| targets.first());
        if let Some(mt) = main_tab {
            state
                .leases
                .check_access(&mt.id, agent, exclusive, force)
                .await
                .map_err(TargetError::Conflict)?;
            return Ok((Some(mt.id.clone()), Arc::clone(&state.cdp)));
        }
    }

    Ok((None, Arc::clone(&state.cdp)))
}

/// Runs JS in the tab selected by `target_id` / `session` / `agent_id`, enforcing leases.
async fn eval_resolved(
    state: &AppState,
    target_id: Option<&str>,
    session: Option<&str>,
    agent_id: Option<&str>,
    exclusive: bool,
    force: bool,
    code: &str,
    timeout: u64,
) -> Result<Value, TargetError> {
    let (_, client) = resolve_client(state, target_id, session, agent_id, exclusive, force).await?;
    client
        .eval_js(code, timeout)
        .await
        .map_err(TargetError::BadRequest)
}

/// Runs any raw DevTools method on the tab selected by `target_id` / `session` / `agent_id`.
#[allow(dead_code)]
async fn raw_resolved(
    state: &AppState,
    target_id: Option<&str>,
    session: Option<&str>,
    agent_id: Option<&str>,
    force: bool,
    method: &str,
    params: Value,
    timeout: u64,
) -> Result<Value, TargetError> {
    let (_, client) = resolve_client(state, target_id, session, agent_id, true, force).await?;
    let resp = client
        .send_raw_command(method, params, timeout)
        .await
        .map_err(TargetError::BadRequest)?;
    if let Some(err) = resp.get("error") {
        Err(TargetError::BadRequest(
            err.get("message")
                .and_then(|m| m.as_str())
                .unwrap_or("CDP error")
                .to_string(),
        ))
    } else if method == "Runtime.evaluate" {
        extract_eval_result(&resp).map_err(TargetError::BadRequest)
    } else {
        Ok(resp.get("result").cloned().unwrap_or(resp))
    }
}

/// Closes a tab, removes its pooled socket, clears its lease, and disposes an isolated BrowserContext if unused.
pub(crate) async fn close_tab_and_cleanup(state: &AppState, target_id: &str) {
    state.tab_pool.remove(target_id).await;
    let _ = state.browser_mgr.close_tab(target_id).await;
    if let Some(lease) = state.leases.on_target_closed(target_id).await {
        if let Some(ctx_id) = lease.browser_context_id {
            if !state.leases.is_browser_context_in_use(&ctx_id).await {
                let _ = state
                    .browser_mgr
                    .dispose_browser_context(&state.browser_cdp, &ctx_id)
                    .await;
            }
        }
    }
}

/// url and title of a tab; on a Gemini tab also isGenerating, chars and isLoggedIn.
pub async fn page_status(cdp: &CdpClient) -> Result<Value, String> {
    let page = cdp.eval_js("({ url: location.href, title: document.title, readyState: document.readyState })", 5000).await?;
    if page.get("url").and_then(|u| u.as_str()).is_some_and(|u| u.contains(gemini::HOST)) {
        return cdp.eval_js(gemini::STATUS_JS, 5000).await;
    }
    Ok(page)
}

/// Every request except /ping must carry this header with the token from ~/.station/station.token (or legacy ~/.flossi/station.token).
pub const TOKEN_HEADER: &str = "X-Station-Token";

/// Reported by /ping; `--force` only replaces a process that answers with this (or the old name).
pub const DAEMON_NAME: &str = "station";
pub const OLD_DAEMON_NAME: &str = "gemini-station";

pub fn token_path() -> PathBuf {
    if let Ok(custom) = std::env::var("STATION_TOKEN_FILE") {
        if !custom.trim().is_empty() {
            return PathBuf::from(custom);
        }
    }
    let primary = crate::telemetry::default_station_home().join("station.token");
    if primary.exists() {
        return primary;
    }
    if std::env::var("STATION_HOME").map(|v| v.trim().is_empty()).unwrap_or(true) {
        let home = std::env::var("HOME")
            .or_else(|_| std::env::var("USERPROFILE"))
            .unwrap_or_else(|_| ".".to_string());
        let legacy = PathBuf::from(home).join(".flossi").join("station.token");
        if legacy.exists() {
            return legacy;
        }
    }
    primary
}

/// Reuses the saved token so clients keep working across restarts; creates one (mode 600 on Unix) on first run.
pub fn load_or_create_token() -> std::io::Result<String> {
    let path = token_path();
    if let Ok(t) = std::fs::read_to_string(&path) {
        if t.trim().len() >= 32 {
            return Ok(t.trim().to_string());
        }
    }
    let token = generate_random_hex_token()?;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&path)?;
        std::io::Write::write_all(&mut f, token.as_bytes())?;
    }
    #[cfg(not(unix))]
    {
        std::fs::write(&path, token.as_bytes())?;
    }
    Ok(token)
}

fn generate_random_hex_token() -> std::io::Result<String> {
    let mut bytes = [0u8; 32];
    #[cfg(unix)]
    {
        use std::io::Read;
        std::fs::File::open("/dev/urandom")?.read_exact(&mut bytes)?;
    }
    #[cfg(not(unix))]
    {
        use std::collections::hash_map::RandomState;
        use std::hash::{BuildHasher, Hasher};
        for chunk in bytes.chunks_mut(8) {
            let h = RandomState::new().build_hasher().finish().to_le_bytes();
            for (dst, src) in chunk.iter_mut().zip(h.iter()) {
                *dst = *src;
            }
        }
    }
    Ok(bytes.iter().map(|b| format!("{:02x}", b)).collect())
}

async fn require_token(State(state): State<AppState>, req: Request, next: Next) -> Response {
    // Invariant 2 / Oracle O3: Deterministic anti-DNS-rebinding & cross-origin browser fetch defense
    // runs on EVERY endpoint (including /ping & /health) BEFORE any handler executes.
    let host_hdr = req.headers().get("host").and_then(|v| v.to_str().ok());
    let origin_hdr = req.headers().get("origin").and_then(|v| v.to_str().ok());
    let sfs_hdr = req.headers().get("sec-fetch-site").and_then(|v| v.to_str().ok());
    if let Err(reason) = safety::validate_local_request_headers(host_hdr, origin_hdr, sfs_hdr) {
        let trace_id = resolve_trace_id(req.headers());
        return (
            StatusCode::FORBIDDEN,
            Json(json!({
                "ok": false,
                "trace_id": trace_id,
                "fault_class": "POLICY_DENIED",
                "error": reason,
            })),
        )
            .into_response();
    }

    let path = req.uri().path();
    if path == "/ping" || path == "/health" {
        return next.run(req).await;
    }
    let given = req.headers().get(TOKEN_HEADER).and_then(|v| v.to_str().ok()).unwrap_or("");
    let expected = state.token.as_bytes();
    let ok = given.len() == expected.len()
        && given.bytes().zip(expected).fold(0u8, |acc, (a, b)| acc | (a ^ b)) == 0;
    if !ok {
        let trace_id = resolve_trace_id(req.headers());
        return build_error_response(
            &trace_id,
            0.0,
            "missing or wrong X-Station-Token",
            OpClass::ReadOnly,
            false,
            PageValidity::Unknown,
        )
        .into_response();
    }
    next.run(req).await
}

/// Only plain web pages; blocks javascript:, file:, chrome: and data: URLs.
pub fn check_url(url: &str) -> Result<(), String> {
    let lower = url.trim().to_ascii_lowercase();
    if lower.starts_with("https://") || lower.starts_with("http://") {
        Ok(())
    } else {
        Err(format!(
            "Only http(s) URLs are allowed, got: {}",
            url.chars().take(40).collect::<String>()
        ))
    }
}

/// Allows http(s) URLs or `about:blank` (used when opening a blank isolated Chrome window).
pub fn check_url_or_blank(url: &str) -> Result<(), String> {
    if url.trim().eq_ignore_ascii_case("about:blank") {
        return Ok(());
    }
    check_url(url)
}

#[derive(Debug, Default, Deserialize)]
pub struct TargetQuery {
    pub session: Option<String>,
    pub target_id: Option<String>,
    pub agent_id: Option<String>,
}

#[derive(Debug, Deserialize)]
#[allow(dead_code)]
pub struct CommandRequest {
    pub id: Option<String>,
    pub action: Option<String>,
    pub code: Option<String>,
    pub method: Option<String>,
    pub params: Option<Value>,
    pub session: Option<String>,
    pub target_id: Option<String>,
    pub agent_id: Option<String>,
    pub force: Option<bool>,
    pub read_only: Option<bool>,
    #[serde(rename = "contextId")]
    pub context_id: Option<String>,
    pub timeout: Option<u64>,
}

#[derive(Debug, Serialize)]
#[allow(dead_code)]
pub struct CommandResponse {
    pub ok: bool,
    pub data: Option<Value>,
    pub error: Option<String>,
    pub latency_ms: f64,
}

#[derive(Debug, Deserialize)]
pub struct InjectRequest {
    pub prompt: String,
    pub auto_send: Option<bool>,
    pub session: Option<String>,
    pub target_id: Option<String>,
    pub agent_id: Option<String>,
    pub force: Option<bool>,
}

#[derive(Debug, Deserialize)]
pub struct NavigateRequest {
    pub url: String,
    pub new_tab: Option<bool>,
    pub new_window: Option<bool>,
    pub window_id: Option<i64>,
    pub background: Option<bool>,
    pub isolated: Option<bool>,
    pub width: Option<i64>,
    pub height: Option<i64>,
    pub left: Option<i64>,
    pub top: Option<i64>,
    pub state: Option<String>,
    pub session: Option<String>,
    pub target_id: Option<String>,
    pub agent_id: Option<String>,
    pub label: Option<String>,
    pub ttl_ms: Option<u64>,
    pub force: Option<bool>,
}

#[derive(Debug, Default, Deserialize)]
pub struct CreateWindowRequest {
    pub url: Option<String>,
    pub width: Option<i64>,
    pub height: Option<i64>,
    pub left: Option<i64>,
    pub top: Option<i64>,
    pub state: Option<String>,
    pub background: Option<bool>,
    pub isolated: Option<bool>,
    pub agent_id: Option<String>,
    pub label: Option<String>,
    pub ttl_ms: Option<u64>,
    pub read_only: Option<bool>,
    pub ephemeral: Option<bool>,
    pub auto_dismiss_dialogs: Option<bool>,
    #[serde(default)]
    pub persona_id: Option<String>,
    #[serde(default)]
    pub allowed_origins: Option<Vec<String>>,
}

#[derive(Debug, Deserialize)]
pub struct CloseWindowRequest {
    pub window_id: i64,
    pub agent_id: Option<String>,
    pub force: Option<bool>,
}

#[derive(Debug, Deserialize)]
pub struct WindowBoundsRequest {
    pub window_id: i64,
    pub left: Option<i64>,
    pub top: Option<i64>,
    pub width: Option<i64>,
    pub height: Option<i64>,
    pub state: Option<String>,
    pub agent_id: Option<String>,
    pub force: Option<bool>,
}

#[derive(Debug, Default, Deserialize)]
pub struct AcquireLeaseRequest {
    pub agent_id: Option<String>,
    pub target_id: Option<String>,
    pub url: Option<String>,
    pub new_window: Option<bool>,
    pub window_id: Option<i64>,
    pub background: Option<bool>,
    pub isolated: Option<bool>,
    pub width: Option<i64>,
    pub height: Option<i64>,
    pub left: Option<i64>,
    pub top: Option<i64>,
    pub state: Option<String>,
    pub label: Option<String>,
    pub ttl_ms: Option<u64>,
    pub read_only: Option<bool>,
    pub ephemeral: Option<bool>,
    pub auto_dismiss_dialogs: Option<bool>,
    #[serde(default)]
    pub persona_id: Option<String>,
    #[serde(default)]
    pub allowed_origins: Option<Vec<String>>,
}

#[derive(Debug, Default, Deserialize)]
pub struct RenewLeaseRequest {
    pub agent_id: Option<String>,
    pub target_id: Option<String>,
    pub lease_id: Option<String>,
    pub ttl_ms: Option<u64>,
}

#[derive(Debug, Default, Deserialize)]
pub struct ReleaseLeaseRequest {
    pub agent_id: Option<String>,
    pub target_id: Option<String>,
    pub lease_id: Option<String>,
    pub window_id: Option<i64>,
    pub close_tab: Option<bool>,
    pub close_window: Option<bool>,
    pub force: Option<bool>,
}

#[derive(Debug, Default, Deserialize)]
pub struct ScreenshotRequest {
    pub format: Option<String>,
    pub full_page: Option<bool>,
    pub session: Option<String>,
    pub target_id: Option<String>,
    pub agent_id: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
pub struct SnapshotRequest {
    pub viewport_only: Option<bool>,
    pub max_elements: Option<usize>,
    pub session: Option<String>,
    pub target_id: Option<String>,
    pub agent_id: Option<String>,
    pub force: Option<bool>,
    /// `"fast"` (default Isolated-World WeakMap) or `"deep"` (also merges native C++ AXTree + flattened OOPIFs).
    #[serde(default)]
    pub mode: Option<String>,
    /// When `true`, returns incremental `since_seq` DOM diffs after the first snapshot.
    #[serde(default)]
    pub diff_only: Option<bool>,
    /// When `true`, wraps `snapshot_text` in `<UNTRUSTED_WEB_CONTENT>` delimiters (`Invariant 2`).
    #[serde(default)]
    pub taint_wrap: Option<bool>,
}

#[derive(Debug, Default, Deserialize)]
pub struct ReadRequest {
    pub url: Option<String>,
    pub max_chars: Option<usize>,
    pub wait_ms: Option<u64>,
    pub session: Option<String>,
    pub target_id: Option<String>,
    pub agent_id: Option<String>,
    pub window_id: Option<i64>,
}

#[derive(Debug, Deserialize)]
pub struct UploadRequest {
    pub files: Vec<String>,
    pub selector: Option<String>,
    pub session: Option<String>,
    pub target_id: Option<String>,
    pub agent_id: Option<String>,
    pub force: Option<bool>,
}

#[derive(Debug, Deserialize)]
pub struct TabActionRequest {
    pub target_id: String,
    pub agent_id: Option<String>,
    pub force: Option<bool>,
}

pub fn create_router(state: AppState) -> Router {
    // No CORS layer on purpose: web pages must not be able to read from or drive this daemon.
    Router::new()
        .route("/ping", get(ping_handler))
        .route("/health", get(health_handler))
        .route("/doctor", get(doctor_handler))
        .route("/status", get(status_handler))
        .route("/tabs", get(tabs_handler))
        .route("/windows", get(windows_handler))
        .route("/windows/new", post(new_window_handler))
        .route("/windows/close", post(close_window_handler))
        .route("/windows/bounds", post(window_bounds_handler))
        .route("/leases", get(leases_handler))
        .route("/leases/acquire", post(acquire_lease_handler))
        .route("/leases/renew", post(renew_lease_handler))
        .route("/leases/release", post(release_lease_handler))
        .route("/leases/taint_reset", post(taint_reset_handler))
        .route("/navigate", post(navigate_handler))
        .route("/screenshot", post(screenshot_handler))
        .route("/snapshot", post(snapshot_handler))
        .route("/act", post(act_handler))
        .route("/read", post(read_handler))
        .route("/upload", post(upload_handler))
        .route("/tabs/new", post(new_tab_handler))
        .route("/tabs/activate", post(activate_tab_handler))
        .route("/tabs/close", post(close_tab_handler))
        .route("/tabs/tier", post(tab_tier_handler))
        .route("/tabs/memory", post(tabs_memory_handler))
        // Station v3 Mesh & Isolated Persona Workspace routes
        .route("/mesh/nodes", get(mesh_nodes_handler))
        .route("/mesh/register", post(mesh_register_handler))
        .route("/mesh/route", post(mesh_route_handler))
        .route("/personas/launch", post(personas_launch_handler))
        .route("/command", post(command_handler))
        .route("/inject", post(inject_handler))
        // Telemetry lake, browser cookie export, site recipes & bounded evolution endpoints
        .route("/telemetry/summary", get(telemetry_summary_handler))
        .route("/telemetry/anomalies", get(telemetry_anomalies_handler))
        .route("/cookies/export", get(cookies_export_handler))
        .route("/recipes", get(recipes_list_handler))
        .route("/recipe/run", post(recipe_run_handler))
        .route("/evolve/ledger", get(evolve_ledger_handler))
        .route("/evolve/status", get(evolve_status_handler))
        .route("/evolve/tune", post(evolve_tune_handler))
        .route("/evolve/rollback", post(evolve_rollback_handler))
        .layer(middleware::from_fn_with_state(state.clone(), require_token))
        .with_state(state)
}

fn arch_label() -> String {
    if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
        "rust-native-apple-silicon".to_string()
    } else {
        format!("rust-native-{}-{}", std::env::consts::OS, std::env::consts::ARCH)
    }
}

async fn ping_handler() -> impl IntoResponse {
    let resp = json!({
        "ok": true,
        "daemon": DAEMON_NAME,
        "version": env!("CARGO_PKG_VERSION"),
        "arch": arch_label(),
        "capabilities": [
            "cdp-pool", "multi-window", "agent-leases", "monotonic-reaper",
            "dialog-healer", "chrome-supervisor", "telemetry-wal", "recipes", "evolve",
            "cookie-export", "read-only-policy", "snapshot", "act", "read", "upload", "mcp", "doctor"
        ],
    });
    (StatusCode::OK, Json(resp))
}

async fn doctor_handler(State(state): State<AppState>) -> impl IntoResponse {
    let start = Instant::now();
    let chrome_bin = BrowserManager::find_chrome_binary().ok().map(|p| p.display().to_string());
    let version = state.browser_mgr.version_info().await.ok();
    let tabs = state.browser_mgr.get_all_targets().await.unwrap_or_default();
    let live_ids: Vec<String> = tabs.iter().map(|t| t.id.clone()).collect();
    let windows = state.browser_mgr.list_windows(&state.browser_cdp).await.unwrap_or_default();
    let active_leases = state.leases.list(Some(&live_ids)).await;
    let pooled = state.tab_pool.active_count().await;
    let cdp_eval_start = Instant::now();
    let cdp_ok = state.cdp.eval_js("1 + 1", 2000).await.is_ok();
    let cdp_latency_ms = (cdp_eval_start.elapsed().as_secs_f64() * 1000.0 * 100.0).round() / 100.0;

    let tok_path = token_path();
    let tok_exists = tok_path.exists();
    let sup = state.supervisor.snapshot().await;
    let stderr_tail = state.browser_mgr.stderr_tail(12);

    let all_healthy = version.is_some() && cdp_ok && tok_exists;
    let elapsed = (start.elapsed().as_secs_f64() * 1000.0 * 100.0).round() / 100.0;

    (
        StatusCode::OK,
        Json(json!({
            "ok": all_healthy,
            "daemon": {
                "name": DAEMON_NAME,
                "version": env!("CARGO_PKG_VERSION"),
                "arch": arch_label(),
                "http_port": state.port,
                "cdp_port": state.browser_mgr.cdp_port,
                "main_host": state.main_host.as_ref(),
            },
            "supervisor": sup,
            "telemetry": {
                "dropped_events": state.telemetry.dropped_count(),
                "db_path": state.telemetry.db_path.display().to_string(),
                "log_path": state.telemetry.log_path.display().to_string(),
            },
            "browser": {
                "connected": version.is_some(),
                "browser_cdp_connected": state.browser_cdp.is_alive(),
                "product": version.as_ref().map(|v| v.browser.clone()),
                "protocol": version.as_ref().map(|v| v.protocol_version.clone()),
                "binary": chrome_bin,
                "profile_dir": state.browser_mgr.profile_dir.display().to_string(),
                "open_windows": windows.len(),
                "stderr_tail": stderr_tail,
            },
            "cdp": {
                "main_socket_healthy": cdp_ok,
                "eval_latency_ms": cdp_latency_ms,
                "open_page_tabs": tabs.len(),
                "pooled_secondary_sockets": pooled,
                "dialogs_healed": state.cdp.dialogs_healed_count(),
            },
            "concurrency": {
                "multi_window": true,
                "agent_leases": true,
                "active_leases": active_leases.len(),
            },
            "auth": {
                "token_file": tok_path.display().to_string(),
                "token_present": tok_exists,
            },
            "mcp": {
                "stdio_supported": true,
                "command": "station mcp --auto-start",
                "tools": [
                    "station_status", "station_tabs", "station_windows", "station_leases",
                    "station_navigate", "station_snapshot", "station_act", "station_read",
                    "station_upload", "station_eval", "station_screenshot",
                    "station_inject", "station_doctor"
                ]
            },
            "latency_ms": elapsed
        })),
    )
}

async fn status_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<TargetQuery>,
) -> impl IntoResponse {
    let start = Instant::now();
    let agent = resolve_agent_id(&headers, query.agent_id.as_deref());
    let (resolved_tid, cdp) = match resolve_client(
        &state,
        query.target_id.as_deref(),
        query.session.as_deref(),
        agent.as_deref(),
        false,
        false,
    )
    .await
    {
        Ok(c) => c,
        Err(e) => return e.into_response(0.0),
    };
    let status_val = page_status(&cdp).await;
    let elapsed = (start.elapsed().as_secs_f64() * 1000.0 * 100.0).round() / 100.0;

    match status_val {
        Ok(data) => (
            StatusCode::OK,
            Json(json!({
                "ok": true,
                "target_id": resolved_tid,
                "data": data,
                "latency_ms": elapsed,
            })),
        ),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({
                "ok": false,
                "error": e,
                "latency_ms": elapsed,
            })),
        ),
    }
}

async fn tabs_handler(State(state): State<AppState>) -> impl IntoResponse {
    let pooled = state.tab_pool.active_count().await;
    let targets = match state.browser_mgr.get_all_targets().await {
        Ok(t) => t,
        Err(e) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "ok": false, "error": e })),
            );
        }
    };

    let live_ids: Vec<String> = targets.iter().map(|t| t.id.clone()).collect();
    let lease_map = state.leases.snapshot_map(Some(&live_ids)).await;

    // Best-effort map of target_id -> window_id over persistent browser CDP socket
    let mut target_windows: HashMap<String, i64> = HashMap::new();
    if let Ok(windows) = state.browser_mgr.list_windows(&state.browser_cdp).await {
        for (wid, _, wtabs) in windows {
            for t in wtabs {
                target_windows.insert(t.id, wid);
            }
        }
    }

    let enriched: Vec<Value> = targets
        .into_iter()
        .map(|t| {
            let wid = target_windows.get(&t.id).copied();
            let lease = lease_map.get(&t.id);
            json!({
                "id": t.id,
                "title": t.title,
                "type": t.target_type,
                "url": t.url,
                "webSocketDebuggerUrl": t.websocket_debugger_url,
                "window_id": wid,
                "lease": lease,
            })
        })
        .collect();

    (
        StatusCode::OK,
        Json(json!({
            "ok": true,
            "tabs": enriched,
            "main_host": state.main_host.as_ref(),
            "pooled_sockets": pooled,
            "active_leases": lease_map.len(),
        })),
    )
}

async fn windows_handler(State(state): State<AppState>) -> impl IntoResponse {
    let start = Instant::now();
    let windows = match state.browser_mgr.list_windows(&state.browser_cdp).await {
        Ok(w) => w,
        Err(e) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "ok": false, "error": e })),
            );
        }
    };

    let live_ids: Vec<String> = windows
        .iter()
        .flat_map(|(_, _, tabs)| tabs.iter().map(|t| t.id.clone()))
        .collect();
    let lease_map = state.leases.snapshot_map(Some(&live_ids)).await;

    let out: Vec<Value> = windows
        .into_iter()
        .map(|(wid, bounds, tabs)| {
            let mut owners: Vec<String> = Vec::new();
            let mut seen_owners: HashSet<String> = HashSet::new();
            let tab_vals: Vec<Value> = tabs
                .into_iter()
                .map(|t| {
                    let lease = lease_map.get(&t.id);
                    if let Some(l) = lease {
                        if seen_owners.insert(l.agent_id.clone()) {
                            owners.push(l.agent_id.clone());
                        }
                    }
                    json!({
                        "id": t.id,
                        "title": t.title,
                        "type": t.target_type,
                        "url": t.url,
                        "webSocketDebuggerUrl": t.websocket_debugger_url,
                        "window_id": wid,
                        "lease": lease,
                    })
                })
                .collect();
            json!({
                "window_id": wid,
                "bounds": bounds,
                "tab_count": tab_vals.len(),
                "owners": owners,
                "tabs": tab_vals,
            })
        })
        .collect();

    let elapsed = (start.elapsed().as_secs_f64() * 1000.0 * 100.0).round() / 100.0;
    (
        StatusCode::OK,
        Json(json!({
            "ok": true,
            "window_count": out.len(),
            "windows": out,
            "active_leases": lease_map.len(),
            "latency_ms": elapsed,
        })),
    )
}

async fn new_window_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> impl IntoResponse {
    let start = Instant::now();
    let req: CreateWindowRequest = if body.is_empty() {
        CreateWindowRequest::default()
    } else {
        match serde_json::from_slice(&body) {
            Ok(r) => r,
            Err(e) => {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(json!({ "ok": false, "error": format!("Invalid JSON body: {}", e) })),
                );
            }
        }
    };

    let url = req
        .url
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("about:blank");
    if let Err(e) = check_url_or_blank(url) {
        return (StatusCode::BAD_REQUEST, Json(json!({ "ok": false, "error": e })));
    }

    let agent = resolve_agent_id(&headers, req.agent_id.as_deref());
    let seq = state.window_seq.fetch_add(1, Ordering::Relaxed);
    let created = match state
        .browser_mgr
        .create_window(
            &state.browser_cdp,
            CreateWindowOpts {
                url: url.to_string(),
                width: req.width,
                height: req.height,
                left: req.left,
                top: req.top,
                state: req.state,
                background: req.background.unwrap_or(false),
                isolated: req.isolated.unwrap_or(false),
                cascade_index: seq,
            },
        )
        .await
    {
        Ok(c) => c,
        Err(e) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "ok": false, "error": e })),
            );
        }
    };

    let lease_opts = LeaseOptions {
        read_only: req.read_only.unwrap_or(false),
        ephemeral: req.ephemeral.unwrap_or(false),
        auto_dismiss_dialogs: req.auto_dismiss_dialogs.unwrap_or(true),
        persona_id: req.persona_id.clone(),
        allowed_origins: req.allowed_origins.clone().unwrap_or_default(),
    };
    let lease = if let Some(ref a) = agent {
        state
            .leases
            .acquire_with_opts(
                a,
                &created.target.id,
                created.window_id,
                created.browser_context_id.clone(),
                req.label,
                req.ttl_ms,
                lease_opts.clone(),
            )
            .await
            .ok()
    } else {
        None
    };

    // Arm event-driven CDP JS dialog healer + beforeunload guard on the newly created window tab
    if lease_opts.auto_dismiss_dialogs {
        if let Some(ref ws_url) = created.target.websocket_debugger_url {
            if let Ok(client) = state.tab_pool.get_or_connect(&created.target.id, ws_url).await {
                client.enable_dialog_healer().await;
            }
        }
    }

    let elapsed = (start.elapsed().as_secs_f64() * 1000.0 * 100.0).round() / 100.0;
    (
        StatusCode::OK,
        Json(json!({
            "ok": true,
            "window_id": created.window_id,
            "bounds": created.bounds,
            "browser_context_id": created.browser_context_id,
            "target": created.target,
            "tab": created.target,
            "lease": lease,
            "latency_ms": elapsed,
        })),
    )
}

async fn close_window_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<CloseWindowRequest>,
) -> impl IntoResponse {
    let start = Instant::now();
    let agent = resolve_agent_id(&headers, req.agent_id.as_deref());
    let force = req.force.unwrap_or(false);

    let windows = match state.browser_mgr.list_windows(&state.browser_cdp).await {
        Ok(w) => w,
        Err(e) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "ok": false, "error": e })),
            );
        }
    };

    let Some((_, _, tabs)) = windows.into_iter().find(|(wid, _, _)| *wid == req.window_id) else {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({
                "ok": false,
                "error": format!("No open Chrome window with window_id {}", req.window_id),
            })),
        );
    };

    // Refuse to close a window containing tabs leased by another agent unless force=true
    if !force {
        for t in &tabs {
            if let Err(conflict) = state
                .leases
                .check_access(&t.id, agent.as_deref(), true, false)
                .await
            {
                let elapsed = (start.elapsed().as_secs_f64() * 1000.0 * 100.0).round() / 100.0;
                return TargetError::Conflict(conflict).into_response(elapsed);
            }
        }
    }

    let closed_ids: Vec<String> = tabs.iter().map(|t| t.id.clone()).collect();
    for tid in &closed_ids {
        close_tab_and_cleanup(&state, tid).await;
    }

    let elapsed = (start.elapsed().as_secs_f64() * 1000.0 * 100.0).round() / 100.0;
    (
        StatusCode::OK,
        Json(json!({
            "ok": true,
            "window_id": req.window_id,
            "closed_tabs": closed_ids,
            "latency_ms": elapsed,
        })),
    )
}

async fn window_bounds_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<WindowBoundsRequest>,
) -> impl IntoResponse {
    let start = Instant::now();
    let agent = resolve_agent_id(&headers, req.agent_id.as_deref());
    let force = req.force.unwrap_or(false);

    if !force {
        if let Ok(windows) = state.browser_mgr.list_windows(&state.browser_cdp).await {
            if let Some((_, _, tabs)) = windows.into_iter().find(|(wid, _, _)| *wid == req.window_id) {
                for t in &tabs {
                    if let Err(conflict) = state
                        .leases
                        .check_access(&t.id, agent.as_deref(), true, false)
                        .await
                    {
                        let elapsed = (start.elapsed().as_secs_f64() * 1000.0 * 100.0).round() / 100.0;
                        return TargetError::Conflict(conflict).into_response(elapsed);
                    }
                }
            }
        }
    }

    match state
        .browser_mgr
        .set_window_bounds(
            &state.browser_cdp,
            req.window_id,
            req.left,
            req.top,
            req.width,
            req.height,
            req.state.as_deref(),
        )
        .await
    {
        Ok(bounds) => {
            let elapsed = (start.elapsed().as_secs_f64() * 1000.0 * 100.0).round() / 100.0;
            (
                StatusCode::OK,
                Json(json!({
                    "ok": true,
                    "window_id": req.window_id,
                    "bounds": bounds,
                    "latency_ms": elapsed,
                })),
            )
        }
        Err(e) => (
            StatusCode::BAD_REQUEST,
            Json(json!({ "ok": false, "error": e })),
        ),
    }
}

async fn leases_handler(State(state): State<AppState>) -> impl IntoResponse {
    let live_ids: Option<Vec<String>> = state
        .browser_mgr
        .get_all_targets()
        .await
        .ok()
        .map(|ts| ts.into_iter().map(|t| t.id).collect());
    let leases = state.leases.list(live_ids.as_deref()).await;
    (
        StatusCode::OK,
        Json(json!({
            "ok": true,
            "count": leases.len(),
            "leases": leases,
        })),
    )
}

async fn acquire_lease_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<AcquireLeaseRequest>,
) -> impl IntoResponse {
    let start = Instant::now();
    let Some(agent) = resolve_agent_id(&headers, req.agent_id.as_deref()) else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({
                "ok": false,
                "error": "agent_id is required (pass in JSON body or X-Station-Agent header)",
            })),
        );
    };

    let lease_opts = LeaseOptions {
        read_only: req.read_only.unwrap_or(false),
        ephemeral: req.ephemeral.unwrap_or(false),
        auto_dismiss_dialogs: req.auto_dismiss_dialogs.unwrap_or(true),
        persona_id: req.persona_id.clone(),
        allowed_origins: req.allowed_origins.clone().unwrap_or_default(),
    };

    // Case 1: Lease an existing tab by target_id
    if let Some(tid) = req.target_id.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        let target = match state.browser_mgr.resolve_strict_target(Some(tid), None).await {
            Ok(t) => t,
            Err(e) => return (StatusCode::BAD_REQUEST, Json(json!({ "ok": false, "error": e }))),
        };
        let window_info = state
            .browser_mgr
            .get_window_for_target(&state.browser_cdp, &target.id)
            .await
            .ok();
        let wid = window_info.as_ref().map(|(w, _)| *w);
        let bounds = window_info.map(|(_, b)| b);

        match state
            .leases
            .acquire_with_opts(&agent, &target.id, wid, None, req.label, req.ttl_ms, lease_opts.clone())
            .await
        {
            Ok(lease) => {
                if lease_opts.auto_dismiss_dialogs {
                    if let Some(ref ws_url) = target.websocket_debugger_url {
                        if let Ok(client) = state.tab_pool.get_or_connect(&target.id, ws_url).await {
                            client.enable_dialog_healer().await;
                        }
                    }
                }
                let elapsed = (start.elapsed().as_secs_f64() * 1000.0 * 100.0).round() / 100.0;
                return (
                    StatusCode::OK,
                    Json(json!({
                        "ok": true,
                        "lease": lease,
                        "window_id": wid,
                        "bounds": bounds,
                        "tab": target,
                        "target": target,
                        "latency_ms": elapsed,
                    })),
                );
            }
            Err(conflict) => {
                let elapsed = (start.elapsed().as_secs_f64() * 1000.0 * 100.0).round() / 100.0;
                return TargetError::Conflict(conflict).into_response(elapsed);
            }
        }
    }

    // Case 2: Spawn a dedicated new window (default) or tab and lease it atomically
    let url = req
        .url
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("about:blank");
    if let Err(e) = check_url_or_blank(url) {
        return (StatusCode::BAD_REQUEST, Json(json!({ "ok": false, "error": e })));
    }

    if req.new_window.unwrap_or(true) && req.window_id.is_none() {
        let seq = state.window_seq.fetch_add(1, Ordering::Relaxed);
        let created = match state
            .browser_mgr
            .create_window(
                &state.browser_cdp,
                CreateWindowOpts {
                    url: url.to_string(),
                    width: req.width,
                    height: req.height,
                    left: req.left,
                    top: req.top,
                    state: req.state,
                    background: req.background.unwrap_or(false),
                    isolated: req.isolated.unwrap_or(false),
                    cascade_index: seq,
                },
            )
            .await
        {
            Ok(c) => c,
            Err(e) => {
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(json!({ "ok": false, "error": e })),
                );
            }
        };

        let lease = match state
            .leases
            .acquire_with_opts(
                &agent,
                &created.target.id,
                created.window_id,
                created.browser_context_id.clone(),
                req.label,
                req.ttl_ms,
                lease_opts.clone(),
            )
            .await
        {
            Ok(l) => l,
            Err(conflict) => {
                let elapsed = (start.elapsed().as_secs_f64() * 1000.0 * 100.0).round() / 100.0;
                return TargetError::Conflict(conflict).into_response(elapsed);
            }
        };
        if lease_opts.auto_dismiss_dialogs {
            if let Some(ref ws_url) = created.target.websocket_debugger_url {
                if let Ok(client) = state.tab_pool.get_or_connect(&created.target.id, ws_url).await {
                    client.enable_dialog_healer().await;
                }
            }
        }

        let elapsed = (start.elapsed().as_secs_f64() * 1000.0 * 100.0).round() / 100.0;
        (
            StatusCode::OK,
            Json(json!({
                "ok": true,
                "lease": lease,
                "window_id": created.window_id,
                "bounds": created.bounds,
                "browser_context_id": created.browser_context_id,
                "tab": created.target,
                "target": created.target,
                "latency_ms": elapsed,
            })),
        )
    } else {
        let bg = req.background.unwrap_or(true);
        let target = if let Some(wid) = req.window_id {
            match state
                .browser_mgr
                .create_tab_in_window(&state.browser_cdp, wid, url, bg)
                .await
            {
                Ok(t) => t,
                Err(e) => {
                    return (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        Json(json!({ "ok": false, "error": e })),
                    );
                }
            }
        } else {
            match state
                .browser_mgr
                .create_tab_opts(url, bg, Some(&state.browser_cdp))
                .await
            {
                Ok(t) => t,
                Err(e) => {
                    return (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        Json(json!({ "ok": false, "error": e })),
                    );
                }
            }
        };

        let wid = req.window_id.or_else(|| None);
        let wid = match wid {
            Some(w) => Some(w),
            None => state
                .browser_mgr
                .get_window_for_target(&state.browser_cdp, &target.id)
                .await
                .ok()
                .map(|(w, _)| w),
        };
        let lease = match state
            .leases
            .acquire_with_opts(&agent, &target.id, wid, None, req.label, req.ttl_ms, lease_opts.clone())
            .await
        {
            Ok(l) => l,
            Err(conflict) => {
                let elapsed = (start.elapsed().as_secs_f64() * 1000.0 * 100.0).round() / 100.0;
                return TargetError::Conflict(conflict).into_response(elapsed);
            }
        };
        if lease_opts.auto_dismiss_dialogs {
            if let Some(ref ws_url) = target.websocket_debugger_url {
                if let Ok(client) = state.tab_pool.get_or_connect(&target.id, ws_url).await {
                    client.enable_dialog_healer().await;
                }
            }
        }

        let elapsed = (start.elapsed().as_secs_f64() * 1000.0 * 100.0).round() / 100.0;
        (
            StatusCode::OK,
            Json(json!({
                "ok": true,
                "lease": lease,
                "window_id": wid,
                "tab": target,
                "target": target,
                "latency_ms": elapsed,
            })),
        )
    }
}

async fn renew_lease_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<RenewLeaseRequest>,
) -> impl IntoResponse {
    let Some(agent) = resolve_agent_id(&headers, req.agent_id.as_deref()) else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({
                "ok": false,
                "error": "agent_id is required (pass in JSON body or X-Station-Agent header)",
            })),
        );
    };

    match state
        .leases
        .renew(
            &agent,
            req.target_id.as_deref(),
            req.lease_id.as_deref(),
            req.ttl_ms,
        )
        .await
    {
        Ok(lease) => (StatusCode::OK, Json(json!({ "ok": true, "lease": lease }))),
        Err(e) => (StatusCode::BAD_REQUEST, Json(json!({ "ok": false, "error": e }))),
    }
}

async fn release_lease_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> impl IntoResponse {
    let start = Instant::now();
    let req: ReleaseLeaseRequest = if body.is_empty() {
        ReleaseLeaseRequest::default()
    } else {
        match serde_json::from_slice(&body) {
            Ok(r) => r,
            Err(e) => {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(json!({ "ok": false, "error": format!("Invalid JSON body: {}", e) })),
                );
            }
        }
    };

    let agent = resolve_agent_id(&headers, req.agent_id.as_deref());
    let force = req.force.unwrap_or(false);

    let released = match state
        .leases
        .release(
            agent.as_deref(),
            req.target_id.as_deref(),
            req.lease_id.as_deref(),
            req.window_id,
            force,
        )
        .await
    {
        Ok(list) => list,
        Err(conflict) => {
            let elapsed = (start.elapsed().as_secs_f64() * 1000.0 * 100.0).round() / 100.0;
            return TargetError::Conflict(conflict).into_response(elapsed);
        }
    };

    let mut closed_tabs: Vec<String> = Vec::new();
    let mut closed_windows: Vec<i64> = Vec::new();

    if req.close_window.unwrap_or(false) {
        let mut target_wids: HashSet<i64> = HashSet::new();
        if let Some(w) = req.window_id {
            target_wids.insert(w);
        }
        for l in &released {
            if let Some(w) = l.window_id {
                target_wids.insert(w);
            }
        }
        if let Ok(windows) = state.browser_mgr.list_windows(&state.browser_cdp).await {
            for (wid, _, tabs) in windows {
                if !target_wids.contains(&wid) {
                    continue;
                }
                // Only close window if no OTHER active agent holds a lease inside it
                let mut blocked = false;
                if !force {
                    for t in &tabs {
                        if state
                            .leases
                            .check_access(&t.id, agent.as_deref(), true, false)
                            .await
                            .is_err()
                        {
                            blocked = true;
                            break;
                        }
                    }
                }
                if !blocked {
                    for t in tabs {
                        close_tab_and_cleanup(&state, &t.id).await;
                        closed_tabs.push(t.id);
                    }
                    closed_windows.push(wid);
                }
            }
        }
        // Also dispose any isolated contexts from released leases
        for l in &released {
            if let Some(ref ctx_id) = l.browser_context_id {
                if !state.leases.is_browser_context_in_use(ctx_id).await {
                    let _ = state
                        .browser_mgr
                        .dispose_browser_context(&state.browser_cdp, ctx_id)
                        .await;
                }
            }
        }
    } else if req.close_tab.unwrap_or(false) {
        for l in &released {
            close_tab_and_cleanup(&state, &l.target_id).await;
            if let Some(ref ctx_id) = l.browser_context_id {
                if !state.leases.is_browser_context_in_use(ctx_id).await {
                    let _ = state
                        .browser_mgr
                        .dispose_browser_context(&state.browser_cdp, ctx_id)
                        .await;
                }
            }
            closed_tabs.push(l.target_id.clone());
        }
    }

    let elapsed = (start.elapsed().as_secs_f64() * 1000.0 * 100.0).round() / 100.0;
    (
        StatusCode::OK,
        Json(json!({
            "ok": true,
            "released": released,
            "closed_tabs": closed_tabs,
            "closed_windows": closed_windows,
            "latency_ms": elapsed,
        })),
    )
}

async fn navigate_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(payload): Json<NavigateRequest>,
) -> impl IntoResponse {
    let start = Instant::now();
    let agent = resolve_agent_id(&headers, payload.agent_id.as_deref());
    let force = payload.force.unwrap_or(false);

    if payload.new_window.unwrap_or(false) {
        if let Err(e) = check_url_or_blank(&payload.url) {
            return (StatusCode::BAD_REQUEST, Json(json!({ "ok": false, "error": e })));
        }
        let seq = state.window_seq.fetch_add(1, Ordering::Relaxed);
        let created = match state
            .browser_mgr
            .create_window(
                &state.browser_cdp,
                CreateWindowOpts {
                    url: payload.url.clone(),
                    width: payload.width,
                    height: payload.height,
                    left: payload.left,
                    top: payload.top,
                    state: payload.state.clone(),
                    background: payload.background.unwrap_or(false),
                    isolated: payload.isolated.unwrap_or(false),
                    cascade_index: seq,
                },
            )
            .await
        {
            Ok(c) => c,
            Err(e) => {
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(json!({ "ok": false, "error": e })),
                );
            }
        };

        let lease = if let Some(ref a) = agent {
            state
                .leases
                .acquire(
                    a,
                    &created.target.id,
                    created.window_id,
                    created.browser_context_id.clone(),
                    payload.label.clone(),
                    payload.ttl_ms,
                )
                .await
                .ok()
        } else {
            None
        };

        return (
            StatusCode::OK,
            Json(json!({
                "ok": true,
                "window_id": created.window_id,
                "bounds": created.bounds,
                "browser_context_id": created.browser_context_id,
                "target": created.target,
                "tab": created.target,
                "lease": lease,
                "latency_ms": (start.elapsed().as_secs_f64() * 1000.0 * 100.0).round() / 100.0,
            })),
        );
    }

    if let Err(e) = check_url(&payload.url) {
        return (StatusCode::BAD_REQUEST, Json(json!({ "ok": false, "error": e })));
    }

    if payload.new_tab.unwrap_or(false) || payload.window_id.is_some() {
        let bg = payload.background.unwrap_or(false);
        let target = if let Some(wid) = payload.window_id {
            match state
                .browser_mgr
                .create_tab_in_window(&state.browser_cdp, wid, &payload.url, bg)
                .await
            {
                Ok(t) => t,
                Err(e) => {
                    return (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        Json(json!({ "ok": false, "error": e })),
                    );
                }
            }
        } else {
            match state
                .browser_mgr
                .create_tab_opts(&payload.url, bg, Some(&state.browser_cdp))
                .await
            {
                Ok(t) => t,
                Err(e) => {
                    return (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        Json(json!({ "ok": false, "error": e })),
                    );
                }
            }
        };

        let wid = match payload.window_id {
            Some(w) => Some(w),
            None => state
                .browser_mgr
                .get_window_for_target(&state.browser_cdp, &target.id)
                .await
                .ok()
                .map(|(w, _)| w),
        };

        let lease = if let Some(ref a) = agent {
            state
                .leases
                .acquire(a, &target.id, wid, None, payload.label.clone(), payload.ttl_ms)
                .await
                .ok()
        } else {
            None
        };

        return (
            StatusCode::OK,
            Json(json!({
                "ok": true,
                "window_id": wid,
                "target": target,
                "tab": target,
                "lease": lease,
                "latency_ms": (start.elapsed().as_secs_f64() * 1000.0 * 100.0).round() / 100.0,
            })),
        );
    }

    let (resolved_tid, client) = match resolve_client(
        &state,
        payload.target_id.as_deref(),
        payload.session.as_deref(),
        agent.as_deref(),
        true,
        force,
    )
    .await
    {
        Ok(c) => c,
        Err(e) => {
            let elapsed = (start.elapsed().as_secs_f64() * 1000.0 * 100.0).round() / 100.0;
            return e.into_response(elapsed);
        }
    };
    if let Some(ref tid) = resolved_tid {
        // S-02: A tainted lease cannot navigate to external origins (blocks URL-query exfiltration);
        // returning back to an allowed origin is permitted for recovery, while /upload & /command stay locked.
        if state.leases.is_tainted(tid).await {
            if let Err(taint_err) = state.leases.check_origin_and_taint(tid, &payload.url, false).await {
                let elapsed = (start.elapsed().as_secs_f64() * 1000.0 * 100.0).round() / 100.0;
                return (
                    StatusCode::FORBIDDEN,
                    Json(json!({
                        "ok": false,
                        "fault_class": "TAINTED_LEASE",
                        "error": taint_err,
                        "latency_ms": elapsed,
                    })),
                );
            }
        }
    }
    match client.navigate(&payload.url).await {
        Ok(val) => (
            StatusCode::OK,
            Json(json!({
                "ok": true,
                "target_id": resolved_tid,
                "result": val,
                "latency_ms": (start.elapsed().as_secs_f64() * 1000.0 * 100.0).round() / 100.0,
            })),
        ),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "ok": false, "error": e })),
        ),
    }
}

async fn screenshot_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> impl IntoResponse {
    let start = Instant::now();
    let req: ScreenshotRequest = if body.is_empty() {
        ScreenshotRequest::default()
    } else {
        serde_json::from_slice(&body).unwrap_or_default()
    };
    let fmt = req.format.as_deref().unwrap_or("png");
    let full_page = req.full_page.unwrap_or(false);
    let agent = resolve_agent_id(&headers, req.agent_id.as_deref());

    let (resolved_tid, client) = match resolve_client(
        &state,
        req.target_id.as_deref(),
        req.session.as_deref(),
        agent.as_deref(),
        false,
        false,
    )
    .await
    {
        Ok(c) => c,
        Err(e) => {
            let elapsed = (start.elapsed().as_secs_f64() * 1000.0 * 100.0).round() / 100.0;
            return e.into_response(elapsed);
        }
    };

    match client.capture_screenshot_opts(fmt, full_page).await {
        Ok(b64) => (
            StatusCode::OK,
            Json(json!({
                "ok": true,
                "target_id": resolved_tid,
                "format": if fmt.eq_ignore_ascii_case("jpg") || fmt.eq_ignore_ascii_case("jpeg") { "jpeg" } else if fmt.eq_ignore_ascii_case("webp") { "webp" } else { "png" },
                "image_base64": b64,
                "latency_ms": (start.elapsed().as_secs_f64() * 1000.0 * 100.0).round() / 100.0,
            })),
        ),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "ok": false, "error": e })),
        ),
    }
}

fn url_domain(url: &str) -> Option<&str> {
    url.split("://")
        .nth(1)
        .and_then(|rest| rest.split(['/', '?', '#']).next())
        .map(|host_port| host_port.split(':').next().unwrap_or(host_port))
        .filter(|d| !d.is_empty())
}

pub(crate) fn classify_telemetry_page_validity(
    url: &str,
    title: &str,
    body_excerpt: &str,
    http_status: Option<u16>,
) -> PageValidity {
    let base = safety::classify_page_validity(url, title, body_excerpt, http_status);
    if base == PageValidity::ChallengeCaptcha {
        return base;
    }

    let u = url.to_ascii_lowercase();
    let t = title.to_ascii_lowercase();
    let b = body_excerpt.to_ascii_lowercase();

    if u.contains("recaptcha")
        || u.contains("/captcha")
        || u.contains("arkoselabs")
        || u.contains("funcaptcha")
        || t.contains("captcha")
        || t.contains("verify you are human")
        || b.contains("recaptcha")
        || (b.contains("captcha")
            && (b.contains("verify") || b.contains("human") || b.contains("robot") || b.contains("challenge")))
    {
        return PageValidity::ChallengeCaptcha;
    }

    if base == PageValidity::LoginWall {
        return base;
    }
    if u.contains("/login")
        || u.contains("/signin")
        || u.contains("/checkpoint")
        || u.contains("accounts.google.com/v3/signin")
    {
        return PageValidity::LoginWall;
    }

    base
}

async fn snapshot_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> impl IntoResponse {
    let start = Instant::now();
    let trace_id = resolve_trace_id(&headers);
    let req: SnapshotRequest = if body.is_empty() {
        SnapshotRequest::default()
    } else {
        serde_json::from_slice(&body).unwrap_or_default()
    };
    let agent = resolve_agent_id(&headers, req.agent_id.as_deref());
    let force = req.force.unwrap_or(false);
    let max_el = req.max_elements.unwrap_or(120);
    let diff_only = req.diff_only.unwrap_or(false);
    let deep_mode = req
        .mode
        .as_deref()
        .map(|m| m.eq_ignore_ascii_case("deep"))
        .unwrap_or(false);

    let (resolved_tid, client) = match resolve_client(
        &state,
        req.target_id.as_deref(),
        req.session.as_deref(),
        agent.as_deref(),
        false,
        force,
    )
    .await
    {
        Ok(pair) => pair,
        Err(e) => {
            let elapsed = (start.elapsed().as_secs_f64() * 1000.0 * 100.0).round() / 100.0;
            return e.into_response(elapsed);
        }
    };

    let epoch = client.current_epoch();
    let js = dom::build_isolated_snapshot_js(req.viewport_only.unwrap_or(false), max_el, diff_only);
    match client.eval_isolated(&js, 15000).await {
        Ok(mut val) => {
            let mut oopif_count = 0usize;
            if deep_mode {
                let oopifs = client.enable_oopif_flatten().await;
                oopif_count = oopifs.len();
                let mut ax_elems = Vec::new();
                let mut ax_lines = Vec::new();
                if let Ok(main_nodes) = client.fetch_ax_tree_nodes(None).await {
                    let (els, lns) = dom::compress_ax_nodes(&main_nodes, None, max_el);
                    ax_elems.extend(els);
                    ax_lines.extend(lns);
                }
                for (sid, _url) in oopifs.iter().take(6) {
                    if let Ok(sub_nodes) = client.fetch_ax_tree_nodes(Some(sid)).await {
                        let (els, lns) = dom::compress_ax_nodes(&sub_nodes, Some(sid), 40);
                        ax_elems.extend(els);
                        ax_lines.extend(lns);
                    }
                }
                if let Some(obj) = val.as_object_mut() {
                    obj.insert("ax_elements".to_string(), json!(ax_elems));
                    if !ax_lines.is_empty() {
                        let prev = obj
                            .get("snapshot_text")
                            .and_then(|s| s.as_str())
                            .unwrap_or("")
                            .to_string();
                        obj.insert(
                            "snapshot_text".to_string(),
                            json!(format!("{}\n--- [DEEP_AX_OOPIF] ---\n{}", prev, ax_lines.join("\n"))),
                        );
                    }
                }
            }

            let url_str = val.get("url").and_then(|v| v.as_str()).unwrap_or("").to_string();
            let title_str = val.get("title").and_then(|v| v.as_str()).unwrap_or("").to_string();
            let text_str = val
                .get("snapshot_text")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let pv = classify_telemetry_page_validity(&url_str, &title_str, &text_str, None);
            let domain = url_domain(&url_str).map(String::from);
            // Enforce origin-scoped capability lease & monotonic taint latch on read!
            if let Some(ref tid) = resolved_tid {
                if let Err(taint_err) = state.leases.check_origin_and_taint(tid, &url_str, false).await {
                    let elapsed_us = start.elapsed().as_micros() as u64;
                    let elapsed = (elapsed_us as f64 / 10.0).round() / 100.0;
                    state.telemetry.record_request(
                        &trace_id,
                        "/snapshot",
                        agent.as_deref(),
                        domain.as_deref(),
                        403,
                        Some("TAINTED_LEASE"),
                        false,
                        false,
                        Some(pv.as_str()),
                        elapsed_us,
                        None,
                    );
                    return (
                        StatusCode::FORBIDDEN,
                        Json(json!({
                            "ok": false,
                            "target_id": tid,
                            "fault_class": "TAINTED_LEASE",
                            "error": taint_err,
                            "latency_ms": elapsed,
                        })),
                    );
                }
            }
            if req.taint_wrap.unwrap_or(false) {
                if let Some(obj) = val.as_object_mut() {
                    obj.insert("snapshot_text".to_string(), json!(dom::wrap_untrusted_dom(&text_str)));
                }
            }
            if let Some(obj) = val.as_object_mut() {
                obj.insert("epoch".to_string(), json!(epoch));
                obj.insert("oopif_count".to_string(), json!(oopif_count));
                obj.insert("page_validity".to_string(), json!(pv.as_str()));
                obj.insert("crashed".to_string(), json!(client.is_crashed()));
            }
            let elapsed_us = start.elapsed().as_micros() as u64;
            let elapsed = (elapsed_us as f64 / 10.0).round() / 100.0;
            state.telemetry.record_request(
                &trace_id,
                "/snapshot",
                agent.as_deref(),
                domain.as_deref(),
                200,
                None,
                false,
                false,
                Some(pv.as_str()),
                elapsed_us,
                None,
            );
            (
                StatusCode::OK,
                Json(json!({
                    "ok": true,
                    "trace_id": trace_id,
                    "target_id": resolved_tid,
                    "epoch": epoch,
                    "page_validity": pv.as_str(),
                    "data": val,
                    "latency_ms": elapsed,
                })),
            )
        }
        Err(err) => {
            let elapsed_us = start.elapsed().as_micros() as u64;
            let elapsed = (elapsed_us as f64 / 10.0).round() / 100.0;
            state.telemetry.record_request(
                &trace_id,
                "/snapshot",
                agent.as_deref(),
                None,
                500,
                Some("INTERNAL_BUG"),
                true,
                false,
                None,
                elapsed_us,
                None,
            );
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "ok": false, "trace_id": trace_id, "error": err, "latency_ms": elapsed })),
            )
        }
    }
}

async fn act_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(params): Json<ActParams>,
) -> impl IntoResponse {
    let start = Instant::now();
    let trace_id = resolve_trace_id(&headers);
    let agent = resolve_agent_id(&headers, params.agent_id.as_deref());
    let force = params.force.unwrap_or(false);

    let (resolved_tid, client) = match resolve_client(
        &state,
        params.target_id.as_deref(),
        params.session.as_deref(),
        agent.as_deref(),
        true,
        force,
    )
    .await
    {
        Ok(pair) => pair,
        Err(e) => {
            let elapsed_us = start.elapsed().as_micros() as u64;
            let elapsed = (elapsed_us as f64 / 10.0).round() / 100.0;
            state.telemetry.record_request(
                &trace_id, "/act", agent.as_deref(), None, 409,
                Some("CONFLICT"), false, false, None, elapsed_us, None,
            );
            return e.into_response_traced(&trace_id, elapsed, OpClass::Mutating, false);
        }
    };

    // Invariant 1: Fail-closed epoch gate before touching the page (0ms, zero stale mis-clicks).
    let current_epoch = client.current_epoch();
    if let Some(expected_ep) = params.expected_epoch {
        if expected_ep != current_epoch {
            let elapsed_us = start.elapsed().as_micros() as u64;
            let elapsed = (elapsed_us as f64 / 10.0).round() / 100.0;
            state.telemetry.record_request(
                &trace_id, "/act", agent.as_deref(), None, 409,
                Some("STALE_EPOCH"), false, false, None, elapsed_us, None,
            );
            return (
                StatusCode::CONFLICT,
                Json(json!({
                    "ok": false,
                    "trace_id": trace_id,
                    "fault_class": "STALE_EPOCH",
                    "retryable": false,
                    "side_effect_uncertain": false,
                    "expected_epoch": expected_ep,
                    "current_epoch": current_epoch,
                    "error": format!("Page epoch changed (expected {}, current {}). Re-run /snapshot before acting.", expected_ep, current_epoch),
                    "latency_ms": elapsed,
                })),
            );
        }
    }

    let mut act_page_url = String::new();
    let mut act_page_title = String::new();
    if let Some(ref tid) = resolved_tid {
        // Invariant 2: Enforce Origin-Scoped Capability Lease & Monotonic Taint on every mutating /act!
        if let Ok(st) = page_status(&client).await {
            act_page_url = st.get("url").and_then(|u| u.as_str()).unwrap_or("").to_string();
            act_page_title = st.get("title").and_then(|t| t.as_str()).unwrap_or("").to_string();
        }
        let cur_url = act_page_url.as_str();
        if let Err(taint_err) = state.leases.check_origin_and_taint(tid, cur_url, true).await {
            let elapsed_us = start.elapsed().as_micros() as u64;
            let elapsed = (elapsed_us as f64 / 10.0).round() / 100.0;
            state.telemetry.record_request(
                &trace_id, "/act", agent.as_deref(), None, 403,
                Some("TAINTED_LEASE"), false, false, None, elapsed_us, None,
            );
            return TargetError::PolicyDenied(taint_err).into_response_traced(
                &trace_id,
                elapsed,
                OpClass::Mutating,
                false,
            );
        }
        if let Some(hitl_msg) = safety::check_hitl_irreversible(&params.action, params.target.as_deref(), Some(&cur_url)) {
            // A-19: Never allow plain `force=true` to bypass HITL; require explicit X-Station-HITL-Token if configured!
            let hitl_secret = std::env::var("STATION_HITL_TOKEN").ok().filter(|s| !s.trim().is_empty());
            let hitl_hdr = headers.get("x-station-hitl-token").and_then(|v| v.to_str().ok()).unwrap_or("");
            let hitl_ok = match hitl_secret {
                Some(ref expected) => !hitl_hdr.is_empty() && hitl_hdr == expected,
                None => false,
            };
            if !hitl_ok {
                let elapsed_us = start.elapsed().as_micros() as u64;
                let elapsed = (elapsed_us as f64 / 10.0).round() / 100.0;
                state.telemetry.record_request(
                    &trace_id, "/act", agent.as_deref(), None, 403,
                    Some("APPROVAL_REQUIRED"), false, false, None, elapsed_us, None,
                );
                return (
                    StatusCode::FORBIDDEN,
                    Json(json!({
                        "ok": false,
                        "trace_id": trace_id,
                        "fault_class": "APPROVAL_REQUIRED",
                        "human_approval_required": true,
                        "error": hitl_msg,
                        "latency_ms": elapsed,
                    })),
                );
            }
        }
        if state.leases.is_read_only(tid).await {
            if let Err(msg) = safety::check_write_policy(true, OpClass::Mutating, None) {
                let elapsed_us = start.elapsed().as_micros() as u64;
                let elapsed = (elapsed_us as f64 / 10.0).round() / 100.0;
                state.telemetry.record_request(
                    &trace_id, "/act", agent.as_deref(), None, 403,
                    Some("POLICY_DENIED"), false, false, None, elapsed_us, None,
                );
                return TargetError::PolicyDenied(msg).into_response_traced(
                    &trace_id,
                    elapsed,
                    OpClass::Mutating,
                    false,
                );
            }
        }
    }

    let action = params.action.to_lowercase();
    let raw_target = params.target.as_deref().unwrap_or("").trim().to_string();
    let val_str = params.value.as_deref().unwrap_or("").to_string();
    let use_trusted = params.trusted.unwrap_or(true);

    // Execute via Station v3 Trusted CDP Input path (`event.isTrusted === true`) by default.
    let outcome: Result<Value, String> = if !use_trusted {
        let js = dom::build_act_js(&params);
        client.eval_js(&js, 15000).await
    } else if action == "scroll" || action == "select" || action == "focus" {
        let js = dom::build_isolated_prepare_fill_or_fallback_js(&action, &raw_target, &val_str);
        client.eval_isolated(&js, 12000).await
    } else if let Some(ax_bid) = dom::parse_ax_ref(&raw_target) {
        // Native C++ backendDOMNodeId resolution (works in Closed Shadow DOM & OOPIF iframes!)
        match client
            .resolve_ax_node_center(ax_bid, params.session_id.as_deref())
            .await
        {
            Ok((cx, cy)) => match action.as_str() {
                "click" => client
                    .dispatch_trusted_click(cx, cy)
                    .await
                    .map(|_| json!({"ok": true, "action": "click", "target": raw_target, "trusted": true, "x": cx.round(), "y": cy.round()})),
                "hover" => client
                    .dispatch_trusted_hover(cx, cy)
                    .await
                    .map(|_| json!({"ok": true, "action": "hover", "target": raw_target, "trusted": true})),
                "fill" | "type" => match client.dispatch_trusted_click(cx, cy).await {
                    Ok(_) => client
                        .dispatch_trusted_text(&val_str)
                        .await
                        .map(|_| json!({"ok": true, "action": "fill", "target": raw_target, "trusted": true, "chars": val_str.len()})),
                    Err(e) => Err(e),
                },
                "press" => {
                    let _ = client.dispatch_trusted_click(cx, cy).await;
                    let key = if val_str.is_empty() { "Enter" } else { &val_str };
                    client
                        .dispatch_trusted_key(key)
                        .await
                        .map(|_| json!({"ok": true, "action": "press", "key": key, "trusted": true}))
                }
                _ => Ok(json!({"ok": false, "error": format!("Unsupported action '{}'", action)})),
            },
            Err(e) => Ok(json!({"ok": false, "error": format!("AX target '{}' resolution failed: {}", raw_target, e)})),
        }
    } else if action == "press" && raw_target.is_empty() {
        let key = if val_str.is_empty() { "Enter" } else { &val_str };
        client
            .dispatch_trusted_key(key)
            .await
            .map(|_| json!({"ok": true, "action": "press", "key": key, "trusted": true}))
    } else {
        // Resolve `@eN` / CSS / Open Shadow DOM inside Isolated World, then fire trusted CDP Input.*
        let resolve_js = dom::build_isolated_resolve_target_js(&raw_target);
        match client.eval_isolated(&resolve_js, 10000).await {
            Ok(resolved) => {
                if !resolved.get("ok").and_then(|b| b.as_bool()).unwrap_or(false) {
                    Ok(resolved)
                } else {
                    let cx = resolved.get("cx").and_then(|v| v.as_f64()).unwrap_or(0.0);
                    let cy = resolved.get("cy").and_then(|v| v.as_f64()).unwrap_or(0.0);
                    let tag = resolved.get("tag").and_then(|v| v.as_str()).unwrap_or("").to_string();
                    let text = resolved.get("text").and_then(|v| v.as_str()).unwrap_or("").to_string();
                    let url = resolved.get("url").and_then(|v| v.as_str()).unwrap_or("").to_string();
                    match action.as_str() {
                        "click" => client
                            .dispatch_trusted_click(cx, cy)
                            .await
                            .map(|_| json!({"ok": true, "action": "click", "tag": tag, "text": text, "url": url, "trusted": true})),
                        "hover" => client
                            .dispatch_trusted_hover(cx, cy)
                            .await
                            .map(|_| json!({"ok": true, "action": "hover", "tag": tag, "trusted": true})),
                        "fill" | "type" => {
                            let is_fillable = resolved.get("is_input").and_then(|b| b.as_bool()).unwrap_or(false)
                                || resolved.get("is_contenteditable").and_then(|b| b.as_bool()).unwrap_or(false);
                            if !is_fillable {
                                Ok(json!({"ok": false, "error": format!("Element <{}> is not an input, textarea, or contenteditable", tag)}))
                            } else {
                                let _ = client.dispatch_trusted_click(cx, cy).await;
                                // S-14: Use native trusted Select-All + Backspace first (React 18/19 Fiber safe),
                                // with isolated fallback clear if needed, then trusted Input.insertText.
                                if client.dispatch_trusted_select_all_backspace().await.is_err() {
                                    let clear_js = dom::build_isolated_prepare_fill_or_fallback_js("clear_for_fill", &raw_target, "");
                                    let _ = client.eval_isolated(&clear_js, 4000).await;
                                }
                                client
                                    .dispatch_trusted_text(&val_str)
                                    .await
                                    .map(|_| json!({"ok": true, "action": "fill", "tag": tag, "chars": val_str.len(), "trusted": true}))
                            }
                        }
                        "press" => {
                            let _ = client.dispatch_trusted_click(cx, cy).await;
                            let key = if val_str.is_empty() { "Enter" } else { &val_str };
                            client
                                .dispatch_trusted_key(key)
                                .await
                                .map(|_| json!({"ok": true, "action": "press", "key": key, "tag": tag, "trusted": true}))
                        }
                        _ => Ok(json!({"ok": false, "error": format!("Unsupported action '{}'. Expected click, fill, press, select, hover, focus, or scroll.", action)})),
                    }
                }
            }
            Err(e) => Err(e),
        }
    };

    match outcome {
        Ok(val) => {
            let inner_ok = val.get("ok").and_then(|b| b.as_bool()).unwrap_or(true);
            let inner_err = val.get("error").and_then(|s| s.as_str()).map(String::from);
            let final_url = val
                .get("url")
                .and_then(|u| u.as_str())
                .filter(|s| !s.is_empty())
                .unwrap_or(act_page_url.as_str());
            let act_text = val.get("text").and_then(|s| s.as_str()).unwrap_or("");
            // For /act, full body text isn't fetched; supply a minimal non-empty marker on http(s) URLs
            // unless act_text already has content, so active pages aren't mislabeled EMPTY_LOAD.
            let excerpt_for_pv = if !act_text.is_empty() {
                act_text.to_string()
            } else if final_url.starts_with("http://") || final_url.starts_with("https://") {
                "active interactive page action target".to_string()
            } else {
                String::new()
            };
            let pv = classify_telemetry_page_validity(final_url, &act_page_title, &excerpt_for_pv, None);
            let domain = url_domain(final_url);
            let elapsed_us = start.elapsed().as_micros() as u64;
            let elapsed = (elapsed_us as f64 / 10.0).round() / 100.0;
            // Close the previously empty `selector_runs` SQLite telemetry loop!
            if !raw_target.is_empty() {
                state.telemetry.record_selector_run(
                    &trace_id,
                    domain.unwrap_or("unknown"),
                    agent.as_deref().unwrap_or("ad_hoc"),
                    &raw_target,
                    0,
                    if inner_ok { 1 } else { 0 },
                    pv.as_str(),
                    inner_ok,
                    None,
                );
            }
            state.telemetry.record_request(
                &trace_id,
                "/act",
                agent.as_deref(),
                domain,
                if inner_ok { 200 } else { 422 },
                if inner_ok { None } else { Some("SELECTOR_DRIFT") },
                false,
                false,
                Some(pv.as_str()),
                elapsed_us,
                None,
            );
            (
                StatusCode::OK,
                Json(json!({
                    "ok": inner_ok,
                    "trace_id": trace_id,
                    "epoch": client.current_epoch(),
                    "page_validity": pv.as_str(),
                    "data": val,
                    "error": inner_err,
                    "latency_ms": elapsed,
                })),
            )
        }
        Err(err) => {
            let sent = !is_pre_send_error(&err);
            let cls = classify_error(&err, OpClass::Mutating, sent);
            let post_epoch = client.current_epoch();
            let navigated_during_timeout = sent && post_epoch > current_epoch && !client.is_crashed();
            let elapsed_us = start.elapsed().as_micros() as u64;
            let elapsed = (elapsed_us as f64 / 10.0).round() / 100.0;
            let domain = url_domain(&act_page_url);
            let pv = if act_page_url.is_empty() {
                PageValidity::Unknown
            } else {
                classify_telemetry_page_validity(
                    &act_page_url,
                    &act_page_title,
                    if act_page_url.starts_with("http") { "active interactive page" } else { "" },
                    None,
                )
            };
            if navigated_during_timeout {
                // Post-timeout reconciliation proved navigation occurred -> action landed cleanly!
                state.telemetry.record_request(
                    &trace_id, "/act", agent.as_deref(), domain, 200,
                    None, false, false, Some(pv.as_str()), elapsed_us, Some("post_timeout_epoch_reconciled"),
                );
                return (
                    StatusCode::OK,
                    Json(json!({
                        "ok": true,
                        "trace_id": trace_id,
                        "epoch": post_epoch,
                        "reconciled": true,
                        "data": { "action": action, "navigated": true },
                        "latency_ms": elapsed,
                    })),
                );
            }
            if !raw_target.is_empty() {
                state.telemetry.record_selector_run(
                    &trace_id,
                    domain.unwrap_or("unknown"),
                    agent.as_deref().unwrap_or("ad_hoc"),
                    &raw_target,
                    0,
                    0,
                    pv.as_str(),
                    false,
                    None,
                );
            }
            state.telemetry.record_request(
                &trace_id,
                "/act",
                agent.as_deref(),
                domain,
                cls.http_status,
                Some(cls.fault_class.as_str()),
                cls.retryable,
                cls.side_effect_uncertain,
                Some(pv.as_str()),
                elapsed_us,
                None,
            );
            build_error_response(&trace_id, elapsed, &err, OpClass::Mutating, sent, pv)
        }
    }
}

async fn read_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> impl IntoResponse {
    let start = Instant::now();
    let trace_id = resolve_trace_id(&headers);
    let req: ReadRequest = if body.is_empty() {
        ReadRequest::default()
    } else {
        serde_json::from_slice(&body).unwrap_or_default()
    };
    let agent = resolve_agent_id(&headers, req.agent_id.as_deref());
    let max_chars = req.max_chars.unwrap_or(40_000);
    let js = dom::build_read_js(max_chars);

    // Optional ephemeral background URL read: opens URL in background tab, waits for load, extracts Markdown, closes tab.
    if let Some(ref url) = req.url.as_ref().filter(|u| !u.trim().is_empty()) {
        if let Err(e) = check_url(url) {
            return (StatusCode::BAD_REQUEST, Json(json!({ "ok": false, "error": e })));
        }
        let created = if let Some(wid) = req.window_id {
            match state
                .browser_mgr
                .create_tab_in_window(&state.browser_cdp, wid, url, true)
                .await
            {
                Ok(t) => t,
                Err(e) => return (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "ok": false, "error": e }))),
            }
        } else {
            match state
                .browser_mgr
                .create_tab_opts(url, true, Some(&state.browser_cdp))
                .await
            {
                Ok(t) => t,
                Err(e) => return (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "ok": false, "error": e }))),
            }
        };
        let wait_budget = Duration::from_millis(req.wait_ms.unwrap_or(2200).clamp(200, 15000));
        let poll_start = Instant::now();
        while poll_start.elapsed() < wait_budget {
            tokio::time::sleep(Duration::from_millis(250)).await;
            if let Ok(state_val) = eval_resolved(&state, Some(&created.id), None, None, false, true, "document.readyState", 2000).await {
                if state_val.as_str() == Some("complete") {
                    // Brief settle window for SPA hydration
                    tokio::time::sleep(Duration::from_millis(350)).await;
                    break;
                }
            }
        }
        let read_res = eval_resolved(&state, Some(&created.id), None, None, false, true, &js, 15000).await;
        close_tab_and_cleanup(&state, &created.id).await;

        return match read_res {
            Ok(val) => {
                let url_str = val.get("url").and_then(|v| v.as_str()).unwrap_or("");
                let title_str = val.get("title").and_then(|v| v.as_str()).unwrap_or("");
                let md_str = val.get("markdown").and_then(|v| v.as_str()).unwrap_or("");
                let pv = classify_telemetry_page_validity(url_str, title_str, md_str, None);
                let domain = url_domain(url_str);
                let elapsed_us = start.elapsed().as_micros() as u64;
                let elapsed = (elapsed_us as f64 / 10.0).round() / 100.0;
                state.telemetry.record_request(
                    &trace_id,
                    "/read",
                    agent.as_deref(),
                    domain,
                    200,
                    None,
                    false,
                    false,
                    Some(pv.as_str()),
                    elapsed_us,
                    None,
                );
                (
                    StatusCode::OK,
                    Json(json!({
                        "ok": true,
                        "trace_id": trace_id,
                        "page_validity": pv.as_str(),
                        "data": val,
                        "latency_ms": elapsed,
                    })),
                )
            }
            Err(e) => {
                let elapsed = (start.elapsed().as_secs_f64() * 1000.0 * 100.0).round() / 100.0;
                e.into_response(elapsed)
            }
        };
    }

    match eval_resolved(
        &state,
        req.target_id.as_deref(),
        req.session.as_deref(),
        agent.as_deref(),
        false,
        false,
        &js,
        15000,
    )
    .await
    {
        Ok(val) => {
            let url_str = val.get("url").and_then(|v| v.as_str()).unwrap_or("");
            let title_str = val.get("title").and_then(|v| v.as_str()).unwrap_or("");
            let md_str = val.get("markdown").and_then(|v| v.as_str()).unwrap_or("");
            let pv = classify_telemetry_page_validity(url_str, title_str, md_str, None);
            let domain = url_domain(url_str);
            let elapsed_us = start.elapsed().as_micros() as u64;
            let elapsed = (elapsed_us as f64 / 10.0).round() / 100.0;
            state.telemetry.record_request(
                &trace_id,
                "/read",
                agent.as_deref(),
                domain,
                200,
                None,
                false,
                false,
                Some(pv.as_str()),
                elapsed_us,
                None,
            );
            (
                StatusCode::OK,
                Json(json!({
                    "ok": true,
                    "trace_id": trace_id,
                    "page_validity": pv.as_str(),
                    "data": val,
                    "latency_ms": elapsed,
                })),
            )
        }
        Err(e) => {
            let elapsed = (start.elapsed().as_secs_f64() * 1000.0 * 100.0).round() / 100.0;
            e.into_response(elapsed)
        }
    }
}

async fn upload_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<UploadRequest>,
) -> impl IntoResponse {
    let start = Instant::now();
    if req.files.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "ok": false, "error": "files array cannot be empty" })),
        );
    }

    let agent = resolve_agent_id(&headers, req.agent_id.as_deref());
    let force = req.force.unwrap_or(false);

    let (resolved_tid, client) = match resolve_client(
        &state,
        req.target_id.as_deref(),
        req.session.as_deref(),
        agent.as_deref(),
        true,
        force,
    )
    .await
    {
        Ok(c) => c,
        Err(e) => {
            let elapsed = (start.elapsed().as_secs_f64() * 1000.0 * 100.0).round() / 100.0;
            return e.into_response(elapsed);
        }
    };

    // Serialize multi-step uploads per tab so concurrent uploads never race.
    let lock_key = resolved_tid.clone().unwrap_or_else(|| "__main__".to_string());
    if let Some(ref tid) = resolved_tid {
        let cur_url = page_status(&client)
            .await
            .ok()
            .and_then(|v| v.get("url").and_then(|u| u.as_str()).map(String::from))
            .unwrap_or_default();
        if let Err(taint_err) = state.leases.check_origin_and_taint(tid, &cur_url, true).await {
            let elapsed = (start.elapsed().as_secs_f64() * 1000.0 * 100.0).round() / 100.0;
            return (
                StatusCode::FORBIDDEN,
                Json(json!({
                    "ok": false,
                    "fault_class": "TAINTED_LEASE",
                    "error": taint_err,
                    "latency_ms": elapsed,
                })),
            );
        }
    }
    let tab_mutex = state.leases.tab_lock(&lock_key).await;
    let _upload_guard = tab_mutex.lock().await;

    // Validate all local paths upfront before touching the browser.
    let mut canonical_paths: Vec<String> = Vec::with_capacity(req.files.len());
    for path_str in &req.files {
        let path = PathBuf::from(path_str);
        let meta = match std::fs::metadata(&path) {
            Ok(m) if m.is_file() => m,
            _ => {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(json!({ "ok": false, "error": format!("File not found or not a regular file: {}", path_str) })),
                );
            }
        };
        if meta.len() > 200 * 1024 * 1024 {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "ok": false, "error": "File exceeds 200 MB safety cap" })),
            );
        }
        canonical_paths.push(
            std::fs::canonicalize(&path)
                .unwrap_or(path)
                .to_string_lossy()
                .to_string(),
        );
    }

    // Station v3 Fast Path (S-10): Native C++ `DOM.setFileInputFiles` supporting CSS, @eN, @axN, and Shadow DOM!
    let raw_sel = req.selector.as_deref().unwrap_or("input[type=\"file\"]");
    if let Ok(true) = client.set_file_input_files(raw_sel, &canonical_paths).await {
        let elapsed = (start.elapsed().as_secs_f64() * 1000.0 * 100.0).round() / 100.0;
        return (
            StatusCode::OK,
            Json(json!({
                "ok": true,
                "method": "cdp_native_set_file_input_files",
                "count": canonical_paths.len(),
                "files": canonical_paths,
                "latency_ms": elapsed,
            })),
        );
    }

    if let Err(e) = client.eval_js("window.__stationUploadFiles = []; true", 5000).await {
        return (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "ok": false, "error": e })));
    }

    const CHUNK_SIZE: usize = 512 * 1024; // 512 KB binary -> ~683 KB base64 per CDP call
    for path_str in &req.files {
        let path = PathBuf::from(path_str);
        let meta = match std::fs::metadata(&path) {
            Ok(m) if m.is_file() => m,
            _ => {
                let _ = client.eval_js("window.__stationUploadFiles = null; true", 2000).await;
                return (
                    StatusCode::BAD_REQUEST,
                    Json(json!({ "ok": false, "error": format!("File not found or not a regular file: {}", path_str) })),
                );
            }
        };
        if meta.len() > 200 * 1024 * 1024 {
            let _ = client.eval_js("window.__stationUploadFiles = null; true", 2000).await;
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "ok": false, "error": "File exceeds 200 MB safety cap" })),
            );
        }
        let bytes = match std::fs::read(&path) {
            Ok(b) => b,
            Err(e) => {
                let _ = client.eval_js("window.__stationUploadFiles = null; true", 2000).await;
                return (
                    StatusCode::BAD_REQUEST,
                    Json(json!({ "ok": false, "error": format!("Failed to read {}: {}", path_str, e) })),
                );
            }
        };

        let _ = client.eval_js("window.__stationUploadParts = []; true", 5000).await;
        for chunk in bytes.chunks(CHUNK_SIZE) {
            let b64 = base64::engine::general_purpose::STANDARD.encode(chunk);
            let b64_json = serde_json::to_string(&b64).unwrap_or_else(|_| "\"\"".into());
            let push_js = format!(
                "window.__stationUploadParts.push(Uint8Array.from(atob({}), c => c.charCodeAt(0))); true",
                b64_json
            );
            if let Err(e) = client.eval_js(&push_js, 15000).await {
                return (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "ok": false, "error": e })));
            }
        }

        let filename = path.file_name().and_then(|n| n.to_str()).unwrap_or("upload.bin");
        let mime = dom::mime_for_filename(filename);
        let name_json = serde_json::to_string(filename).unwrap_or_else(|_| "\"upload.bin\"".into());
        let mime_json = serde_json::to_string(mime).unwrap_or_else(|_| "\"application/octet-stream\"".into());
        let finalize_js = format!(
            "window.__stationUploadFiles.push(new File(window.__stationUploadParts, {}, {{ type: {} }})); window.__stationUploadParts = null; true",
            name_json, mime_json
        );
        if let Err(e) = client.eval_js(&finalize_js, 10000).await {
            return (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "ok": false, "error": e })));
        }
    }

    let attach_js = dom::build_upload_attach_js(req.selector.as_deref().unwrap_or("input[type=\"file\"]"));
    match client.eval_js(&attach_js, 10000).await {
        Ok(val) => {
            let ok = val.get("ok").and_then(|b| b.as_bool()).unwrap_or(false);
            let err = val.get("error").and_then(|s| s.as_str()).map(String::from);
            (
                StatusCode::OK,
                Json(json!({
                    "ok": ok,
                    "data": val,
                    "error": err,
                    "latency_ms": (start.elapsed().as_secs_f64() * 1000.0 * 100.0).round() / 100.0,
                })),
            )
        }
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "ok": false, "error": e })),
        ),
    }
}

async fn new_tab_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(payload): Json<NavigateRequest>,
) -> impl IntoResponse {
    let agent = resolve_agent_id(&headers, payload.agent_id.as_deref());

    if payload.new_window.unwrap_or(false) {
        if let Err(e) = check_url_or_blank(&payload.url) {
            return (StatusCode::BAD_REQUEST, Json(json!({ "ok": false, "error": e })));
        }
        let seq = state.window_seq.fetch_add(1, Ordering::Relaxed);
        let created = match state
            .browser_mgr
            .create_window(
                &state.browser_cdp,
                CreateWindowOpts {
                    url: payload.url.clone(),
                    width: payload.width,
                    height: payload.height,
                    left: payload.left,
                    top: payload.top,
                    state: payload.state.clone(),
                    background: payload.background.unwrap_or(false),
                    isolated: payload.isolated.unwrap_or(false),
                    cascade_index: seq,
                },
            )
            .await
        {
            Ok(c) => c,
            Err(e) => return (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "ok": false, "error": e }))),
        };
        let lease = if let Some(ref a) = agent {
            state
                .leases
                .acquire(
                    a,
                    &created.target.id,
                    created.window_id,
                    created.browser_context_id.clone(),
                    payload.label.clone(),
                    payload.ttl_ms,
                )
                .await
                .ok()
        } else {
            None
        };
        return (
            StatusCode::OK,
            Json(json!({
                "ok": true,
                "window_id": created.window_id,
                "bounds": created.bounds,
                "browser_context_id": created.browser_context_id,
                "tab": created.target,
                "target": created.target,
                "lease": lease,
            })),
        );
    }

    if let Err(e) = check_url(&payload.url) {
        return (StatusCode::BAD_REQUEST, Json(json!({ "ok": false, "error": e })));
    }
    let bg = payload.background.unwrap_or(false);
    let created = if let Some(wid) = payload.window_id {
        state
            .browser_mgr
            .create_tab_in_window(&state.browser_cdp, wid, &payload.url, bg)
            .await
    } else {
        state
            .browser_mgr
            .create_tab_opts(&payload.url, bg, Some(&state.browser_cdp))
            .await
    };
    match created {
        Ok(target) => {
            let wid = match payload.window_id {
                Some(w) => Some(w),
                None => state
                    .browser_mgr
                    .get_window_for_target(&state.browser_cdp, &target.id)
                    .await
                    .ok()
                    .map(|(w, _)| w),
            };
            let lease = if let Some(ref a) = agent {
                state
                    .leases
                    .acquire(a, &target.id, wid, None, payload.label.clone(), payload.ttl_ms)
                    .await
                    .ok()
            } else {
                None
            };
            (
                StatusCode::OK,
                Json(json!({
                    "ok": true,
                    "window_id": wid,
                    "tab": target,
                    "lease": lease,
                })),
            )
        }
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "ok": false, "error": e }))),
    }
}

async fn activate_tab_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(payload): Json<TabActionRequest>,
) -> impl IntoResponse {
    let agent = resolve_agent_id(&headers, payload.agent_id.as_deref());
    let force = payload.force.unwrap_or(false);
    if let Err(conflict) = state
        .leases
        .check_access(&payload.target_id, agent.as_deref(), true, force)
        .await
    {
        return TargetError::Conflict(conflict).into_response(0.0);
    }
    let _ = state.browser_mgr.activate_tab(&payload.target_id).await;
    (StatusCode::OK, Json(json!({ "ok": true })))
}

async fn close_tab_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(payload): Json<TabActionRequest>,
) -> impl IntoResponse {
    let agent = resolve_agent_id(&headers, payload.agent_id.as_deref());
    let force = payload.force.unwrap_or(false);
    if let Err(conflict) = state
        .leases
        .check_access(&payload.target_id, agent.as_deref(), true, force)
        .await
    {
        return TargetError::Conflict(conflict).into_response(0.0);
    }
    close_tab_and_cleanup(&state, &payload.target_id).await;
    (StatusCode::OK, Json(json!({ "ok": true })))
}

async fn command_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(payload): Json<CommandRequest>,
) -> impl IntoResponse {
    let start = Instant::now();
    let trace_id = resolve_trace_id(&headers);
    let code = payload.code.unwrap_or_default();
    let timeout = payload.timeout.unwrap_or(30000);
    let action = payload.action.as_deref().unwrap_or("exec");
    let explicit_ro = payload.read_only.unwrap_or(false);
    let op_class = if explicit_ro { OpClass::ReadOnly } else { OpClass::Mutating };

    let session = payload.session.as_deref();
    let target_id = payload.target_id.as_deref();
    let agent = resolve_agent_id(&headers, payload.agent_id.as_deref());
    let force = payload.force.unwrap_or(false);

    let (resolved_tid, client) = match resolve_client(
        &state,
        target_id,
        session,
        agent.as_deref(),
        true,
        force,
    )
    .await
    {
        Ok(pair) => pair,
        Err(TargetError::Conflict(conflict)) => {
            let elapsed_us = start.elapsed().as_micros() as u64;
            let latency_rounded = (elapsed_us as f64 / 10.0).round() / 100.0;
            state.telemetry.record_request(
                &trace_id, "/command", agent.as_deref(), session, 409,
                Some("CONFLICT"), false, false, None, elapsed_us, None,
            );
            return build_conflict_response(&trace_id, latency_rounded, conflict);
        }
        Err(other) => {
            let elapsed_us = start.elapsed().as_micros() as u64;
            let latency_rounded = (elapsed_us as f64 / 10.0).round() / 100.0;
            let msg = match &other {
                TargetError::BadRequest(m) | TargetError::PolicyDenied(m) => m.clone(),
                TargetError::Conflict(c) => c.to_error_string(),
            };
            let cls = classify_error(&msg, op_class, false);
            state.telemetry.record_request(
                &trace_id, "/command", agent.as_deref(), session, cls.http_status,
                Some(cls.fault_class.as_str()), cls.retryable, false, None, elapsed_us, None,
            );
            // Keep HTTP 200 for legacy /command error callers, while embedding full v2 error contract fields!
            return (
                StatusCode::OK,
                Json(json!({
                    "ok": false,
                    "trace_id": trace_id,
                    "data": Value::Null,
                    "error": msg,
                    "code": cls.code,
                    "fault_class": cls.fault_class.as_str(),
                    "retryable": cls.retryable,
                    "side_effect_uncertain": false,
                    "page_validity": PageValidity::Unknown.as_str(),
                    "recovery_hint": cls.recovery_hint,
                    "latency_ms": latency_rounded,
                })),
            );
        }
    };

    // S-02: Enforce Origin-Scoped Capability Lease & Monotonic Taint on `/command` before any JS runs!
    if let Some(ref tid) = resolved_tid {
        let cur_url = page_status(&client)
            .await
            .ok()
            .and_then(|v| v.get("url").and_then(|u| u.as_str()).map(String::from))
            .unwrap_or_default();
        if let Err(taint_err) = state.leases.check_origin_and_taint(tid, &cur_url, true).await {
            let elapsed_us = start.elapsed().as_micros() as u64;
            let latency_rounded = (elapsed_us as f64 / 10.0).round() / 100.0;
            state.telemetry.record_request(
                &trace_id, "/command", agent.as_deref(), session, 403,
                Some("TAINTED_LEASE"), false, false, None, elapsed_us, None,
            );
            return (
                StatusCode::FORBIDDEN,
                Json(json!({
                    "ok": false,
                    "trace_id": trace_id,
                    "fault_class": "TAINTED_LEASE",
                    "error": taint_err,
                    "latency_ms": latency_rounded,
                })),
            );
        }
        if state.leases.is_read_only(tid).await && !explicit_ro {
            if let Err(msg) = safety::check_write_policy(true, OpClass::Mutating, None) {
                let elapsed_us = start.elapsed().as_micros() as u64;
                let latency_rounded = (elapsed_us as f64 / 10.0).round() / 100.0;
                state.telemetry.record_request(
                    &trace_id, "/command", agent.as_deref(), session, 403,
                    Some("POLICY_DENIED"), false, false, None, elapsed_us, None,
                );
                return build_error_response(
                    &trace_id, latency_rounded, &msg, OpClass::Mutating, false, PageValidity::Unknown,
                );
            }
        }
    }

    let res: Result<Value, String> = if action == "raw" {
        let method = payload.method.as_deref().unwrap_or("Runtime.evaluate");
        match client
            .send_raw_command(method, payload.params.unwrap_or_else(|| json!({})), timeout)
            .await
        {
            Ok(resp) => {
                if let Some(err) = resp.get("error") {
                    Err(err
                        .get("message")
                        .and_then(|m| m.as_str())
                        .unwrap_or("CDP error")
                        .to_string())
                } else if method == "Runtime.evaluate" {
                    extract_eval_result(&resp)
                } else {
                    Ok(resp.get("result").cloned().unwrap_or(resp))
                }
            }
            Err(e) => Err(e),
        }
    } else if explicit_ro {
        client.eval_js_readonly(&code, timeout).await
    } else {
        client.eval_js(&code, timeout).await
    };

    let elapsed_us = start.elapsed().as_micros() as u64;
    let latency_rounded = (elapsed_us as f64 / 10.0).round() / 100.0;

    match res {
        Ok(val) => {
            state.telemetry.record_request(
                &trace_id, "/command", agent.as_deref(), session, 200,
                None, false, false, None, elapsed_us, None,
            );
            (
                StatusCode::OK,
                Json(json!({
                    "ok": true,
                    "trace_id": trace_id,
                    "data": val,
                    "error": Value::Null,
                    "latency_ms": latency_rounded,
                })),
            )
        }
        Err(err) => {
            let sent = !is_pre_send_error(&err);
            let cls = classify_error(&err, op_class, sent);
            state.telemetry.record_request(
                &trace_id, "/command", agent.as_deref(), session, cls.http_status,
                Some(cls.fault_class.as_str()), cls.retryable, cls.side_effect_uncertain,
                None, elapsed_us, None,
            );
            // Preserves legacy HTTP 200 on /command JS errors while shipping the full v2 contract!
            (
                StatusCode::OK,
                Json(json!({
                    "ok": false,
                    "trace_id": trace_id,
                    "data": Value::Null,
                    "error": err,
                    "code": cls.code,
                    "fault_class": cls.fault_class.as_str(),
                    "retryable": cls.retryable,
                    "side_effect_uncertain": cls.side_effect_uncertain,
                    "page_validity": PageValidity::Unknown.as_str(),
                    "recovery_hint": cls.recovery_hint,
                    "latency_ms": latency_rounded,
                })),
            )
        }
    }
}

async fn inject_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(payload): Json<InjectRequest>,
) -> impl IntoResponse {
    let start = Instant::now();
    let auto_send = payload.auto_send.unwrap_or(true);
    let agent = resolve_agent_id(&headers, payload.agent_id.as_deref());
    let force = payload.force.unwrap_or(false);

    let (resolved_tid, client) = match resolve_client(
        &state,
        payload.target_id.as_deref(),
        payload.session.as_deref(),
        agent.as_deref(),
        true,
        force,
    )
    .await
    {
        Ok(c) => c,
        Err(e) => {
            let elapsed = (start.elapsed().as_secs_f64() * 1000.0 * 100.0).round() / 100.0;
            return e.into_response(elapsed);
        }
    };

    // S-02: Block /inject on tainted or read_only leases!
    if let Some(ref tid) = resolved_tid {
        let cur_url = page_status(&client)
            .await
            .ok()
            .and_then(|v| v.get("url").and_then(|u| u.as_str()).map(String::from))
            .unwrap_or_default();
        if let Err(taint_err) = state.leases.check_origin_and_taint(tid, &cur_url, true).await {
            return (
                StatusCode::FORBIDDEN,
                Json(json!({ "ok": false, "fault_class": "TAINTED_LEASE", "error": taint_err })),
            );
        }
        if state.leases.is_read_only(tid).await {
            return (
                StatusCode::FORBIDDEN,
                Json(json!({ "ok": false, "fault_class": "POLICY_DENIED", "error": "read_only lease blocks /inject" })),
            );
        }
    }

    let res = gemini::inject_prompt(&client, &payload.prompt, auto_send).await;
    let elapsed = start.elapsed().as_secs_f64() * 1000.0;
    let latency_rounded = (elapsed * 100.0).round() / 100.0;

    match res {
        Ok(data) => (
            StatusCode::OK,
            Json(json!({
                "ok": true,
                "data": data,
                "latency_ms": latency_rounded,
            })),
        ),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({
                "ok": false,
                "error": e,
                "latency_ms": latency_rounded,
            })),
        ),
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Telemetry Lake, Browser Cookie Export, Recipes & Evolve Endpoints
// ─────────────────────────────────────────────────────────────────────────────

async fn health_handler(State(state): State<AppState>) -> impl IntoResponse {
    let sup = state.supervisor.snapshot().await;
    let cdp_alive = state.cdp.is_alive();
    let browser_cdp_alive = state.browser_cdp.is_alive();
    let active_leases = state.leases.list(None).await.len();
    let ok = browser_cdp_alive || cdp_alive;
    let status = if ok { StatusCode::OK } else { StatusCode::SERVICE_UNAVAILABLE };
    (
        status,
        Json(json!({
            "ok": ok,
            "daemon": DAEMON_NAME,
            "version": env!("CARGO_PKG_VERSION"),
            "pid": std::process::id(),
            "port": state.port,
            "cdp_alive": cdp_alive,
            "browser_cdp_alive": browser_cdp_alive,
            "supervisor": sup,
            "active_leases": active_leases,
            "dialogs_healed": state.cdp.dialogs_healed_count(),
            "telemetry_dropped": state.telemetry.dropped_count(),
        })),
    )
}

#[derive(Debug, Default, Deserialize)]
struct TelemetryQuery {
    hours: Option<i64>,
}

async fn telemetry_summary_handler(
    State(state): State<AppState>,
    Query(q): Query<TelemetryQuery>,
) -> impl IntoResponse {
    match state.telemetry.query_summary(q.hours.unwrap_or(24)) {
        Ok(v) => (StatusCode::OK, Json(json!({ "ok": true, "summary": v }))),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "ok": false, "error": e }))),
    }
}

async fn telemetry_anomalies_handler(
    State(state): State<AppState>,
    Query(q): Query<TelemetryQuery>,
) -> impl IntoResponse {
    match state.telemetry.query_anomalies(q.hours.unwrap_or(24)) {
        Ok(v) => (StatusCode::OK, Json(json!({ "ok": true, "anomalies": v }))),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "ok": false, "error": e }))),
    }
}

#[derive(Debug, Default, Deserialize)]
struct CookieExportQuery {
    domain: Option<String>,
    browser_context_id: Option<String>,
}

/// Spike 0A GO: Browser-level Storage.getCookies — requires ZERO open Gemini/domain tabs!
/// Authenticated by X-Station-Token; cookie values are NEVER written to logs or SQLite.
async fn cookies_export_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<CookieExportQuery>,
) -> impl IntoResponse {
    let start = Instant::now();
    let trace_id = resolve_trace_id(&headers);
    // S-02: Block cookie exfiltration if calling X-Station-Agent holds ANY tainted lease!
    if let Some(agent) = resolve_agent_id(&headers, None) {
        if state.leases.agent_has_tainted_lease(&agent).await {
            let elapsed_us = start.elapsed().as_micros() as u64;
            state.telemetry.record_request(
                &trace_id, "/cookies/export", Some(&agent), None, 403,
                Some("TAINTED_LEASE"), false, false, None, elapsed_us, None,
            );
            return (
                StatusCode::FORBIDDEN,
                Json(json!({
                    "ok": false,
                    "trace_id": trace_id,
                    "fault_class": "TAINTED_LEASE",
                    "error": format!("TAINTED_LEASE: agent '{}' holds a tainted tab; /cookies/export blocked until human reset", agent),
                })),
            );
        }
    }
    let domain_filter = q
        .domain
        .as_deref()
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty());

    match state
        .browser_cdp
        .get_cookies_browser(q.browser_context_id.as_deref())
        .await
    {
        Ok(res) => {
            let raw_cookies = res
                .get("cookies")
                .and_then(|c| c.as_array())
                .cloned()
                .unwrap_or_default();
            let filtered: Vec<Value> = if let Some(ref dom) = domain_filter {
                raw_cookies
                    .into_iter()
                    .filter(|c| {
                        c.get("domain")
                            .and_then(|d| d.as_str())
                            .map(|d| {
                                let dl = d.trim_start_matches('.').to_ascii_lowercase();
                                dl == *dom || dl.ends_with(&format!(".{}", dom))
                            })
                            .unwrap_or(false)
                    })
                    .collect()
            } else {
                raw_cookies
            };
            let elapsed_us = start.elapsed().as_micros() as u64;
            state.telemetry.record_request(
                &trace_id,
                "/cookies/export",
                None,
                domain_filter.as_deref(),
                200,
                None,
                false,
                false,
                None,
                elapsed_us,
                None,
            );
            (
                StatusCode::OK,
                Json(json!({
                    "ok": true,
                    "trace_id": trace_id,
                    "count": filtered.len(),
                    "cookies": filtered,
                    "latency_ms": (elapsed_us as f64 / 10.0).round() / 100.0,
                })),
            )
        }
        Err(e) => {
            let elapsed_us = start.elapsed().as_micros() as u64;
            let latency_ms = (elapsed_us as f64 / 10.0).round() / 100.0;
            build_error_response(
                &trace_id,
                latency_ms,
                &e,
                OpClass::ReadOnly,
                false,
                PageValidity::Unknown,
            )
        }
    }
}

async fn recipes_list_handler(State(state): State<AppState>) -> impl IntoResponse {
    let list = recipes::list_recipes(&state.recipes_dir);
    (
        StatusCode::OK,
        Json(json!({
            "ok": true,
            "recipes_dir": state.recipes_dir.display().to_string(),
            "count": list.len(),
            "recipes": list,
        })),
    )
}

#[derive(Debug, Deserialize)]
struct RecipeRunRequest {
    recipe_id: String,
    session: Option<String>,
    target_id: Option<String>,
    agent_id: Option<String>,
    force: Option<bool>,
}

async fn recipe_run_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<RecipeRunRequest>,
) -> impl IntoResponse {
    let start = Instant::now();
    let trace_id = resolve_trace_id(&headers);
    // S-02: Block cookie exfiltration if calling X-Station-Agent holds ANY tainted lease!
    if let Some(agent) = resolve_agent_id(&headers, None) {
        if state.leases.agent_has_tainted_lease(&agent).await {
            let elapsed_us = start.elapsed().as_micros() as u64;
            state.telemetry.record_request(
                &trace_id, "/cookies/export", Some(&agent), None, 403,
                Some("TAINTED_LEASE"), false, false, None, elapsed_us, None,
            );
            return (
                StatusCode::FORBIDDEN,
                Json(json!({
                    "ok": false,
                    "trace_id": trace_id,
                    "fault_class": "TAINTED_LEASE",
                    "error": format!("TAINTED_LEASE: agent '{}' holds a tainted tab; /cookies/export blocked until human reset", agent),
                })),
            );
        }
    }
    let agent = resolve_agent_id(&headers, req.agent_id.as_deref());
    let recipe = match recipes::load_recipe(&state.recipes_dir, &req.recipe_id) {
        Ok(r) => r,
        Err(e) => {
            return build_error_response(&trace_id, 0.0, &e, OpClass::ReadOnly, false, PageValidity::Unknown);
        }
    };

    let (_, client) = match resolve_client(
        &state,
        req.target_id.as_deref(),
        req.session.as_deref().or(Some(recipe.domain.as_str())),
        agent.as_deref(),
        false,
        req.force.unwrap_or(false),
    )
    .await
    {
        Ok(pair) => pair,
        Err(e) => {
            let elapsed = (start.elapsed().as_micros() as f64 / 10.0).round() / 100.0;
            return e.into_response_traced(&trace_id, elapsed, OpClass::ReadOnly, false);
        }
    };

    let js = recipes::build_recipe_eval_js(&recipe);
    match client.eval_js_readonly(&js, recipe.timeout_ms).await {
        Ok(eval_val) => {
            let result = recipes::process_recipe_eval(
                &recipe,
                &eval_val,
                &trace_id,
                Some(&state.telemetry),
                Some(&state.gold_eval_path),
            );
            let elapsed_us = start.elapsed().as_micros() as u64;
            let latency_ms = (elapsed_us as f64 / 10.0).round() / 100.0;
            let (status, fault) = match result.page_validity {
                PageValidity::ChallengeCaptcha => (StatusCode::TOO_MANY_REQUESTS, Some("CHALLENGE_BLOCKED")),
                PageValidity::LoginWall => (StatusCode::UNAUTHORIZED, Some("AUTH_EXPIRED")),
                PageValidity::HttpError | PageValidity::EmptyLoad => (StatusCode::BAD_GATEWAY, Some("CHROME_OFFLINE")),
                _ if result.drift_detected => (StatusCode::UNPROCESSABLE_ENTITY, Some("SELECTOR_DRIFT")),
                _ => (StatusCode::OK, None),
            };
            state.telemetry.record_request(
                &trace_id,
                "/recipe/run",
                agent.as_deref(),
                Some(&recipe.domain),
                status.as_u16(),
                fault,
                false,
                false,
                Some(result.page_validity.as_str()),
                elapsed_us,
                if result.healed_via_fallback { Some("fallback_selector") } else { None },
            );
            (
                status,
                Json(json!({
                    "ok": result.ok,
                    "trace_id": trace_id,
                    "result": result,
                    "fault_class": fault,
                    "retryable": false,
                    "side_effect_uncertain": false,
                    "latency_ms": latency_ms,
                })),
            )
        }
        Err(e) => {
            let elapsed_us = start.elapsed().as_micros() as u64;
            let latency_ms = (elapsed_us as f64 / 10.0).round() / 100.0;
            build_error_response(&trace_id, latency_ms, &e, OpClass::ReadOnly, true, PageValidity::Unknown)
        }
    }
}

async fn evolve_ledger_handler(State(state): State<AppState>) -> impl IntoResponse {
    match evolve::list_ledger(&state.telemetry.db_path, 50) {
        Ok(rows) => (StatusCode::OK, Json(json!({ "ok": true, "entries": rows }))),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "ok": false, "error": e }))),
    }
}

async fn evolve_status_handler(State(state): State<AppState>) -> impl IntoResponse {
    match evolve::status(&state.telemetry.db_path, &state.recipes_dir) {
        Ok(val) => (StatusCode::OK, Json(val)),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "ok": false, "error": e }))),
    }
}

#[derive(Debug, Default, Deserialize)]
struct EvolveTuneRequest {
    dry_run: Option<bool>,
}

async fn evolve_tune_handler(
    State(state): State<AppState>,
    body: Bytes,
) -> impl IntoResponse {
    let req: EvolveTuneRequest = if body.is_empty() {
        EvolveTuneRequest::default()
    } else {
        serde_json::from_slice(&body).unwrap_or_default()
    };
    match evolve::run_tune(&state.telemetry.db_path, &state.recipes_dir, req.dry_run.unwrap_or(false)) {
        Ok(report) => (StatusCode::OK, Json(json!({ "ok": true, "report": report }))),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "ok": false, "error": e }))),
    }
}

#[derive(Debug, Deserialize)]
struct EvolveRollbackRequest {
    ledger_id: i64,
}

async fn evolve_rollback_handler(
    State(state): State<AppState>,
    Json(req): Json<EvolveRollbackRequest>,
) -> impl IntoResponse {
    match evolve::rollback_tuning(&state.telemetry.db_path, &state.recipes_dir, req.ledger_id) {
        Ok(v) => (StatusCode::OK, Json(v)),
        Err(e) => (StatusCode::BAD_REQUEST, Json(json!({ "ok": false, "error": e }))),
    }
}

#[derive(Debug, Deserialize)]
struct TaintResetRequest {
    target_id: String,
    #[serde(default)]
    human_approved: bool,
    #[serde(default)]
    actor: Option<String>,
}

async fn taint_reset_handler(
    State(state): State<AppState>,
    Json(req): Json<TaintResetRequest>,
) -> impl IntoResponse {
    if !req.human_approved {
        return (
            StatusCode::FORBIDDEN,
            Json(json!({
                "ok": false,
                "error": "human_approved=true is required to clear a tainted lease",
            })),
        );
    }
    let cleared = state.leases.reset_taint_by_human(&req.target_id).await;
    let audit_path = crate::telemetry::default_station_home().join("audit.jsonl");
    let actor = req.actor.as_deref().unwrap_or("human_operator");
    let hash = safety::append_audit_event(
        &audit_path,
        "lease_taint_reset",
        actor,
        &format!("target_id={} cleared={}", req.target_id, cleared),
    )
    .ok();
    (
        StatusCode::OK,
        Json(json!({
            "ok": true,
            "target_id": req.target_id,
            "cleared": cleared,
            "audit_hash": hash,
        })),
    )
}

#[derive(Debug, Deserialize)]
struct TabTierRequest {
    target_id: Option<String>,
    session: Option<String>,
    agent_id: Option<String>,
    /// `"human"` | `"agent_fast"` | `"frozen"`
    tier: String,
    #[serde(default)]
    extra_patterns: Vec<String>,
}

async fn tab_tier_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<TabTierRequest>,
) -> impl IntoResponse {
    let start = Instant::now();
    let agent = resolve_agent_id(&headers, req.agent_id.as_deref());
    let (resolved_tid, client) = match resolve_client(
        &state,
        req.target_id.as_deref(),
        req.session.as_deref(),
        agent.as_deref(),
        true,
        false,
    )
    .await
    {
        Ok(pair) => pair,
        Err(e) => {
            let elapsed = (start.elapsed().as_secs_f64() * 1000.0 * 100.0).round() / 100.0;
            return e.into_response(elapsed);
        }
    };

    let tier = req.tier.trim().to_ascii_lowercase();
    let apply_res = match tier.as_str() {
        "human" => {
            let _ = client.set_lifecycle_state(false).await;
            client.clear_agent_fast_blocking().await
        }
        "agent_fast" => {
            let _ = client.set_lifecycle_state(false).await;
            client.apply_agent_fast_blocking(&req.extra_patterns).await
        }
        "frozen" => {
            let _ = client.apply_agent_fast_blocking(&req.extra_patterns).await;
            client.set_lifecycle_state(true).await
        }
        _ => Err(format!("Unsupported tier '{}'. Expected human, agent_fast, or frozen.", tier)),
    };
    if let Err(e) = apply_res {
        return (StatusCode::BAD_REQUEST, Json(json!({ "ok": false, "error": e })));
    }
    if let Some(ref tid) = resolved_tid {
        state.leases.set_tab_tier(tid, &tier).await;
    }
    let elapsed = (start.elapsed().as_secs_f64() * 1000.0 * 100.0).round() / 100.0;
    (
        StatusCode::OK,
        Json(json!({
            "ok": true,
            "target_id": resolved_tid,
            "tier": tier,
            "latency_ms": elapsed,
        })),
    )
}

#[derive(Debug, Default, Deserialize)]
struct TabsMemoryRequest {
    #[serde(default)]
    max_heap_mb: Option<f64>,
    #[serde(default)]
    recycle: Option<bool>,
}

async fn tabs_memory_handler(
    State(state): State<AppState>,
    body: Bytes,
) -> impl IntoResponse {
    let start = Instant::now();
    let req: TabsMemoryRequest = if body.is_empty() {
        TabsMemoryRequest::default()
    } else {
        serde_json::from_slice(&body).unwrap_or_default()
    };
    let mut policy = crate::healer::TabMemoryWatchdogPolicy::default();
    if let Some(cap) = req.max_heap_mb {
        policy.max_js_heap_mb_agent = cap;
    }
    let do_recycle = req.recycle.unwrap_or(false);
    let targets = state.browser_mgr.get_all_targets().await.unwrap_or_default();
    let mut report = Vec::new();
    let mut recycled = Vec::new();

    for t in targets {
        let Some(ws) = t.websocket_debugger_url.as_deref() else {
            continue;
        };
        let tier = state.leases.tab_tier_for(&t.id).await;
        if let Ok(c) = state.tab_pool.get_or_connect(&t.id, ws).await {
            if let Ok(heap_mb) = c.get_js_heap_used_mb().await {
                let over = policy.should_recycle(heap_mb, &tier);
                let mut did_recycle = false;
                if over && do_recycle && t.url.starts_with("http") {
                    // Recycle bloated renderer via Target.createTarget + Target.closeTarget (zero cookie loss + S-04 Lease migration!).
                    let mut create_p = json!({"url": t.url});
                    if let Some(bctx) = state.leases.browser_context_for(&t.id).await {
                        create_p["browserContextId"] = json!(bctx);
                    }
                    if let Ok(created) = state
                        .browser_cdp
                        .send_cdp("Target.createTarget", create_p, 4000)
                        .await
                    {
                        if let Some(new_tid) = created.get("targetId").and_then(|s| s.as_str()) {
                            let _ = state.leases.rebind_target(&t.id, new_tid).await;
                            let _ = state
                                .browser_cdp
                                .send_cdp("Target.closeTarget", json!({"targetId": t.id}), 4000)
                                .await;
                            state.tab_pool.remove(&t.id).await;
                            if tier != "human" {
                                if let Ok(nt) = state.browser_mgr.resolve_strict_target(Some(new_tid), None).await {
                                    if let Some(nws) = nt.websocket_debugger_url.as_deref() {
                                        if let Ok(nc) = state.tab_pool.get_or_connect(new_tid, nws).await {
                                            let _ = nc.apply_agent_fast_blocking(&[]).await;
                                        }
                                    }
                                }
                            }
                            did_recycle = true;
                            recycled.push(json!({"old_target_id": t.id, "new_target_id": new_tid, "heap_mb": heap_mb}));
                            state.telemetry.record_heal(
                                "memory_watchdog",
                                "js_heap_exceeded",
                                "recycle_target_zero_cookie_loss",
                                Some(start.elapsed().as_millis() as u64),
                                true,
                            );
                        }
                    }
                }
                report.push(json!({
                    "target_id": t.id,
                    "url": safety::redact_sensitive(&t.url),
                    "tier": tier,
                    "js_heap_mb": heap_mb,
                    "over_limit": over,
                    "recycled": did_recycle,
                }));
            }
        }
    }

    let elapsed = (start.elapsed().as_secs_f64() * 1000.0 * 100.0).round() / 100.0;
    (
        StatusCode::OK,
        Json(json!({
            "ok": true,
            "tabs": report,
            "recycled_count": recycled.len(),
            "recycled": recycled,
            "latency_ms": elapsed,
        })),
    )
}

async fn mesh_nodes_handler(State(state): State<AppState>) -> impl IntoResponse {
    let start = Instant::now();
    let nodes = state.mesh.list_with_vitals().await;
    let elapsed = (start.elapsed().as_secs_f64() * 1000.0 * 100.0).round() / 100.0;
    (
        StatusCode::OK,
        Json(json!({
            "ok": true,
            "count": nodes.len(),
            "nodes": nodes,
            "latency_ms": elapsed,
        })),
    )
}

async fn mesh_register_handler(
    State(state): State<AppState>,
    Json(node): Json<MeshNode>,
) -> impl IntoResponse {
    if node.node_id.trim().is_empty() || node.base_url.trim().is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "ok": false, "error": "node_id and base_url are required" })),
        );
    }
    match state.mesh.register(node).await {
        Ok(mut saved) => {
            if saved.token.is_some() {
                saved.token = Some("***".to_string());
            }
            (StatusCode::OK, Json(json!({ "ok": true, "node": saved })))
        }
        Err(err) => (
            StatusCode::BAD_REQUEST,
            Json(json!({ "ok": false, "error": err })),
        ),
    }
}

#[derive(Debug, Deserialize)]
struct MeshRouteRequest {
    target: String,
    #[serde(default = "default_mesh_method")]
    method: String,
    path: String,
    #[serde(default)]
    body: Option<Value>,
}

fn default_mesh_method() -> String {
    "POST".to_string()
}

async fn mesh_route_handler(
    State(state): State<AppState>,
    Json(req): Json<MeshRouteRequest>,
) -> impl IntoResponse {
    let start = Instant::now();
    match state.mesh.route(&req.target, &req.method, &req.path, req.body).await {
        Ok(val) => {
            let elapsed = (start.elapsed().as_secs_f64() * 1000.0 * 100.0).round() / 100.0;
            (StatusCode::OK, Json(json!({ "ok": true, "data": val, "latency_ms": elapsed })))
        }
        Err((code, msg)) => {
            let status = StatusCode::from_u16(code).unwrap_or(StatusCode::BAD_GATEWAY);
            (status, Json(json!({ "ok": false, "error": msg })))
        }
    }
}

#[derive(Debug, Deserialize)]
struct PersonaLaunchRequest {
    persona: String,
    #[serde(default = "default_persona_cdp_port")]
    cdp_port: u16,
    #[serde(default)]
    url: Option<String>,
    #[serde(default)]
    socks5_port: Option<Value>,
    #[serde(default)]
    allow_direct: bool,
}

fn default_persona_cdp_port() -> u16 {
    9225
}

pub(crate) fn parse_socks5_port_value(raw: Option<&Value>) -> Result<Option<u16>, String> {
    match raw {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(n)) => {
            let p = n
                .as_u64()
                .ok_or_else(|| "socks5_port must be an integer between 1 and 65535".to_string())?;
            if !(1..=65535).contains(&p) {
                return Err("socks5_port must be between 1 and 65535".to_string());
            }
            Ok(Some(p as u16))
        }
        Some(Value::String(s)) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                return Ok(None);
            }
            let p: u16 = trimmed
                .parse()
                .map_err(|_| format!("Invalid non-numeric socks5_port '{}'", trimmed))?;
            if p == 0 {
                return Err("socks5_port must be between 1 and 65535".to_string());
            }
            Ok(Some(p))
        }
        Some(_) => Err("socks5_port must be a numeric port between 1 and 65535".to_string()),
    }
}

async fn personas_launch_handler(Json(req): Json<PersonaLaunchRequest>) -> impl IntoResponse {
    let start = Instant::now();
    if req.cdp_port == 0 {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "ok": false, "fault_class": "PERSONA_LAUNCH_ERROR", "error": "cdp_port must be > 0" })),
        );
    }
    let socks5_port = match parse_socks5_port_value(req.socks5_port.as_ref()) {
        Ok(p) => p,
        Err(msg) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "ok": false, "fault_class": "PERSONA_LAUNCH_ERROR", "error": msg })),
            );
        }
    };
    if socks5_port.is_none() && !req.allow_direct {
        return (
            StatusCode::FORBIDDEN,
            Json(json!({
                "ok": false,
                "fault_class": "EGRESS_LOCK_FAILED",
                "error": "socks5_port is required for persona browser launch (or pass allow_direct: true explicitly)"
            })),
        );
    }
    match launch_persona_browser(
        &req.persona,
        req.cdp_port,
        req.url.as_deref().unwrap_or("about:blank"),
        socks5_port,
    )
    .await
    {
        Ok(val) => {
            let elapsed = (start.elapsed().as_secs_f64() * 1000.0 * 100.0).round() / 100.0;
            (StatusCode::OK, Json(json!({ "ok": true, "data": val, "latency_ms": elapsed })))
        }
        Err(e) => {
            let (code, fault_class) = if e.contains("EGRESS_LOCK_FAILED") {
                (StatusCode::FORBIDDEN, "EGRESS_LOCK_FAILED")
            } else {
                (StatusCode::BAD_REQUEST, "PERSONA_LAUNCH_ERROR")
            };
            (code, Json(json!({ "ok": false, "fault_class": fault_class, "error": e })))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{classify_telemetry_page_validity, is_main, parse_socks5_port_value};
    use crate::contract::PageValidity;
    use serde_json::json;

    #[test]
    fn is_main_matches_host_and_subdomains_only() {
        assert!(is_main("gemini.google.com", "gemini.google.com"));
        assert!(is_main("www.linkedin.com", "linkedin.com"));
        assert!(!is_main("www.linkedin.com", "instagram.com"));
        assert!(!is_main("notlinkedin.com", "linkedin.com"));
        assert!(!is_main("about:blank", "x.com"));
    }

    #[test]
    fn page_validity_classifies_valid_login_and_captcha_pages() {
        assert_eq!(
            classify_telemetry_page_validity(
                "https://business.facebook.com/latest/inbox/all",
                "Meta Business Suite",
                "Active inbox conversations with customers waiting for a reply today.",
                Some(200),
            ),
            PageValidity::Valid
        );
        assert_eq!(
            classify_telemetry_page_validity(
                "https://accounts.google.com/v3/signin/identifier",
                "Sign in - Google Accounts",
                "Use your Google Account to continue",
                Some(200),
            ),
            PageValidity::LoginWall
        );
        assert_eq!(
            classify_telemetry_page_validity(
                "https://www.instagram.com/accounts/login/",
                "Login • Instagram",
                "Enter your phone number or email",
                Some(200),
            ),
            PageValidity::LoginWall
        );
        assert_eq!(
            classify_telemetry_page_validity(
                "https://www.facebook.com/checkpoint/?next",
                "Checkpoint",
                "Confirm your identity",
                Some(200),
            ),
            PageValidity::LoginWall
        );
        assert_eq!(
            classify_telemetry_page_validity(
                "https://www.upwork.com/nx/find-work/",
                "Security Check",
                "Please verify you are human to continue via recaptcha",
                Some(200),
            ),
            PageValidity::ChallengeCaptcha
        );
    }

    #[test]
    fn socks5_port_parser_rejects_invalid_and_accepts_numeric() {
        assert_eq!(parse_socks5_port_value(None).unwrap(), None);
        assert_eq!(parse_socks5_port_value(Some(&json!(10808))).unwrap(), Some(10808));
        assert_eq!(parse_socks5_port_value(Some(&json!("10809"))).unwrap(), Some(10809));
        assert!(parse_socks5_port_value(Some(&json!("not-a-port"))).is_err());
        assert!(parse_socks5_port_value(Some(&json!(0))).is_err());
        assert!(parse_socks5_port_value(Some(&json!(70000))).is_err());
    }
}
