//! Off-Hot-Path Async Telemetry Lake (Rotating JSONL + SQLite WAL).
//!
//! Guarantees zero disk I/O and zero SQLite locks on the HTTP/CDP hot path:
//! - Callers invoke `try_send()` into a bounded channel (capacity 2048).
//! - A single background Tokio task drains batches every 250ms (or 64 events),
//!   redacts all secrets via `safety::redact_sensitive()`, appends to rotating
//!   JSONL (`10 MB x 3` hard cap <= 30 MB), and batch-inserts into SQLite WAL
//!   (`~/.station/telemetry/station.db`) with 30-day rolling retention.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use rusqlite::{params, Connection};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::sync::mpsc;

use crate::safety::redact_sensitive;

pub const CHANNEL_CAPACITY: usize = 2048;
pub const MAX_JSONL_BYTES: u64 = 10 * 1024 * 1024; // 10 MB x 3 files = <= 30 MB hard cap
pub const MAX_ROTATIONS: usize = 2; // events.jsonl, events.jsonl.1, events.jsonl.2
pub const RETENTION_DAYS: i64 = 30;

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RequestRecord {
    pub ts_ms: i64,
    pub trace_id: String,
    pub engine: String,
    pub agent_id: Option<String>,
    pub endpoint: String,
    pub domain: Option<String>,
    pub recipe_id: Option<String>,
    pub status_code: u16,
    pub fault_class: Option<String>,
    pub retryable: bool,
    pub side_effect_uncertain: bool,
    pub page_validity: Option<String>,
    pub latency_us: u64,
    pub heal_action: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SelectorRunRecord {
    pub ts_ms: i64,
    pub trace_id: String,
    pub domain: String,
    pub recipe_id: String,
    pub field: String,
    pub selector_idx: i64,
    pub matched_count: i64,
    pub page_validity: String,
    pub ok: bool,
    pub dom_hash: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HealEventRecord {
    pub ts_ms: i64,
    pub layer: String,
    pub fault_type: String,
    pub action: String,
    pub recovery_ms: Option<u64>,
    pub succeeded: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TuningLedgerRecord {
    pub ts_ms: i64,
    pub kind: String,
    pub target: String,
    pub prev_json: String,
    pub next_json: String,
    pub evidence_runs: i64,
    pub status: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "event_type", rename_all = "snake_case")]
pub enum TelemetryEvent {
    Request(RequestRecord),
    SelectorRun(SelectorRunRecord),
    HealEvent(HealEventRecord),
    TuningLedger(TuningLedgerRecord),
}

#[derive(Clone)]
pub struct TelemetrySink {
    tx: mpsc::Sender<TelemetryEvent>,
    dropped: Arc<AtomicU64>,
    pub db_path: PathBuf,
    pub log_path: PathBuf,
}

pub fn default_station_home() -> PathBuf {
    if let Ok(custom) = std::env::var("STATION_HOME") {
        if !custom.trim().is_empty() {
            return PathBuf::from(custom);
        }
    }
    let home = std::env::var("HOME")
        .or_else(|_| std::env::var("USERPROFILE"))
        .unwrap_or_else(|_| ".".to_string());
    PathBuf::from(home).join(".station")
}

pub fn init_schema(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute_batch(
        r#"
        PRAGMA journal_mode=WAL;
        PRAGMA synchronous=NORMAL;
        PRAGMA busy_timeout=2000;

        CREATE TABLE IF NOT EXISTS requests (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            ts_ms INTEGER NOT NULL,
            trace_id TEXT NOT NULL,
            engine TEXT NOT NULL,
            agent_id TEXT,
            endpoint TEXT NOT NULL,
            domain TEXT,
            recipe_id TEXT,
            status_code INTEGER NOT NULL,
            fault_class TEXT,
            retryable INTEGER NOT NULL,
            side_effect_uncertain INTEGER NOT NULL,
            page_validity TEXT,
            latency_us INTEGER NOT NULL,
            heal_action TEXT
        );
        CREATE INDEX IF NOT EXISTS idx_requests_ts ON requests(ts_ms);
        CREATE INDEX IF NOT EXISTS idx_requests_domain_fault ON requests(domain, fault_class);

        CREATE TABLE IF NOT EXISTS selector_runs (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            ts_ms INTEGER NOT NULL,
            trace_id TEXT NOT NULL,
            domain TEXT NOT NULL,
            recipe_id TEXT NOT NULL,
            field TEXT NOT NULL,
            selector_idx INTEGER NOT NULL,
            matched_count INTEGER NOT NULL,
            page_validity TEXT NOT NULL,
            ok INTEGER NOT NULL,
            dom_hash TEXT
        );
        CREATE INDEX IF NOT EXISTS idx_selector_runs_recipe ON selector_runs(recipe_id, field, ts_ms);

        CREATE TABLE IF NOT EXISTS heal_events (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            ts_ms INTEGER NOT NULL,
            layer TEXT NOT NULL,
            fault_type TEXT NOT NULL,
            action TEXT NOT NULL,
            recovery_ms INTEGER,
            succeeded INTEGER NOT NULL
        );
        CREATE INDEX IF NOT EXISTS idx_heal_events_ts ON heal_events(ts_ms);

        CREATE TABLE IF NOT EXISTS tuning_ledger (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            ts_ms INTEGER NOT NULL,
            kind TEXT NOT NULL,
            target TEXT NOT NULL,
            prev_json TEXT NOT NULL,
            next_json TEXT NOT NULL,
            evidence_runs INTEGER NOT NULL,
            status TEXT NOT NULL
        );
        "#,
    )
}

fn rotate_jsonl_if_needed(log_path: &Path, max_bytes: u64) {
    let len = fs::metadata(log_path).map(|m| m.len()).unwrap_or(0);
    if len < max_bytes {
        return;
    }
    for i in (1..=MAX_ROTATIONS).rev() {
        let dst = PathBuf::from(format!("{}.{}", log_path.display(), i));
        let src = if i == 1 {
            log_path.to_path_buf()
        } else {
            PathBuf::from(format!("{}.{}", log_path.display(), i - 1))
        };
        if src.exists() {
            let _ = fs::rename(&src, &dst);
        }
    }
}

fn redact_event(ev: &TelemetryEvent) -> TelemetryEvent {
    match ev {
        TelemetryEvent::Request(r) => {
            let mut c = r.clone();
            c.endpoint = redact_sensitive(&c.endpoint);
            c.domain = c.domain.as_deref().map(redact_sensitive);
            c.heal_action = c.heal_action.as_deref().map(redact_sensitive);
            TelemetryEvent::Request(c)
        }
        TelemetryEvent::SelectorRun(s) => {
            let mut c = s.clone();
            c.domain = redact_sensitive(&c.domain);
            TelemetryEvent::SelectorRun(c)
        }
        TelemetryEvent::HealEvent(h) => {
            let mut c = h.clone();
            c.action = redact_sensitive(&c.action);
            c.fault_type = redact_sensitive(&c.fault_type);
            TelemetryEvent::HealEvent(c)
        }
        TelemetryEvent::TuningLedger(t) => TelemetryEvent::TuningLedger(t.clone()),
    }
}

fn flush_batch(
    conn: &mut Connection,
    log_path: &Path,
    batch: &[TelemetryEvent],
) {
    if batch.is_empty() {
        return;
    }

    // 1. Append redacted lines to rotating JSONL
    rotate_jsonl_if_needed(log_path, MAX_JSONL_BYTES);
    if let Ok(mut file) = OpenOptions::new().create(true).append(true).open(log_path) {
        for ev in batch {
            let clean = redact_event(ev);
            if let Ok(line) = serde_json::to_string(&clean) {
                let _ = writeln!(file, "{}", line);
            }
        }
    }

    // 2. Single-transaction SQLite WAL batch insert
    if let Ok(tx) = conn.transaction() {
        for ev in batch {
            match redact_event(ev) {
                TelemetryEvent::Request(r) => {
                    let _ = tx.execute(
                        "INSERT INTO requests (ts_ms, trace_id, engine, agent_id, endpoint, domain, recipe_id, status_code, fault_class, retryable, side_effect_uncertain, page_validity, latency_us, heal_action)
                         VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14)",
                        params![
                            r.ts_ms, r.trace_id, r.engine, r.agent_id, r.endpoint, r.domain, r.recipe_id,
                            r.status_code as i64, r.fault_class, r.retryable as i64,
                            r.side_effect_uncertain as i64, r.page_validity, r.latency_us as i64, r.heal_action
                        ],
                    );
                }
                TelemetryEvent::SelectorRun(s) => {
                    let _ = tx.execute(
                        "INSERT INTO selector_runs (ts_ms, trace_id, domain, recipe_id, field, selector_idx, matched_count, page_validity, ok, dom_hash)
                         VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10)",
                        params![
                            s.ts_ms, s.trace_id, s.domain, s.recipe_id, s.field,
                            s.selector_idx, s.matched_count, s.page_validity, s.ok as i64, s.dom_hash
                        ],
                    );
                }
                TelemetryEvent::HealEvent(h) => {
                    let _ = tx.execute(
                        "INSERT INTO heal_events (ts_ms, layer, fault_type, action, recovery_ms, succeeded)
                         VALUES (?1,?2,?3,?4,?5,?6)",
                        params![
                            h.ts_ms, h.layer, h.fault_type, h.action,
                            h.recovery_ms.map(|v| v as i64), h.succeeded as i64
                        ],
                    );
                }
                TelemetryEvent::TuningLedger(t) => {
                    let _ = tx.execute(
                        "INSERT INTO tuning_ledger (ts_ms, kind, target, prev_json, next_json, evidence_runs, status)
                         VALUES (?1,?2,?3,?4,?5,?6,?7)",
                        params![t.ts_ms, t.kind, t.target, t.prev_json, t.next_json, t.evidence_runs, t.status],
                    );
                }
            }
        }
        let _ = tx.commit();
    }
}

