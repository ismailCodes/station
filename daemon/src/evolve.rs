//! Deterministic, Anti-Poisoning Self-Improvement Tuner (`station evolve`).
//!
//! Loop B (0 LLM tokens, hourly or on-demand):
//! 1. Per-Domain Adaptive Timeout Tuning:
//!    - Computes trailing 7-day p95 on `VALID` pages with `N >= 30` samples.
//!    - Clamps to `[4000ms, 45000ms]` and damps change to `<= 25%` per cycle.
//! 2. Fallback Selector Priority Promotion:
//!    - STRICTLY excludes non-`VALID` pages (`CHALLENGE_CAPTCHA`, `LOGIN_WALL`, `HTTP_ERROR`, `EMPTY_LOAD`).
//!    - Blocks promotion if the domain saw ANY `CHALLENGE_CAPTCHA` in the trailing 30 minutes.
//!    - Promotes fallback `#k` to index `0` ONLY when `#0` failed `>= 3` consecutive `VALID` runs
//!      AND `#k` succeeded `>= 5` consecutive `VALID` runs.
//!    - Writes atomically (`.tmp` -> rename + `.bak`) and logs full `prev_json` in `tuning_ledger`
//!      so `station evolve --rollback <id>` restores byte-identical state in `< 2s`.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};
use rusqlite::{params, Connection};
use serde::Serialize;
use serde_json::{json, Value};

use crate::recipes::{list_recipes, SiteRecipe};
use crate::telemetry::init_schema;

pub const MIN_TIMEOUT_SAMPLES: usize = 30;
pub const MIN_TIMEOUT_MS: u64 = 4_000;
pub const MAX_TIMEOUT_MS: u64 = 45_000;
pub const MAX_DAMPING_RATIO: f64 = 0.25; // <= 25% shift per cycle (prevents oscillation)
pub const PRIMARY_CONSECUTIVE_MISSES: usize = 3;
pub const FALLBACK_CONSECUTIVE_HITS: usize = 5;
pub const CHALLENGE_COOLDOWN_MS: i64 = 30 * 60 * 1000;

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

#[derive(Debug, Clone, Serialize)]
pub struct TuningAction {
    pub ledger_id: Option<i64>,
    pub kind: String,
    pub target: String,
    pub summary: String,
    pub evidence_runs: i64,
    pub applied: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct TuneReport {
    pub dry_run: bool,
    pub actions: Vec<TuningAction>,
    pub skipped_challenge_domains: Vec<String>,
}

fn atomic_write_recipe(recipes_dir: &Path, recipe: &SiteRecipe) -> Result<String, String> {
    let target = recipes_dir.join(format!("{}.json", recipe.id));
    let bak = recipes_dir.join(format!("{}.json.bak", recipe.id));
    let tmp = recipes_dir.join(format!("{}.json.tmp", recipe.id));

    let next_json = serde_json::to_string_pretty(recipe).map_err(|e| e.to_string())?;
    if target.exists() {
        let _ = fs::copy(&target, &bak);
    }
    fs::write(&tmp, format!("{}\n", next_json)).map_err(|e| e.to_string())?;
    fs::rename(&tmp, &target).map_err(|e| e.to_string())?;
    Ok(next_json)
}

fn has_recent_challenge(conn: &Connection, domain: &str, since_ms: i64) -> bool {
    let req_ch: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM requests WHERE domain = ?1 AND ts_ms >= ?2 AND (page_validity = 'CHALLENGE_CAPTCHA' OR fault_class = 'CHALLENGE_BLOCKED')",
            params![domain, since_ms],
            |r| r.get(0),
        )
        .unwrap_or(0);
    if req_ch > 0 {
        return true;
    }
    let sel_ch: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM selector_runs WHERE domain = ?1 AND ts_ms >= ?2 AND page_validity = 'CHALLENGE_CAPTCHA'",
            params![domain, since_ms],
            |r| r.get(0),
        )
        .unwrap_or(0);
    sel_ch > 0
}

fn compute_damped_timeout(current_ms: u64, p95_ms: f64) -> u64 {
    let raw_target = (p95_ms * 2.2).round().clamp(MIN_TIMEOUT_MS as f64, MAX_TIMEOUT_MS as f64);
    let cur = current_ms.max(1) as f64;
    let max_delta = cur * MAX_DAMPING_RATIO;
    let damped = if raw_target > cur {
        (cur + max_delta).min(raw_target)
    } else {
        (cur - max_delta).max(raw_target)
    };
    (damped.round() as u64).clamp(MIN_TIMEOUT_MS, MAX_TIMEOUT_MS)
}

