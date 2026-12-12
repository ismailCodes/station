//! FSM 3 — Per-tab and per-window agent lease coordinator with monotonic TTLs
//! and background orphan/lock reaping.
//!
//! Guarantees:
//! - Concurrent AI agents driving Station never double-own a tab or clobber `@eN` refs.
//! - Expiry uses monotonic `tokio::time::Instant` (immune to NTP jumps & macOS sleep skew).
//! - `read_only` leases hard-block mutating operations at the daemon boundary.
//! - `ephemeral` leases are returned by `reap_expired()` so the 15s background reaper
//!   closes leaked Chrome windows/tabs and disposes isolated `BrowserContext`s.
//! - Dead `tab_locks` entries are swept so memory stays bounded over 72h+ soak runs.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use serde::{Deserialize, Serialize};
use tokio::sync::Mutex;
use tokio::time::Instant;

pub const DEFAULT_LEASE_TTL_MS: u64 = 300_000; // 5 minutes sliding TTL
pub const MIN_LEASE_TTL_MS: u64 = 5_000;
pub const MAX_LEASE_TTL_MS: u64 = 3_600_000; // 1 hour

fn now_wall_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

pub fn clamp_ttl_ms(ttl_ms: Option<u64>) -> u64 {
    ttl_ms
        .unwrap_or(DEFAULT_LEASE_TTL_MS)
        .clamp(MIN_LEASE_TTL_MS, MAX_LEASE_TTL_MS)
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LeaseOptions {
    #[serde(default)]
    pub read_only: bool,
    #[serde(default)]
    pub ephemeral: bool,
    #[serde(default = "default_true")]
    pub auto_dismiss_dialogs: bool,
    /// Optional persona container identifier (`work`, `research`, `personal`).
    #[serde(default)]
    pub persona_id: Option<String>,
    /// Optional origin/domain allowlist (`Invariant 2`). Empty = unrestricted (backwards compatible).
    #[serde(default)]
    pub allowed_origins: Vec<String>,
}

impl Default for LeaseOptions {
    fn default() -> Self {
        Self {
            read_only: false,
            ephemeral: false,
            auto_dismiss_dialogs: true,
            persona_id: None,
            allowed_origins: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct Lease {
    pub lease_id: String,
    pub agent_id: String,
    pub target_id: String,
    pub window_id: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub browser_context_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub persona_id: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub allowed_origins: Vec<String>,
    /// Monotonic taint bit (`Invariant 2`): once true, blocks privileged tools until human reset.
    pub tainted: bool,
    /// Performance tier (`"human"` | `"agent_fast"` | `"frozen"`).
    pub tab_tier: String,
    pub read_only: bool,
    pub ephemeral: bool,
    pub auto_dismiss_dialogs: bool,
    pub ttl_ms: u64,
    pub created_at_ms: u64,
    pub last_used_at_ms: u64,
    pub expires_at_ms: u64,
    #[serde(skip)]
    expires_at_mono: Instant,
}

#[derive(Debug, Clone, Serialize)]
pub struct LeaseConflict {
    pub target_id: String,
    pub owner_agent_id: String,
    pub lease_id: String,
    pub window_id: Option<i64>,
    pub expires_in_ms: u64,
}

impl LeaseConflict {
    pub fn to_error_string(&self) -> String {
        let secs = (self.expires_in_ms + 999) / 1000;
        let win = self
            .window_id
            .map(|w| format!(" (window {})", w))
            .unwrap_or_default();
        format!(
            "Tab '{}'{} is leased by agent '{}' (lease '{}', expires in {}s). Open your own Chrome window with POST /windows/new or target another tab.",
            self.target_id, win, self.owner_agent_id, self.lease_id, secs
        )
    }
}

pub struct LeaseManager {
    entries: Mutex<HashMap<String, Lease>>,
    /// Expired ephemeral leases captured during lazy pruning so the background reaper ALWAYS closes their Chrome tabs.
    pending_reap: Mutex<Vec<Lease>>,
    tab_locks: Mutex<HashMap<String, Arc<Mutex<()>>>>,
    next_id: AtomicU64,
}

impl LeaseManager {
    pub fn new() -> Self {
        Self {
            entries: Mutex::new(HashMap::new()),
            pending_reap: Mutex::new(Vec::new()),
            tab_locks: Mutex::new(HashMap::new()),
            next_id: AtomicU64::new(1),
        }
    }

    fn drain_expired_locked(map: &mut HashMap<String, Lease>, now_mono: Instant) -> Vec<Lease> {
        let expired_keys: Vec<String> = map
            .iter()
            .filter(|(_, lease)| lease.expires_at_mono <= now_mono)
            .map(|(k, _)| k.clone())
            .collect();
        let mut drained = Vec::with_capacity(expired_keys.len());
        for k in expired_keys {
            if let Some(l) = map.remove(&k) {
                drained.push(l);
            }
        }
        drained
    }

    /// Backwards-compatible acquire with default options (`read_only=false, ephemeral=false, auto_dismiss_dialogs=true`).
    #[allow(dead_code)]
    pub async fn acquire(
        &self,
        agent_id: &str,
        target_id: &str,
        window_id: Option<i64>,
        browser_context_id: Option<String>,
        label: Option<String>,
        ttl_ms: Option<u64>,
    ) -> Result<Lease, LeaseConflict> {
        self.acquire_with_opts(
            agent_id,
            target_id,
            window_id,
            browser_context_id,
            label,
            ttl_ms,
            LeaseOptions::default(),
        )
        .await
    }

    /// Acquires (or idempotently renews) an exclusive lease for `agent_id` on `target_id`.
    pub async fn acquire_with_opts(
        &self,
        agent_id: &str,
        target_id: &str,
        window_id: Option<i64>,
        browser_context_id: Option<String>,
        label: Option<String>,
        ttl_ms: Option<u64>,
        opts: LeaseOptions,
    ) -> Result<Lease, LeaseConflict> {
        let agent = agent_id.trim();
        let ttl = clamp_ttl_ms(ttl_ms);
        let now_mono = Instant::now();
        let now_wall = now_wall_ms();

        let mut map = self.entries.lock().await;
        let expired = Self::drain_expired_locked(&mut map, now_mono);
        if !expired.is_empty() {
            let ephs: Vec<Lease> = expired.into_iter().filter(|l| l.ephemeral).collect();
            if !ephs.is_empty() {
                self.pending_reap.lock().await.extend(ephs);
            }
        }

        if let Some(existing) = map.get_mut(target_id) {
            if existing.agent_id != agent {
                let rem = existing
                    .expires_at_mono
                    .saturating_duration_since(now_mono)
                    .as_millis() as u64;
                return Err(LeaseConflict {
                    target_id: existing.target_id.clone(),
                    owner_agent_id: existing.agent_id.clone(),
                    lease_id: existing.lease_id.clone(),
                    window_id: existing.window_id,
                    expires_in_ms: rem,
                });
            }
            existing.ttl_ms = ttl;
            existing.last_used_at_ms = now_wall;
            existing.expires_at_ms = now_wall.saturating_add(ttl);
            existing.expires_at_mono = now_mono + Duration::from_millis(ttl);
            existing.read_only = opts.read_only;
            existing.ephemeral = opts.ephemeral;
            existing.auto_dismiss_dialogs = opts.auto_dismiss_dialogs;
            if opts.persona_id.is_some() {
                existing.persona_id = opts.persona_id;
            }
            // Only allow setting allowed_origins if the existing lease was unrestricted;
            // never let an agent widen or swap an already-scoped origin allowlist on renewal.
            if existing.allowed_origins.is_empty() && !opts.allowed_origins.is_empty() {
                existing.allowed_origins = opts.allowed_origins;
            }
            // Note: `existing.tainted` is MONOTONIC and MUST NOT be cleared by renewal!
            if window_id.is_some() {
                existing.window_id = window_id;
            }
            if browser_context_id.is_some() {
                existing.browser_context_id = browser_context_id;
            }
            if label.is_some() {
                existing.label = label;
            }
            return Ok(existing.clone());
        }

        let seq = self.next_id.fetch_add(1, Ordering::Relaxed);
        let lease = Lease {
            lease_id: format!("lease-{}", seq),
            agent_id: agent.to_string(),
            target_id: target_id.to_string(),
            window_id,
            browser_context_id,
            label,
            persona_id: opts.persona_id,
            allowed_origins: opts.allowed_origins,
            tainted: false,
            tab_tier: "agent_fast".to_string(),
            read_only: opts.read_only,
            ephemeral: opts.ephemeral,
            auto_dismiss_dialogs: opts.auto_dismiss_dialogs,
            ttl_ms: ttl,
            created_at_ms: now_wall,
            last_used_at_ms: now_wall,
            expires_at_ms: now_wall.saturating_add(ttl),
            expires_at_mono: now_mono + Duration::from_millis(ttl),
        };
        map.insert(target_id.to_string(), lease.clone());
        Ok(lease)
    }

    /// Checks whether `caller_agent_id` may operate on `target_id`.
    /// - Unleased tabs are open to everyone (backwards compatible).
    /// - If leased by the caller, slides the monotonic TTL forward and allows.
    /// - If leased by another agent and `exclusive && !force`, returns `Err(LeaseConflict)`.
    pub async fn check_access(
        &self,
        target_id: &str,
        caller_agent_id: Option<&str>,
        exclusive: bool,
        force: bool,
    ) -> Result<(), LeaseConflict> {
        let now_mono = Instant::now();
        let now_wall = now_wall_ms();
        let caller = caller_agent_id.map(str::trim).filter(|s| !s.is_empty());

        let mut map = self.entries.lock().await;
        let expired = Self::drain_expired_locked(&mut map, now_mono);
        if !expired.is_empty() {
            let ephs: Vec<Lease> = expired.into_iter().filter(|l| l.ephemeral).collect();
            if !ephs.is_empty() {
                self.pending_reap.lock().await.extend(ephs);
            }
        }

        if let Some(lease) = map.get_mut(target_id) {
            if caller == Some(lease.agent_id.as_str()) {
                lease.last_used_at_ms = now_wall;
                lease.expires_at_ms = now_wall.saturating_add(lease.ttl_ms);
                lease.expires_at_mono = now_mono + Duration::from_millis(lease.ttl_ms);
                return Ok(());
            }
            if exclusive && !force {
                let rem = lease
                    .expires_at_mono
                    .saturating_duration_since(now_mono)
                    .as_millis() as u64;
                return Err(LeaseConflict {
                    target_id: lease.target_id.clone(),
                    owner_agent_id: lease.agent_id.clone(),
                    lease_id: lease.lease_id.clone(),
                    window_id: lease.window_id,
                    expires_in_ms: rem,
                });
            }
        }
        Ok(())
    }

    /// Returns true if `target_id` currently holds an active `read_only` lease.
    pub async fn is_read_only(&self, target_id: &str) -> bool {
        let now_mono = Instant::now();
        let mut map = self.entries.lock().await;
        let expired = Self::drain_expired_locked(&mut map, now_mono);
        if !expired.is_empty() {
            let ephs: Vec<Lease> = expired.into_iter().filter(|l| l.ephemeral).collect();
            if !ephs.is_empty() {
                self.pending_reap.lock().await.extend(ephs);
            }
        }
        map.get(target_id).is_some_and(|l| l.read_only)
    }

    /// Renews a lease belonging to `agent_id` (selected by `target_id` or `lease_id`).
    pub async fn renew(
        &self,
        agent_id: &str,
        target_id: Option<&str>,
        lease_id: Option<&str>,
        ttl_ms: Option<u64>,
    ) -> Result<Lease, String> {
        let agent = agent_id.trim();
        let now_mono = Instant::now();
        let now_wall = now_wall_ms();
        let mut map = self.entries.lock().await;
        let expired = Self::drain_expired_locked(&mut map, now_mono);
        if !expired.is_empty() {
            let ephs: Vec<Lease> = expired.into_iter().filter(|l| l.ephemeral).collect();
            if !ephs.is_empty() {
                self.pending_reap.lock().await.extend(ephs);
            }
        }

        let key = if let Some(tid) = target_id.filter(|s| !s.trim().is_empty()) {
            tid.to_string()
        } else if let Some(lid) = lease_id.filter(|s| !s.trim().is_empty()) {
            map.values()
                .find(|l| l.lease_id == lid)
                .map(|l| l.target_id.clone())
                .ok_or_else(|| format!("Lease '{}' not found or expired", lid))?
        } else {
            map.values()
                .filter(|l| l.agent_id == agent)
                .max_by_key(|l| l.last_used_at_ms)
                .map(|l| l.target_id.clone())
                .ok_or_else(|| format!("No active lease found for agent '{}'", agent))?
        };

        let lease = map
            .get_mut(&key)
            .ok_or_else(|| format!("No active lease found for tab '{}'", key))?;
        if lease.agent_id != agent {
            return Err(format!(
                "Tab '{}' is leased by agent '{}', not '{}'",
                key, lease.agent_id, agent
            ));
        }

        let new_ttl = ttl_ms.map(|v| clamp_ttl_ms(Some(v))).unwrap_or(lease.ttl_ms);
        lease.ttl_ms = new_ttl;
        lease.last_used_at_ms = now_wall;
        lease.expires_at_ms = now_wall.saturating_add(new_ttl);
        lease.expires_at_mono = now_mono + Duration::from_millis(new_ttl);
        Ok(lease.clone())
    }

    /// Releases matching lease(s). Refuses to release another agent's lease unless `force == true`.
    pub async fn release(
        &self,
        caller_agent_id: Option<&str>,
        target_id: Option<&str>,
        lease_id: Option<&str>,
        window_id: Option<i64>,
        force: bool,
    ) -> Result<Vec<Lease>, LeaseConflict> {
        let now_mono = Instant::now();
        let caller = caller_agent_id.map(str::trim).filter(|s| !s.is_empty());
        let mut map = self.entries.lock().await;
        let expired = Self::drain_expired_locked(&mut map, now_mono);
        if !expired.is_empty() {
            let ephs: Vec<Lease> = expired.into_iter().filter(|l| l.ephemeral).collect();
            if !ephs.is_empty() {
                self.pending_reap.lock().await.extend(ephs);
            }
        }

        let matching_keys: Vec<String> = map
            .values()
            .filter(|l| {
                if let Some(tid) = target_id.filter(|s| !s.trim().is_empty()) {
                    return l.target_id == tid;
                }
                if let Some(lid) = lease_id.filter(|s| !s.trim().is_empty()) {
                    return l.lease_id == lid;
                }
                if let Some(wid) = window_id {
                    return l.window_id == Some(wid);
                }
                if let Some(agent) = caller {
                    return l.agent_id == agent;
                }
                false
            })
            .map(|l| l.target_id.clone())
            .collect();

        if !force {
            for k in &matching_keys {
                if let Some(l) = map.get(k) {
                    if caller != Some(l.agent_id.as_str()) {
                        let rem = l
                            .expires_at_mono
                            .saturating_duration_since(now_mono)
                            .as_millis() as u64;
                        return Err(LeaseConflict {
                            target_id: l.target_id.clone(),
                            owner_agent_id: l.agent_id.clone(),
                            lease_id: l.lease_id.clone(),
                            window_id: l.window_id,
                            expires_in_ms: rem,
                        });
                    }
                }
            }
        }

        let mut released = Vec::with_capacity(matching_keys.len());
        for k in matching_keys {
            if let Some(l) = map.remove(&k) {
                released.push(l);
            }
        }
        Ok(released)
    }

    /// Background reaper tick: drains expired leases (returning them so ephemeral Chrome
    /// windows & BrowserContexts can be closed) and sweeps unreferenced `tab_locks`.
    pub async fn reap_expired(&self, live_target_ids: Option<&[String]>) -> Vec<Lease> {
        let now_mono = Instant::now();
        let (mut expired, active_keys) = {
            let mut map = self.entries.lock().await;
            let mut drained = Self::drain_expired_locked(&mut map, now_mono);
            if let Some(live) = live_target_ids {
                let live_set: HashSet<&str> = live.iter().map(String::as_str).collect();
                let dead_keys: Vec<String> = map
                    .keys()
                    .filter(|tid| !live_set.contains(tid.as_str()))
                    .cloned()
                    .collect();
                for dk in dead_keys {
                    if let Some(l) = map.remove(&dk) {
                        drained.push(l);
                    }
                }
            }
            let keys: HashSet<String> = map.keys().cloned().collect();
            (drained, keys)
        };
        {
            let mut stashed = self.pending_reap.lock().await;
            if !stashed.is_empty() {
                expired.append(&mut stashed);
            }
        }

        // Sweep dead/unused tab_locks so HashMap never grows unbounded
        let live_set: Option<HashSet<&str>> =
            live_target_ids.map(|l| l.iter().map(String::as_str).collect());
        let mut locks = self.tab_locks.lock().await;
        locks.retain(|tid, arc| {
            let in_use = Arc::strong_count(arc) > 1;
            let has_lease = active_keys.contains(tid);
            let is_live = live_set
                .as_ref()
                .is_some_and(|s| s.contains(tid.as_str()));
            in_use || has_lease || is_live
        });

        expired
    }

    /// Enforces Origin-Scoped Capability Leases and the Monotonic Taint Lattice (`Invariant 2`).
    /// - If the lease has a non-empty `allowed_origins` list and `current_url` is outside it,
    ///   atomically sets `tainted = true` (monotonic!) and returns `Err("TAINTED_LEASE: ...")`.
    /// - If the lease is ALREADY `tainted == true` and `privileged_tool == true`, fails closed
    ///   with `Err("TAINTED_LEASE: ...")` until an explicit human reset clears it.
    pub async fn check_origin_and_taint(
        &self,
        target_id: &str,
        current_url: &str,
        privileged_tool: bool,
    ) -> Result<(), String> {
        let mut map = self.entries.lock().await;
        let Some(lease) = map.get_mut(target_id) else {
            return Ok(());
        };
        if !lease.allowed_origins.is_empty()
            && !crate::safety::is_origin_allowed(current_url, &lease.allowed_origins)
        {
            lease.tainted = true;
            return Err(format!(
                "TAINTED_LEASE: tab '{}' navigated outside allowed_origins ({}) -> lease monotonically tainted",
                target_id,
                crate::safety::redact_sensitive(current_url)
            ));
        }
        if lease.tainted && privileged_tool {
            return Err(format!(
                "TAINTED_LEASE: tab '{}' is tainted; privileged operation blocked until human reset via POST /leases/taint_reset",
                target_id
            ));
        }
        Ok(())
    }

    /// Monotonically marks a lease as tainted (e.g. untrusted DOM or out-of-scope redirect).
    #[allow(dead_code)]
    pub async fn mark_tainted(&self, target_id: &str) -> bool {
        let mut map = self.entries.lock().await;
        if let Some(lease) = map.get_mut(target_id) {
            lease.tainted = true;
            return true;
        }
        false
    }

    /// Explicit human-approved reset of a tainted lease (`POST /leases/taint_reset`).
    pub async fn reset_taint_by_human(&self, target_id: &str) -> bool {
        let mut map = self.entries.lock().await;
        if let Some(lease) = map.get_mut(target_id) {
            lease.tainted = false;
            return true;
        }
        false
    }

    /// Updates performance tier metadata (`"human"` | `"agent_fast"` | `"frozen"`) on a leased tab.
    pub async fn set_tab_tier(&self, target_id: &str, tier: &str) -> bool {
        let mut map = self.entries.lock().await;
        if let Some(lease) = map.get_mut(target_id) {
            lease.tab_tier = tier.to_string();
            return true;
        }
        false
    }

    /// Reads performance tier for a tab (defaults to `"human"` if unleased).
    pub async fn tab_tier_for(&self, target_id: &str) -> String {
        let map = self.entries.lock().await;
        map.get(target_id)
            .map(|l| l.tab_tier.clone())
            .unwrap_or_else(|| "human".to_string())
    }

    /// Atomically migrates an active Lease (including `tainted`, `allowed_origins`, `tab_tier`, and
    /// `browser_context_id`) from `old_target_id` to `new_target_id` during a 30s watchdog recycle (`S-04`).
    pub async fn rebind_target(&self, old_target_id: &str, new_target_id: &str) -> Option<Lease> {
        let mut map = self.entries.lock().await;
        let mut lease = map.remove(old_target_id)?;
        lease.target_id = new_target_id.to_string();
        let cloned = lease.clone();
        map.insert(new_target_id.to_string(), lease);
        Some(cloned)
    }

    /// Reads optional `browser_context_id` for a leased tab (used to preserve isolated context on recycle).
    pub async fn browser_context_for(&self, target_id: &str) -> Option<String> {
        let map = self.entries.lock().await;
        map.get(target_id).and_then(|l| l.browser_context_id.clone())
    }

    /// Returns true if `agent_id` currently owns ANY tainted lease (used to block `/cookies/export` exfiltration, `S-02`).
    pub async fn agent_has_tainted_lease(&self, agent_id: &str) -> bool {
        let map = self.entries.lock().await;
        map.values().any(|l| l.agent_id == agent_id && l.tainted)
    }

    /// Returns true if a specific target's lease is already tainted.
    pub async fn is_tainted(&self, target_id: &str) -> bool {
        let map = self.entries.lock().await;
        map.get(target_id).is_some_and(|l| l.tainted)
    }

    /// Returns all active ephemeral leases (used during graceful SIGTERM shutdown).
    pub async fn take_all_ephemeral(&self) -> Vec<Lease> {
        let mut map = self.entries.lock().await;
        let keys: Vec<String> = map
            .values()
            .filter(|l| l.ephemeral)
            .map(|l| l.target_id.clone())
            .collect();
        let mut out = Vec::with_capacity(keys.len());
        for k in keys {
            if let Some(l) = map.remove(&k) {
                out.push(l);
            }
        }
        out
    }

    /// Removes lease metadata when a tab is closed and cleans up its per-tab lock.
    pub async fn on_target_closed(&self, target_id: &str) -> Option<Lease> {
        let removed = self.entries.lock().await.remove(target_id);
        self.tab_locks.lock().await.remove(target_id);
        removed
    }

    /// Returns true if any active lease still references `browser_context_id`.
    pub async fn is_browser_context_in_use(&self, ctx_id: &str) -> bool {
        let now_mono = Instant::now();
        let mut map = self.entries.lock().await;
        let expired = Self::drain_expired_locked(&mut map, now_mono);
        if !expired.is_empty() {
            let ephs: Vec<Lease> = expired.into_iter().filter(|l| l.ephemeral).collect();
            if !ephs.is_empty() {
                self.pending_reap.lock().await.extend(ephs);
            }
        }
        map.values()
            .any(|l| l.browser_context_id.as_deref() == Some(ctx_id))
    }

    #[allow(dead_code)]
    pub async fn lease_for_target(&self, target_id: &str) -> Option<Lease> {
        let now_mono = Instant::now();
        let mut map = self.entries.lock().await;
        let expired = Self::drain_expired_locked(&mut map, now_mono);
        if !expired.is_empty() {
            let ephs: Vec<Lease> = expired.into_iter().filter(|l| l.ephemeral).collect();
            if !ephs.is_empty() {
                self.pending_reap.lock().await.extend(ephs);
            }
        }
        map.get(target_id).cloned()
    }

    /// Returns a snapshot map `target_id -> Lease`, pruning expired and optionally dead targets.
    pub async fn snapshot_map(&self, live_target_ids: Option<&[String]>) -> HashMap<String, Lease> {
        let now_mono = Instant::now();
        let mut map = self.entries.lock().await;
        let expired = Self::drain_expired_locked(&mut map, now_mono);
        if !expired.is_empty() {
            let ephs: Vec<Lease> = expired.into_iter().filter(|l| l.ephemeral).collect();
            if !ephs.is_empty() {
                self.pending_reap.lock().await.extend(ephs);
            }
        }
        if let Some(live) = live_target_ids {
            let live_set: HashSet<&str> = live.iter().map(String::as_str).collect();
            map.retain(|tid, _| live_set.contains(tid.as_str()));
        }
        map.clone()
    }

    /// Lists all active leases sorted by creation time, pruning expired and optionally dead targets.
    pub async fn list(&self, live_target_ids: Option<&[String]>) -> Vec<Lease> {
        let mut list: Vec<Lease> = self.snapshot_map(live_target_ids).await.into_values().collect();
        list.sort_by_key(|l| l.created_at_ms);
        list
    }

    /// Returns the most recently used live leased `target_id` belonging to `agent_id`.
    pub async fn default_target_for_agent(
        &self,
        agent_id: &str,
        live_target_ids: &[String],
    ) -> Option<String> {
        let agent = agent_id.trim();
        let now_mono = Instant::now();
        let live_set: HashSet<&str> = live_target_ids.iter().map(String::as_str).collect();

        let mut map = self.entries.lock().await;
        let expired = Self::drain_expired_locked(&mut map, now_mono);
        if !expired.is_empty() {
            let ephs: Vec<Lease> = expired.into_iter().filter(|l| l.ephemeral).collect();
            if !ephs.is_empty() {
                self.pending_reap.lock().await.extend(ephs);
            }
        }
        map.retain(|tid, _| live_set.contains(tid.as_str()));

        map.values()
            .filter(|l| l.agent_id == agent)
            .max_by_key(|l| (l.last_used_at_ms, l.created_at_ms))
            .map(|l| l.target_id.clone())
    }

    /// Returns the per-tab async mutex used to serialize multi-step DOM operations (e.g. `/upload`).
    pub async fn tab_lock(&self, target_id: &str) -> Arc<Mutex<()>> {
        let mut locks = self.tab_locks.lock().await;
        Arc::clone(
            locks
                .entry(target_id.to_string())
                .or_insert_with(|| Arc::new(Mutex::new(()))),
        )
    }

    #[cfg(test)]
    pub async fn tab_lock_count(&self) -> usize {
        self.tab_locks.lock().await.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    #[tokio::test]
    async fn acquire_conflict_and_owner_renewal() {
        let mgr = LeaseManager::new();
        let l1 = mgr
            .acquire("agent-a", "tab-1", Some(10), None, Some("Work".into()), Some(60_000))
            .await
            .unwrap();
        assert_eq!(l1.agent_id, "agent-a");
        assert_eq!(l1.window_id, Some(10));

        let l1_again = mgr
            .acquire("agent-a", "tab-1", Some(10), None, None, Some(120_000))
            .await
            .unwrap();
        assert_eq!(l1_again.lease_id, l1.lease_id);
        assert_eq!(l1_again.ttl_ms, 120_000);

        let err = mgr
            .acquire("agent-b", "tab-1", Some(10), None, None, None)
            .await
            .unwrap_err();
        assert_eq!(err.owner_agent_id, "agent-a");
        assert!(err.to_error_string().contains("agent-a"));

        assert!(mgr.check_access("tab-1", Some("agent-a"), true, false).await.is_ok());
        assert!(mgr.check_access("tab-1", Some("agent-b"), true, false).await.is_err());
        assert!(mgr.check_access("tab-1", None, true, false).await.is_err());
        assert!(mgr.check_access("tab-1", Some("agent-b"), false, false).await.is_ok());
        assert!(mgr.check_access("tab-1", Some("agent-b"), true, true).await.is_ok());
        assert!(mgr.check_access("tab-unleased", None, true, false).await.is_ok());
    }

    #[tokio::test]
    async fn release_enforces_ownership_and_default_target_tracks_agent() {
        let mgr = LeaseManager::new();
        mgr.acquire("agent-a", "tab-1", Some(1), None, None, None).await.unwrap();
        mgr.acquire("agent-b", "tab-2", Some(2), None, None, None).await.unwrap();

        let live = vec!["tab-1".to_string(), "tab-2".to_string()];
        assert_eq!(
            mgr.default_target_for_agent("agent-a", &live).await.as_deref(),
            Some("tab-1")
        );
        assert_eq!(
            mgr.default_target_for_agent("agent-b", &live).await.as_deref(),
            Some("tab-2")
        );

        assert!(mgr.release(Some("agent-b"), Some("tab-1"), None, None, false).await.is_err());
        let rel = mgr.release(Some("agent-a"), Some("tab-1"), None, None, false).await.unwrap();
        assert_eq!(rel.len(), 1);
        assert!(mgr.default_target_for_agent("agent-a", &live).await.is_none());
    }

    #[tokio::test]
    async fn prunes_dead_targets_on_list() {
        let mgr = LeaseManager::new();
        mgr.acquire("agent-a", "tab-alive", Some(1), None, None, None).await.unwrap();
        mgr.acquire("agent-b", "tab-dead", Some(2), None, None, None).await.unwrap();

        let live = vec!["tab-alive".to_string()];
        let active = mgr.list(Some(&live)).await;
        assert_eq!(active.len(), 1);
        assert_eq!(active[0].target_id, "tab-alive");
    }

    #[tokio::test(start_paused = true)]
    async fn monotonic_expiry_reaps_ephemeral_leases_and_sweeps_tab_locks() {
        let mgr = LeaseManager::new();
        let opts = LeaseOptions {
            read_only: true,
            ephemeral: true,
            auto_dismiss_dialogs: true,
            ..Default::default()
        };
        mgr.acquire_with_opts("agent-a", "tab-eph", Some(7), Some("ctx-1".into()), None, Some(5_000), opts)
            .await
            .unwrap();
        assert!(mgr.is_read_only("tab-eph").await);
        {
            let _lk = mgr.tab_lock("tab-eph").await;
        }
        assert_eq!(mgr.tab_lock_count().await, 1);

        // Advance virtual monotonic clock 6s past 5s TTL
        tokio::time::advance(Duration::from_secs(6)).await;

        // Regression test: lazy snapshot_map() before reaper tick MUST preserve expired ephemeral lease for reaper!
        assert!(mgr.snapshot_map(None).await.is_empty());

        let reaped = mgr.reap_expired(None).await;
        assert_eq!(reaped.len(), 1);
        assert!(reaped[0].ephemeral);
        assert_eq!(reaped[0].target_id, "tab-eph");
        assert_eq!(mgr.tab_lock_count().await, 0, "dead tab_locks must be swept!");
    }

    #[derive(Debug, Clone)]
    enum LeaseOp {
        Acquire(u8, u8, bool),
        Check(u8, u8),
        Renew(u8, u8),
        Release(u8, u8),
        TouchLock(u8),
        AdvanceMs(u64),
        Reap,
    }

    fn arb_op() -> impl Strategy<Value = LeaseOp> {
        prop_oneof![
            (0u8..4, 0u8..4, any::<bool>()).prop_map(|(a, t, eph)| LeaseOp::Acquire(a, t, eph)),
            (0u8..4, 0u8..4).prop_map(|(a, t)| LeaseOp::Check(a, t)),
            (0u8..4, 0u8..4).prop_map(|(a, t)| LeaseOp::Renew(a, t)),
            (0u8..4, 0u8..4).prop_map(|(a, t)| LeaseOp::Release(a, t)),
            (0u8..4).prop_map(LeaseOp::TouchLock),
            (1000u64..8000u64).prop_map(LeaseOp::AdvanceMs),
            Just(LeaseOp::Reap),
        ]
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(512))]
        /// 512 cases x ~24 ops = >12,000 randomized state transitions proving:
        /// 1. No two agents ever simultaneously own the same target_id.
        /// 2. Non-owner exclusive check_access always fails while lease is live.
        /// 3. Final reap after TTL leaves 0 leases and 0 leaked tab_locks.
        #[test]
        fn proptest_lease_exclusivity_and_zero_lock_leaks(ops in prop::collection::vec(arb_op(), 1..30)) {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_time()
                .start_paused(true)
                .build()
                .unwrap();

            rt.block_on(async move {
                let mgr = LeaseManager::new();
                // Reference model: target_id -> (owner_agent, expires_at_mono)
                let mut model: HashMap<String, (String, Instant)> = HashMap::new();

                for op in ops {
                    let now = Instant::now();
                    model.retain(|_, (_, exp)| *exp > now);

                    match op {
                        LeaseOp::Acquire(a, t, eph) => {
                            let agent = format!("a{}", a);
                            let tid = format!("t{}", t);
                            let opts = LeaseOptions {
                                read_only: false,
                                ephemeral: eph,
                                auto_dismiss_dialogs: true,
                                ..Default::default()
                            };
                            let res = mgr.acquire_with_opts(&agent, &tid, Some(t as i64), None, None, Some(5_000), opts).await;
                            match model.get(&tid) {
                                Some((owner, _)) if owner != &agent => {
                                    assert!(res.is_err(), "Double ownership violation on {} by {}", tid, agent);
                                }
                                _ => {
                                    assert!(res.is_ok());
                                    model.insert(tid, (agent, Instant::now() + Duration::from_secs(5)));
                                }
                            }
                        }
                        LeaseOp::Check(a, t) => {
                            let agent = format!("a{}", a);
                            let tid = format!("t{}", t);
                            let res = mgr.check_access(&tid, Some(&agent), true, false).await;
                            match model.get(&tid) {
                                Some((owner, _)) if owner != &agent => {
                                    assert!(res.is_err(), "Non-owner {} accessed {}", agent, tid);
                                }
                                Some(_) => {
                                    assert!(res.is_ok());
                                    model.insert(tid, (agent, Instant::now() + Duration::from_secs(5)));
                                }
                                None => {
                                    assert!(res.is_ok());
                                }
                            }
                        }
                        LeaseOp::Renew(a, t) => {
                            let agent = format!("a{}", a);
                            let tid = format!("t{}", t);
                            let res = mgr.renew(&agent, Some(&tid), None, Some(5_000)).await;
                            match model.get(&tid) {
                                Some((owner, _)) if owner == &agent => {
                                    assert!(res.is_ok());
                                    model.insert(tid, (agent, Instant::now() + Duration::from_secs(5)));
                                }
                                _ => assert!(res.is_err()),
                            }
                        }
                        LeaseOp::Release(a, t) => {
                            let agent = format!("a{}", a);
                            let tid = format!("t{}", t);
                            let res = mgr.release(Some(&agent), Some(&tid), None, None, false).await;
                            match model.get(&tid) {
                                Some((owner, _)) if owner != &agent => assert!(res.is_err()),
                                Some(_) => {
                                    assert!(res.is_ok());
                                    model.remove(&tid);
                                }
                                None => assert!(res.is_ok()),
                            }
                        }
                        LeaseOp::TouchLock(t) => {
                            let _ = mgr.tab_lock(&format!("t{}", t)).await;
                        }
                        LeaseOp::AdvanceMs(ms) => {
                            tokio::time::advance(Duration::from_millis(ms)).await;
                        }
                        LeaseOp::Reap => {
                            let _ = mgr.reap_expired(None).await;
                        }
                    }
                }

                // Advance beyond max TTL and reap: MUST leave 0 active leases and 0 leaked tab_locks!
                tokio::time::advance(Duration::from_secs(10)).await;
                let _ = mgr.reap_expired(None).await;
                assert!(mgr.list(None).await.is_empty());
                assert_eq!(mgr.tab_lock_count().await, 0);
            });
        }
    }

    #[derive(Debug, Clone)]
    enum TaintOp {
        VisitAllowed(bool),
        VisitHostile(bool),
        Renew,
        HumanReset,
    }

    fn arb_taint_op() -> impl Strategy<Value = TaintOp> {
        prop_oneof![
            any::<bool>().prop_map(TaintOp::VisitAllowed),
            any::<bool>().prop_map(TaintOp::VisitHostile),
            Just(TaintOp::Renew),
            Just(TaintOp::HumanReset),
        ]
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(5000))]
        /// 5,000 randomized state-machine sequences proving Invariant 2:
        /// 1. Visiting a hostile origin ALWAYS sets tainted=true and rejects.
        /// 2. Lease renewal NEVER clears taint (strict monotonicity).
        /// 3. Once tainted, every privileged tool call fails closed until explicit HumanReset.
        #[test]
        fn proptest_monotonic_taint_and_origin_isolation(ops in prop::collection::vec(arb_taint_op(), 1..20)) {
            let rt = tokio::runtime::Builder::new_current_thread().build().unwrap();
            rt.block_on(async move {
                let mgr = LeaseManager::new();
                let opts = LeaseOptions {
                    read_only: false,
                    ephemeral: false,
                    auto_dismiss_dialogs: true,
                    persona_id: Some("work".into()),
                    allowed_origins: vec!["upwork.com".into()],
                };
                mgr.acquire_with_opts("agent-1", "tab-sec", None, None, None, Some(60_000), opts.clone())
                    .await
                    .unwrap();

                let mut expected_tainted = false;
                for op in ops {
                    match op {
                        TaintOp::VisitAllowed(priv_tool) => {
                            let res = mgr.check_origin_and_taint("tab-sec", "https://www.upwork.com/nx/find-work/", priv_tool).await;
                            if expected_tainted && priv_tool {
                                assert!(res.is_err(), "Tainted lease MUST block privileged tool even back on allowed origin!");
                            } else {
                                assert!(res.is_ok());
                            }
                        }
                        TaintOp::VisitHostile(priv_tool) => {
                            let res = mgr.check_origin_and_taint("tab-sec", "https://evil-phish.example/steal", priv_tool).await;
                            assert!(res.is_err(), "Hostile origin MUST always be rejected!");
                            expected_tainted = true;
                        }
                        TaintOp::Renew => {
                            let renewed = mgr.acquire_with_opts("agent-1", "tab-sec", None, None, None, Some(60_000), opts.clone()).await.unwrap();
                            assert_eq!(renewed.tainted, expected_tainted, "Renewal MUST NEVER clear monotonic taint!");
                        }
                        TaintOp::HumanReset => {
                            assert!(mgr.reset_taint_by_human("tab-sec").await);
                            expected_tainted = false;
                        }
                    }
                }
            });
        }
    }
}