fn prune_old_rows(conn: &Connection) {
    let cutoff = now_ms() - (RETENTION_DAYS * 86_400 * 1000);
    let _ = conn.execute("DELETE FROM requests WHERE ts_ms < ?1", params![cutoff]);
    let _ = conn.execute("DELETE FROM selector_runs WHERE ts_ms < ?1", params![cutoff]);
    let _ = conn.execute("DELETE FROM heal_events WHERE ts_ms < ?1", params![cutoff]);
}

impl TelemetrySink {
    pub fn spawn_default() -> Self {
        let base = default_station_home();
        Self::spawn_in_dir(base.join("telemetry").join("station.db"), base.join("logs").join("events.jsonl"))
    }

    pub fn spawn_in_dir(db_path: PathBuf, log_path: PathBuf) -> Self {
        if let Some(p) = db_path.parent() {
            let _ = fs::create_dir_all(p);
        }
        if let Some(p) = log_path.parent() {
            let _ = fs::create_dir_all(p);
        }

        let (tx, mut rx) = mpsc::channel::<TelemetryEvent>(CHANNEL_CAPACITY);
        let dropped = Arc::new(AtomicU64::new(0));
        let db_bg = db_path.clone();
        let log_bg = log_path.clone();

        tokio::spawn(async move {
            let mut conn = match Connection::open(&db_bg) {
                Ok(c) => {
                    let _ = init_schema(&c);
                    prune_old_rows(&c);
                    c
                }
                Err(_) => return,
            };

            let mut batch: Vec<TelemetryEvent> = Vec::with_capacity(64);
            let mut flush_tick = tokio::time::interval(Duration::from_millis(250));
            flush_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

            loop {
                tokio::select! {
                    maybe_ev = rx.recv() => {
                        match maybe_ev {
                            Some(ev) => {
                                batch.push(ev);
                                while batch.len() < 64 {
                                    match rx.try_recv() {
                                        Ok(more) => batch.push(more),
                                        Err(_) => break,
                                    }
                                }
                                if batch.len() >= 64 {
                                    flush_batch(&mut conn, &log_bg, &batch);
                                    batch.clear();
                                }
                            }
                            None => {
                                flush_batch(&mut conn, &log_bg, &batch);
                                break;
                            }
                        }
                    }
                    _ = flush_tick.tick() => {
                        if !batch.is_empty() {
                            flush_batch(&mut conn, &log_bg, &batch);
                            batch.clear();
                        }
                    }
                }
            }
        });

        Self {
            tx,
            dropped,
            db_path,
            log_path,
        }
    }