/// Runs Loop B deterministic self-tuning over SQLite WAL telemetry & recipes directory.
pub fn run_tune(db_path: &Path, recipes_dir: &Path, dry_run: bool) -> Result<TuneReport, String> {
    let conn = Connection::open(db_path).map_err(|e| e.to_string())?;
    init_schema(&conn).map_err(|e| e.to_string())?;

    let now = now_ms();
    let seven_days_ago = now - (7 * 86_400 * 1000);
    let challenge_since = now - CHALLENGE_COOLDOWN_MS;

    let recipes = list_recipes(recipes_dir);
    let mut actions = Vec::new();
    let mut skipped_challenge_domains = Vec::new();

    for mut recipe in recipes {
        if has_recent_challenge(&conn, &recipe.domain, challenge_since) {
            skipped_challenge_domains.push(recipe.domain.clone());
            continue;
        }

        let recipe_path = recipes_dir.join(format!("{}.json", recipe.id));
        let prev_raw = fs::read_to_string(&recipe_path).unwrap_or_default();
        let mut modified = false;

        // 1. Damped Per-Domain Timeout Tuning (only VALID pages, N >= 30)
        let mut t_stmt = conn
            .prepare(
                "SELECT latency_us FROM requests
                 WHERE domain = ?1 AND ts_ms >= ?2 AND status_code < 400 AND page_validity = 'VALID'
                 ORDER BY latency_us ASC",
            )
            .map_err(|e| e.to_string())?;
        let lats: Vec<u64> = t_stmt
            .query_map(params![recipe.domain, seven_days_ago], |r| {
                Ok(r.get::<_, i64>(0)? as u64)
            })
            .map_err(|e| e.to_string())?
            .filter_map(Result::ok)
            .collect();

        if lats.len() >= MIN_TIMEOUT_SAMPLES {
            let p95_ms = lats[(lats.len() * 95 / 100).min(lats.len() - 1)] as f64 / 1000.0;
            let next_timeout = compute_damped_timeout(recipe.timeout_ms, p95_ms);
            if next_timeout != recipe.timeout_ms {
                let old_t = recipe.timeout_ms;
                recipe.timeout_ms = next_timeout;
                modified = true;
                actions.push(TuningAction {
                    ledger_id: None,
                    kind: "timeout_tune".into(),
                    target: format!("{}:timeout_ms", recipe.id),
                    summary: format!(
                        "{} timeout {}ms -> {}ms (p95={:.1}ms, n={}, <=25% damped)",
                        recipe.id, old_t, next_timeout, p95_ms, lats.len()
                    ),
                    evidence_runs: lats.len() as i64,
                    applied: !dry_run,
                });
            }
        }

        // 2. Anti-Poisoning Fallback Selector Promotion (ONLY page_validity = 'VALID')
        // Exclude selector_runs at or before the latest applied tuning for this recipe so old
        // pre-promotion indices never flip-flop selectors back on subsequent hourly cycles.
        let last_tuned_ms: i64 = conn
            .query_row(
                "SELECT COALESCE(MAX(ts_ms), 0) FROM tuning_ledger WHERE target = ?1 AND status = 'applied'",
                params![recipe.id],
                |r| r.get(0),
            )
            .unwrap_or(0);
        let selector_since = if last_tuned_ms > seven_days_ago {
            last_tuned_ms
        } else {
            seven_days_ago.saturating_sub(1)
        };
        for field in &mut recipe.fields {
            if field.selectors.len() < 2 {
                continue;
            }
            // Check trailing consecutive misses on selector_idx = 0 (strictly VALID pages)
            let mut s0 = conn
                .prepare(
                    "SELECT ok FROM selector_runs
                     WHERE recipe_id = ?1 AND field = ?2 AND selector_idx = 0 AND page_validity = 'VALID' AND ts_ms > ?3
                     ORDER BY id DESC LIMIT ?4",
                )
                .map_err(|e| e.to_string())?;
            let p0_recent: Vec<i64> = s0
                .query_map(
                    params![recipe.id, field.name, selector_since, PRIMARY_CONSECUTIVE_MISSES as i64],
                    |r| r.get(0),
                )
                .map_err(|e| e.to_string())?
                .filter_map(Result::ok)
                .collect();

            let primary_broken = p0_recent.len() >= PRIMARY_CONSECUTIVE_MISSES
                && p0_recent.iter().all(|&ok| ok == 0);
            if !primary_broken {
                continue;
            }

            // Look for a fallback index k >= 1 with >= 5 consecutive VALID hits
            let mut promoted_idx: Option<usize> = None;
            for k in 1..field.selectors.len() {
                let mut sk = conn
                    .prepare(
                        "SELECT ok FROM selector_runs
                         WHERE recipe_id = ?1 AND field = ?2 AND selector_idx = ?3 AND page_validity = 'VALID' AND ts_ms > ?4
                         ORDER BY id DESC LIMIT ?5",
                    )
                    .map_err(|e| e.to_string())?;
                let pk_recent: Vec<i64> = sk
                    .query_map(
                        params![
                            recipe.id,
                            field.name,
                            k as i64,
                            selector_since,
                            FALLBACK_CONSECUTIVE_HITS as i64
                        ],
                        |r| r.get(0),
                    )
                    .map_err(|e| e.to_string())?
                    .filter_map(Result::ok)
                    .collect();

                if pk_recent.len() >= FALLBACK_CONSECUTIVE_HITS && pk_recent.iter().all(|&ok| ok == 1) {
                    promoted_idx = Some(k);
                    break;
                }
            }

            if let Some(k) = promoted_idx {
                let winner = field.selectors.remove(k);
                field.selectors.insert(0, winner.clone());
                modified = true;
                actions.push(TuningAction {
                    ledger_id: None,
                    kind: "selector_promote".into(),
                    target: format!("{}:{}", recipe.id, field.name),
                    summary: format!(
                        "Promoted fallback #{} ('{}') to primary on {}:{} ({} valid misses / {} valid hits)",
                        k, winner, recipe.id, field.name, PRIMARY_CONSECUTIVE_MISSES, FALLBACK_CONSECUTIVE_HITS
                    ),
                    evidence_runs: (PRIMARY_CONSECUTIVE_MISSES + FALLBACK_CONSECUTIVE_HITS) as i64,
                    applied: !dry_run,
                });
            }
        }

        if modified && !dry_run {
            recipe.version = recipe.version.saturating_add(1);
            let next_json = atomic_write_recipe(recipes_dir, &recipe)?;
            conn.execute(
                "INSERT INTO tuning_ledger (ts_ms, kind, target, prev_json, next_json, evidence_runs, status)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'applied')",
                params![
                    now,
                    "recipe_tune",
                    recipe.id,
                    prev_raw,
                    next_json,
                    actions.last().map(|a| a.evidence_runs).unwrap_or(0)
                ],
            )
            .map_err(|e| e.to_string())?;
            let lid = conn.last_insert_rowid();
            for a in actions.iter_mut().rev() {
                if a.target.starts_with(&format!("{}:", recipe.id)) && a.ledger_id.is_none() {
                    a.ledger_id = Some(lid);
                }
            }
        }
    }

    Ok(TuneReport {
        dry_run,
        actions,
        skipped_challenge_domains,
    })
}