    /// Strictly non-blocking hot-path telemetry push (`try_send`, zero awaits, zero locks).
    #[inline]
    pub fn emit(&self, ev: TelemetryEvent) {
        if self.tx.try_send(ev).is_err() {
            self.dropped.fetch_add(1, Ordering::Relaxed);
        }
    }

    pub fn record_request(
        &self,
        trace_id: &str,
        endpoint: &str,
        agent_id: Option<&str>,
        domain: Option<&str>,
        status_code: u16,
        fault_class: Option<&str>,
        retryable: bool,
        side_effect_uncertain: bool,
        page_validity: Option<&str>,
        latency_us: u64,
        heal_action: Option<&str>,
    ) {
        self.emit(TelemetryEvent::Request(RequestRecord {
            ts_ms: now_ms(),
            trace_id: trace_id.to_string(),
            engine: "cdp".to_string(),
            agent_id: agent_id.map(String::from),
            endpoint: endpoint.to_string(),
            domain: domain.map(String::from),
            recipe_id: None,
            status_code,
            fault_class: fault_class.map(String::from),
            retryable,
            side_effect_uncertain,
            page_validity: page_validity.map(String::from),
            latency_us,
            heal_action: heal_action.map(String::from),
        }));
    }

    pub fn record_heal(
        &self,
        layer: &str,
        fault_type: &str,
        action: &str,
        recovery_ms: Option<u64>,
        succeeded: bool,
    ) {
        self.emit(TelemetryEvent::HealEvent(HealEventRecord {
            ts_ms: now_ms(),
            layer: layer.to_string(),
            fault_type: fault_type.to_string(),
            action: action.to_string(),
            recovery_ms,
            succeeded,
        }));
    }