/// Restores the byte-exact `prev_json` for a tuning ledger entry in `< 2s`.
pub fn rollback_tuning(db_path: &Path, recipes_dir: &Path, ledger_id: i64) -> Result<Value, String> {
    let conn = Connection::open(db_path).map_err(|e| e.to_string())?;
    init_schema(&conn).map_err(|e| e.to_string())?;

    let (target, prev_json, status): (String, String, String) = conn
        .query_row(
            "SELECT target, prev_json, status FROM tuning_ledger WHERE id = ?1",
            params![ledger_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .map_err(|e| format!("Ledger entry #{} not found: {}", ledger_id, e))?;

    if status == "rolled_back" {
        return Err(format!("Ledger entry #{} is already rolled back", ledger_id));
    }

    let recipe_path: PathBuf = recipes_dir.join(format!("{}.json", target));
    let tmp = recipes_dir.join(format!("{}.json.rollback.tmp", target));
    fs::write(&tmp, &prev_json).map_err(|e| e.to_string())?;
    fs::rename(&tmp, &recipe_path).map_err(|e| e.to_string())?;

    conn.execute(
        "UPDATE tuning_ledger SET status = 'rolled_back' WHERE id = ?1",
        params![ledger_id],
    )
    .map_err(|e| e.to_string())?;

    Ok(json!({
        "ok": true,
        "ledger_id": ledger_id,
        "restored_recipe": target,
        "path": recipe_path.display().to_string(),
    }))
}

pub fn list_ledger(db_path: &Path, limit: usize) -> Result<Vec<Value>, String> {
    let conn = Connection::open(db_path).map_err(|e| e.to_string())?;
    init_schema(&conn).map_err(|e| e.to_string())?;
    let mut stmt = conn
        .prepare(
            "SELECT id, ts_ms, kind, target, evidence_runs, status
             FROM tuning_ledger ORDER BY id DESC LIMIT ?1",
        )
        .map_err(|e| e.to_string())?;
    let rows = stmt
        .query_map(params![limit as i64], |r| {
            Ok(json!({
                "id": r.get::<_, i64>(0)?,
                "ts_ms": r.get::<_, i64>(1)?,
                "kind": r.get::<_, String>(2)?,
                "target": r.get::<_, String>(3)?,
                "evidence_runs": r.get::<_, i64>(4)?,
                "status": r.get::<_, String>(5)?,
            }))
        })
        .map_err(|e| e.to_string())?
        .filter_map(Result::ok)
        .collect();
    Ok(rows)
}

pub fn status(db_path: &Path, recipes_dir: &Path) -> Result<Value, String> {
    let conn = Connection::open(db_path).map_err(|e| e.to_string())?;
    init_schema(&conn).map_err(|e| e.to_string())?;

    let requests_total: i64 = conn
        .query_row("SELECT COUNT(*) FROM requests", [], |r| r.get(0))
        .unwrap_or(0);
    let requests_valid: i64 = conn
        .query_row("SELECT COUNT(*) FROM requests WHERE page_validity = 'VALID'", [], |r| r.get(0))
        .unwrap_or(0);
    let selector_runs_total: i64 = conn
        .query_row("SELECT COUNT(*) FROM selector_runs", [], |r| r.get(0))
        .unwrap_or(0);
    let selector_runs_valid: i64 = conn
        .query_row("SELECT COUNT(*) FROM selector_runs WHERE page_validity = 'VALID'", [], |r| r.get(0))
        .unwrap_or(0);
    let ledger_total: i64 = conn
        .query_row("SELECT COUNT(*) FROM tuning_ledger", [], |r| r.get(0))
        .unwrap_or(0);
    let recipes = list_recipes(recipes_dir);
    let recent_ledger = list_ledger(db_path, 10).unwrap_or_default();

    Ok(json!({
        "ok": true,
        "recipes_count": recipes.len(),
        "requests_total": requests_total,
        "requests_valid": requests_valid,
        "selector_runs_total": selector_runs_total,
        "selector_runs_valid": selector_runs_valid,
        "tuning_ledger_total": ledger_total,
        "recent_ledger": recent_ledger,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::recipes::RecipeField;

    fn setup_env(tag: &str) -> (PathBuf, PathBuf, PathBuf) {
        let root = std::env::temp_dir().join(format!("station-evolve-{}-{}", tag, std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let recipes_dir = root.join("recipes");
        fs::create_dir_all(&recipes_dir).unwrap();
        let db_path = root.join("station.db");

        let recipe = SiteRecipe {
            id: "upwork_jobs".into(),
            version: 1,
            domain: "upwork.com".into(),
            timeout_ms: 10_000,
            min_items: 1,
            fields: vec![RecipeField {
                name: "cards".into(),
                selectors: vec![".broken-primary".into(), "article[data-test='JobTile']".into()],
                required: true,
                attr: None,
                max_matches: 20,
            }],
        };
        let raw = serde_json::to_string_pretty(&recipe).unwrap();
        fs::write(recipes_dir.join("upwork_jobs.json"), format!("{}\n", raw)).unwrap();

        let conn = Connection::open(&db_path).unwrap();
        init_schema(&conn).unwrap();
        (root, db_path, recipes_dir)
    }

    #[test]
    fn anti_poisoning_refuses_promotion_on_challenge_or_login_pages() {
        let (root, db_path, recipes_dir) = setup_env("antipoison");
        let conn = Connection::open(&db_path).unwrap();
        let now = now_ms();

        // Inject 10 CHALLENGE_CAPTCHA + LOGIN_WALL runs where primary missed and fallback matched
        for i in 0..10 {
            let pv = if i % 2 == 0 { "CHALLENGE_CAPTCHA" } else { "LOGIN_WALL" };
            conn.execute(
                "INSERT INTO selector_runs (ts_ms, trace_id, domain, recipe_id, field, selector_idx, matched_count, page_validity, ok, dom_hash)
                 VALUES (?1,'t','upwork.com','upwork_jobs','cards',0,0,?2,0,'h')",
                params![now - 1000 + i, pv],
            ).unwrap();
            conn.execute(
                "INSERT INTO selector_runs (ts_ms, trace_id, domain, recipe_id, field, selector_idx, matched_count, page_validity, ok, dom_hash)
                 VALUES (?1,'t','upwork.com','upwork_jobs','cards',1,5,?2,1,'h')",
                params![now - 1000 + i, pv],
            ).unwrap();
        }
        drop(conn);

        let report = run_tune(&db_path, &recipes_dir, false).unwrap();
        assert!(report.actions.is_empty(), "MUST NOT promote on challenge/login pages!");
        assert!(report.skipped_challenge_domains.contains(&"upwork.com".to_string()));

        let after: SiteRecipe = serde_json::from_str(&fs::read_to_string(recipes_dir.join("upwork_jobs.json")).unwrap()).unwrap();
        assert_eq!(after.fields[0].selectors[0], ".broken-primary");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn valid_drift_promotes_fallback_and_rolls_back_byte_for_byte() {
        let (root, db_path, recipes_dir) = setup_env("promote_rb");
        let orig_bytes = fs::read_to_string(recipes_dir.join("upwork_jobs.json")).unwrap();
        let conn = Connection::open(&db_path).unwrap();
        let now = now_ms();

        for i in 0..6 {
            conn.execute(
                "INSERT INTO selector_runs (ts_ms, trace_id, domain, recipe_id, field, selector_idx, matched_count, page_validity, ok, dom_hash)
                 VALUES (?1,'t','upwork.com','upwork_jobs','cards',0,0,'VALID',0,'h')",
                params![now - 5000 + i],
            ).unwrap();
            conn.execute(
                "INSERT INTO selector_runs (ts_ms, trace_id, domain, recipe_id, field, selector_idx, matched_count, page_validity, ok, dom_hash)
                 VALUES (?1,'t','upwork.com','upwork_jobs','cards',1,12,'VALID',1,'h')",
                params![now - 5000 + i],
            ).unwrap();
        }
        drop(conn);

        let report = run_tune(&db_path, &recipes_dir, false).unwrap();
        assert_eq!(report.actions.len(), 1);
        assert_eq!(report.actions[0].kind, "selector_promote");
        let lid = report.actions[0].ledger_id.expect("ledger id recorded");

        let promoted: SiteRecipe = serde_json::from_str(&fs::read_to_string(recipes_dir.join("upwork_jobs.json")).unwrap()).unwrap();
        assert_eq!(promoted.fields[0].selectors[0], "article[data-test='JobTile']");
        assert_eq!(promoted.version, 2);

        // Rollback must restore byte-identical original file in < 2s
        let t0 = std::time::Instant::now();
        let rb = rollback_tuning(&db_path, &recipes_dir, lid).unwrap();
        assert!(t0.elapsed().as_millis() < 2000);
        assert_eq!(rb["ok"], true);
        let restored_bytes = fs::read_to_string(recipes_dir.join("upwork_jobs.json")).unwrap();
        assert_eq!(restored_bytes, orig_bytes);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn timeout_damping_caps_change_at_25_percent() {
        // Current 10,000ms, huge p95 20,000ms -> target 44,000ms -> damped to 12,500ms (+25%)
        assert_eq!(compute_damped_timeout(10_000, 20_000.0), 12_500);
        // Current 20,000ms, fast p95 500ms -> target 4,000ms -> damped to 15,000ms (-25%)
        assert_eq!(compute_damped_timeout(20_000, 500.0), 15_000);
    }

    #[test]
    fn run_tune_is_idempotent_after_promotion() {
        let (root, db_path, recipes_dir) = setup_env("idempotent");
        let conn = Connection::open(&db_path).unwrap();
        let now = now_ms();

        for i in 0..6 {
            conn.execute(
                "INSERT INTO selector_runs (ts_ms, trace_id, domain, recipe_id, field, selector_idx, matched_count, page_validity, ok, dom_hash)
                 VALUES (?1,'t','upwork.com','upwork_jobs','cards',0,0,'VALID',0,'h')",
                params![now - 5000 + i],
            ).unwrap();
            conn.execute(
                "INSERT INTO selector_runs (ts_ms, trace_id, domain, recipe_id, field, selector_idx, matched_count, page_validity, ok, dom_hash)
                 VALUES (?1,'t','upwork.com','upwork_jobs','cards',1,10,'VALID',1,'h')",
                params![now - 5000 + i],
            ).unwrap();
        }
        drop(conn);

        let first = run_tune(&db_path, &recipes_dir, false).unwrap();
        assert_eq!(first.actions.len(), 1);
        let second = run_tune(&db_path, &recipes_dir, false).unwrap();
        assert!(second.actions.is_empty(), "Second run_tune must be a no-op");

        let st = status(&db_path, &recipes_dir).unwrap();
        assert_eq!(st["tuning_ledger_total"], 1);
        assert_eq!(st["selector_runs_valid"], 12);
        let _ = fs::remove_dir_all(&root);
    }
}