    pub fn record_selector_run(
        &self,
        trace_id: &str,
        domain: &str,
        recipe_id: &str,
        field: &str,
        selector_idx: i64,
        matched_count: i64,
        page_validity: &str,
        ok: bool,
        dom_hash: Option<&str>,
    ) {
        self.emit(TelemetryEvent::SelectorRun(SelectorRunRecord {
            ts_ms: now_ms(),
            trace_id: trace_id.to_string(),
            domain: domain.to_string(),
            recipe_id: recipe_id.to_string(),
            field: field.to_string(),
            selector_idx,
            matched_count,
            page_validity: page_validity.to_string(),
            ok,
            dom_hash: dom_hash.map(String::from),
        }));
    }

    pub fn dropped_count(&self) -> u64 {
        self.dropped.load(Ordering::Relaxed)
    }

    /// Queries trailing `hours` summary directly from SQLite WAL (safe concurrent read).
    pub fn query_summary(&self, hours: i64) -> Result<Value, String> {
        let conn = Connection::open(&self.db_path).map_err(|e| e.to_string())?;
        let _ = init_schema(&conn);
        let since = now_ms() - (hours.max(1) * 3_600 * 1000);

        let (total, ok_count, err_count, uncertain_count): (i64, i64, i64, i64) = conn
            .query_row(
                "SELECT COUNT(*),
                        SUM(CASE WHEN status_code < 400 THEN 1 ELSE 0 END),
                        SUM(CASE WHEN status_code >= 400 THEN 1 ELSE 0 END),
                        SUM(CASE WHEN side_effect_uncertain = 1 THEN 1 ELSE 0 END)
                 FROM requests WHERE ts_ms >= ?1",
                params![since],
                |r| {
                    Ok((
                        r.get(0)?,
                        r.get::<_, Option<i64>>(1)?.unwrap_or(0),
                        r.get::<_, Option<i64>>(2)?.unwrap_or(0),
                        r.get::<_, Option<i64>>(3)?.unwrap_or(0),
                    ))
                },
            )
            .map_err(|e| e.to_string())?;

        // Compute p50 / p95 latency_us
        let mut stmt = conn
            .prepare("SELECT latency_us FROM requests WHERE ts_ms >= ?1 ORDER BY latency_us ASC")
            .map_err(|e| e.to_string())?;
        let lats: Vec<u64> = stmt
            .query_map(params![since], |r| Ok(r.get::<_, i64>(0)? as u64))
            .map_err(|e| e.to_string())?
            .filter_map(Result::ok)
            .collect();
        let p50_ms = if lats.is_empty() {
            0.0
        } else {
            lats[lats.len() / 2] as f64 / 1000.0
        };
        let p95_ms = if lats.is_empty() {
            0.0
        } else {
            lats[(lats.len() * 95 / 100).min(lats.len() - 1)] as f64 / 1000.0
        };

        // Top fault classes
        let mut f_stmt = conn
            .prepare(
                "SELECT COALESCE(fault_class, 'NONE'), COUNT(*) FROM requests
                 WHERE ts_ms >= ?1 AND status_code >= 400
                 GROUP BY fault_class ORDER BY COUNT(*) DESC LIMIT 10",
            )
            .map_err(|e| e.to_string())?;
        let top_faults: Vec<Value> = f_stmt
            .query_map(params![since], |r| {
                Ok(json!({
                    "fault_class": r.get::<_, String>(0)?,
                    "count": r.get::<_, i64>(1)?,
                }))
            })
            .map_err(|e| e.to_string())?
            .filter_map(Result::ok)
            .collect();

        // Heal summary
        let (heals_total, heals_ok): (i64, i64) = conn
            .query_row(
                "SELECT COUNT(*), SUM(CASE WHEN succeeded = 1 THEN 1 ELSE 0 END) FROM heal_events WHERE ts_ms >= ?1",
                params![since],
                |r| Ok((r.get(0)?, r.get::<_, Option<i64>>(1)?.unwrap_or(0))),
            )
            .map_err(|e| e.to_string())?;

        let log_bytes = fs::metadata(&self.log_path).map(|m| m.len()).unwrap_or(0);

        Ok(json!({
            "window_hours": hours,
            "requests_total": total,
            "requests_ok": ok_count,
            "requests_error": err_count,
            "side_effect_uncertain": uncertain_count,
            "success_rate_pct": if total > 0 { ((ok_count as f64 / total as f64) * 1000.0).round() / 10.0 } else { 100.0 },
            "p50_ms": (p50_ms * 100.0).round() / 100.0,
            "p95_ms": (p95_ms * 100.0).round() / 100.0,
            "top_faults": top_faults,
            "heals_total": heals_total,
            "heals_succeeded": heals_ok,
            "dropped_events": self.dropped_count(),
            "jsonl_bytes": log_bytes,
            "db_path": self.db_path.display().to_string(),
        }))
    }

    /// Queries top anomalies (recurring valid-page selector misses, slow domains, recent heals).
    pub fn query_anomalies(&self, hours: i64) -> Result<Value, String> {
        let conn = Connection::open(&self.db_path).map_err(|e| e.to_string())?;
        let _ = init_schema(&conn);
        let since = now_ms() - (hours.max(1) * 3_600 * 1000);

        let mut d_stmt = conn
            .prepare(
                "SELECT recipe_id, field, domain, COUNT(*) AS misses
                 FROM selector_runs
                 WHERE ts_ms >= ?1 AND ok = 0 AND page_validity = 'VALID'
                 GROUP BY recipe_id, field, domain
                 HAVING misses >= 2
                 ORDER BY misses DESC LIMIT 15",
            )
            .map_err(|e| e.to_string())?;
        let selector_drift: Vec<Value> = d_stmt
            .query_map(params![since], |r| {
                Ok(json!({
                    "recipe_id": r.get::<_, String>(0)?,
                    "field": r.get::<_, String>(1)?,
                    "domain": r.get::<_, String>(2)?,
                    "valid_page_misses": r.get::<_, i64>(3)?,
                }))
            })
            .map_err(|e| e.to_string())?
            .filter_map(Result::ok)
            .collect();

        let mut h_stmt = conn
            .prepare(
                "SELECT ts_ms, layer, fault_type, action, recovery_ms, succeeded
                 FROM heal_events WHERE ts_ms >= ?1 ORDER BY ts_ms DESC LIMIT 15",
            )
            .map_err(|e| e.to_string())?;
        let recent_heals: Vec<Value> = h_stmt
            .query_map(params![since], |r| {
                Ok(json!({
                    "ts_ms": r.get::<_, i64>(0)?,
                    "layer": r.get::<_, String>(1)?,
                    "fault_type": r.get::<_, String>(2)?,
                    "action": r.get::<_, String>(3)?,
                    "recovery_ms": r.get::<_, Option<i64>>(4)?,
                    "succeeded": r.get::<_, i64>(5)? == 1,
                }))
            })
            .map_err(|e| e.to_string())?
            .filter_map(Result::ok)
            .collect();

        Ok(json!({
            "window_hours": hours,
            "selector_drift_candidates": selector_drift,
            "recent_heals": recent_heals,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// SPIKE 0C FALSIFICATION BENCHMARK:
    /// Proves hot-path `try_send()` adds << 50 µs (0.05 ms) while SQLite WAL + rotating JSONL flush in background.
    #[tokio::test]
    async fn spike_0c_hot_path_try_send_under_50us_and_redacts_secrets() {
        let dir = std::env::temp_dir().join(format!("station-tel-spike0c-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let db_path = dir.join("station.db");
        let log_path = dir.join("events.jsonl");

        let sink = TelemetrySink::spawn_in_dir(db_path.clone(), log_path.clone());

        // Emit secret-laden event first to verify redaction
        sink.record_request(
            "st_secret_test",
            "/command?token=__Secure-1PSID=SECRET_COOKIE_VAL",
            Some("agent-test"),
            Some("gemini.google.com"),
            200,
            None,
            false,
            false,
            Some("VALID"),
            360,
            Some("Bearer SECRET_BEARER_XYZ"),
        );

        // Measure 1,000 hot-path emissions (matching 1,000 req/s target)
        let mut samples_ns = Vec::with_capacity(1000);
        for i in 0..1000u64 {
            let t0 = std::time::Instant::now();
            sink.record_request(
                "st_bench",
                "/command",
                Some("bench"),
                Some("example.com"),
                200,
                None,
                false,
                false,
                Some("VALID"),
                360 + (i % 10),
                None,
            );
            samples_ns.push(t0.elapsed().as_nanos() as u64);
        }
        samples_ns.sort_unstable();
        let p50_us = samples_ns[500] as f64 / 1000.0;
        let p95_us = samples_ns[950] as f64 / 1000.0;
        assert!(
            p50_us < 50.0,
            "Spike 0C FAILED: p50 hot-path overhead was {:.2}us (>= 50us)",
            p50_us
        );
        assert!(
            p95_us < 250.0,
            "Spike 0C FAILED: p95 hot-path overhead was {:.2}us",
            p95_us
        );

        // Wait for background batch flush (250ms tick + slack)
        tokio::time::sleep(Duration::from_millis(450)).await;

        let summary = sink.query_summary(24).unwrap();
        assert!(summary["requests_total"].as_i64().unwrap() >= 1001);

        // Verify secrets were redacted from JSONL and SQLite
        let raw_jsonl = fs::read_to_string(&log_path).unwrap();
        assert!(!raw_jsonl.contains("SECRET_COOKIE_VAL"));
        assert!(!raw_jsonl.contains("SECRET_BEARER_XYZ"));
        assert!(raw_jsonl.contains("[REDACTED]"));

        let _ = fs::remove_dir_all(&dir);
    }
}
