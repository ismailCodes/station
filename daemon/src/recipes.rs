//! Versioned Declarative Site Recipes, Runtime Fallback Chains & Drift Fixture Exporter.
//!
//! Loop A (0 LLM tokens, <100ms):
//! - Runs all ordered fallback selectors for each recipe field in a single CDP eval.
//! - Classifies `PageValidity` BEFORE blaming selectors (anti-poisoning gate).
//! - Exports sanitized `VALID`-page total drift cases into `evals/gold.jsonl`.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::contract::PageValidity;
use crate::safety::{classify_page_validity, redact_sensitive};
use crate::telemetry::{default_station_home, SelectorRunRecord, TelemetryEvent, TelemetrySink};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RecipeField {
    pub name: String,
    pub selectors: Vec<String>,
    #[serde(default)]
    pub required: bool,
    #[serde(default)]
    pub attr: Option<String>,
    #[serde(default = "default_max_matches")]
    pub max_matches: usize,
}

fn default_max_matches() -> usize {
    25
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SiteRecipe {
    pub id: String,
    pub version: u32,
    pub domain: String,
    #[serde(default = "default_timeout_ms")]
    pub timeout_ms: u64,
    #[serde(default)]
    pub min_items: usize,
    pub fields: Vec<RecipeField>,
}

fn default_timeout_ms() -> u64 {
    12_000
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FieldOutcome {
    pub field: String,
    pub matched_selector_idx: Option<usize>,
    pub matched_count: usize,
    pub values: Vec<String>,
    pub used_fallback: bool,
    pub required: bool,
    pub ok: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct RecipeRunResult {
    pub ok: bool,
    pub recipe_id: String,
    pub domain: String,
    pub url: String,
    pub title: String,
    pub page_validity: PageValidity,
    pub drift_detected: bool,
    pub healed_via_fallback: bool,
    pub fields: Vec<FieldOutcome>,
    pub gold_fixture_exported: bool,
}

pub fn default_recipes_dir() -> PathBuf {
    if let Ok(custom) = std::env::var("STATION_RECIPES_DIR") {
        if !custom.trim().is_empty() {
            return PathBuf::from(custom);
        }
    }
    let home_dir = default_station_home().join("recipes");
    if home_dir.is_dir() {
        return home_dir;
    }
    let cwd_dir = PathBuf::from("recipes");
    if cwd_dir.is_dir() {
        return cwd_dir;
    }
    home_dir
}

pub fn default_gold_eval_path() -> PathBuf {
    if let Ok(custom) = std::env::var("STATION_GOLD_EVAL_FILE") {
        if !custom.trim().is_empty() {
            return PathBuf::from(custom);
        }
    }
    let cwd_eval = PathBuf::from("evals").join("gold.jsonl");
    if cwd_eval.parent().is_some_and(|p| p.is_dir()) {
        return cwd_eval;
    }
    default_station_home().join("evals").join("gold.jsonl")
}

pub fn load_recipe(recipes_dir: &Path, recipe_id: &str) -> Result<SiteRecipe, String> {
    let safe_id: String = recipe_id
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
        .collect();
    if safe_id.is_empty() || safe_id != recipe_id {
        return Err(format!("Invalid recipe_id '{}'", recipe_id));
    }
    let path = recipes_dir.join(format!("{}.json", safe_id));
    let raw = fs::read_to_string(&path)
        .map_err(|e| format!("Recipe '{}' not found at {}: {}", safe_id, path.display(), e))?;
    serde_json::from_str::<SiteRecipe>(&raw)
        .map_err(|e| format!("Invalid recipe JSON in {}: {}", path.display(), e))
}

pub fn list_recipes(recipes_dir: &Path) -> Vec<SiteRecipe> {
    let mut out = Vec::new();
    let Ok(rd) = fs::read_dir(recipes_dir) else {
        return out;
    };
    for entry in rd.flatten() {
        let path = entry.path();
        if path.extension().and_then(|s| s.to_str()) == Some("json") {
            if let Ok(raw) = fs::read_to_string(&path) {
                if let Ok(r) = serde_json::from_str::<SiteRecipe>(&raw) {
                    out.push(r);
                }
            }
        }
    }
    out.sort_by(|a, b| a.id.cmp(&b.id));
    out
}

/// Generates single-roundtrip DOM extraction JS with full ordered fallback evaluation.
pub fn build_recipe_eval_js(recipe: &SiteRecipe) -> String {
    let fields_json = serde_json::to_string(&recipe.fields).unwrap_or_else(|_| "[]".to_string());
    format!(
        r#"(() => {{
  const fields = {fields_json};
  const url = String(location.href || '');
  const title = String(document.title || '');
  const bodyText = String(document.body?.innerText || '').replace(/\s+/g, ' ').trim();
  const bodyExcerpt = bodyText.slice(0, 1400);
  // Simple FNV-1a hash of structural tags + body prefix for drift tracking
  let h = 2166136261;
  const sig = title + '|' + bodyExcerpt.slice(0, 256);
  for (let i = 0; i < sig.length; i++) {{
    h ^= sig.charCodeAt(i);
    h = Math.imul(h, 16777619);
  }}
  const domHash = (h >>> 0).toString(16).padStart(8, '0');

  const results = [];
  for (const f of fields) {{
    const attempts = [];
    let matchedIdx = null;
    let matchedCount = 0;
    let values = [];
    const sels = Array.isArray(f.selectors) ? f.selectors : [];
    const maxM = f.max_matches || 25;
    for (let idx = 0; idx < sels.length; idx++) {{
      const sel = sels[idx];
      let nodes = [];
      try {{
        nodes = Array.from(document.querySelectorAll(sel));
      }} catch (_) {{
        nodes = [];
      }}
      const count = nodes.length;
      attempts.push({{ idx, count }});
      if (count > 0 && matchedIdx === null) {{
        matchedIdx = idx;
        matchedCount = count;
        values = nodes.slice(0, maxM).map(el => {{
          const raw = f.attr ? (el.getAttribute(f.attr) || '') : (el.innerText || el.textContent || '');
          return String(raw).replace(/\s+/g, ' ').trim().slice(0, 300);
        }}).filter(Boolean);
        break;
      }}
    }}
    results.push({{
      field: f.name,
      required: !!f.required,
      matchedIdx,
      matchedCount,
      values,
      attempts
    }});
  }}
  return {{ url, title, bodyExcerpt, domHash, results }};
}})()"#,
        fields_json = fields_json
    )
}

/// Evaluates raw DOM extraction payload, logs telemetry rows, enforces page-validity
/// gating, and exports sanitized drift fixtures into `gold_eval_path` when needed.
pub fn process_recipe_eval(
    recipe: &SiteRecipe,
    eval_val: &Value,
    trace_id: &str,
    telemetry: Option<&TelemetrySink>,
    gold_eval_path: Option<&Path>,
) -> RecipeRunResult {
    let url = eval_val
        .get("url")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let title = eval_val
        .get("title")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let body_excerpt = eval_val
        .get("bodyExcerpt")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let dom_hash = eval_val
        .get("domHash")
        .and_then(|v| v.as_str())
        .map(String::from);

    let page_validity = classify_page_validity(&url, &title, body_excerpt, None);
    let ts_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0);

    let mut outcomes = Vec::new();
    let mut healed_via_fallback = false;
    let mut required_missing = false;

    if let Some(arr) = eval_val.get("results").and_then(|v| v.as_array()) {
        for item in arr {
            let field = item
                .get("field")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let required = item.get("required").and_then(|v| v.as_bool()).unwrap_or(false);
            let matched_idx = item
                .get("matchedIdx")
                .and_then(|v| v.as_u64())
                .map(|v| v as usize);
            let matched_count = item
                .get("matchedCount")
                .and_then(|v| v.as_u64())
                .unwrap_or(0) as usize;
            let values: Vec<String> = item
                .get("values")
                .and_then(|v| v.as_array())
                .map(|vs| {
                    vs.iter()
                        .filter_map(|x| x.as_str().map(String::from))
                        .collect()
                })
                .unwrap_or_default();

            let used_fallback = matched_idx.is_some_and(|i| i > 0);
            if used_fallback {
                healed_via_fallback = true;
            }
            let ok = matched_idx.is_some() && matched_count > 0;
            if required && !ok {
                required_missing = true;
            }

            // Record every tried selector attempt into `selector_runs` with exact `page_validity`
            if let Some(sink) = telemetry {
                if let Some(attempts) = item.get("attempts").and_then(|v| v.as_array()) {
                    for att in attempts {
                        let s_idx = att.get("idx").and_then(|v| v.as_i64()).unwrap_or(0);
                        let cnt = att.get("count").and_then(|v| v.as_i64()).unwrap_or(0);
                        sink.emit(TelemetryEvent::SelectorRun(SelectorRunRecord {
                            ts_ms,
                            trace_id: trace_id.to_string(),
                            domain: recipe.domain.clone(),
                            recipe_id: recipe.id.clone(),
                            field: field.clone(),
                            selector_idx: s_idx,
                            matched_count: cnt,
                            page_validity: page_validity.as_str().to_string(),
                            ok: cnt > 0,
                            dom_hash: dom_hash.clone(),
                        }));
                    }
                }
            }

            outcomes.push(FieldOutcome {
                field,
                matched_selector_idx: matched_idx,
                matched_count,
                values,
                used_fallback,
                required,
                ok,
            });
        }
    }

    let max_items = outcomes.iter().map(|o| o.matched_count).max().unwrap_or(0);
    let below_min = recipe.min_items > 0 && max_items < recipe.min_items;
    let drift_detected = page_validity == PageValidity::Valid && (required_missing || below_min);
    let ok = page_validity == PageValidity::Valid && !drift_detected;

    let mut gold_fixture_exported = false;
    if drift_detected {
        if let Some(gold_path) = gold_eval_path {
            gold_fixture_exported = export_sanitized_drift_fixture(
                gold_path,
                recipe,
                &url,
                &title,
                body_excerpt,
                dom_hash.as_deref(),
                &outcomes,
                ts_ms,
            );
        }
    }

    RecipeRunResult {
        ok,
        recipe_id: recipe.id.clone(),
        domain: recipe.domain.clone(),
        url: redact_sensitive(&url),
        title,
        page_validity,
        drift_detected,
        healed_via_fallback,
        fields: outcomes,
        gold_fixture_exported,
    }
}

fn export_sanitized_drift_fixture(
    gold_path: &Path,
    recipe: &SiteRecipe,
    url: &str,
    title: &str,
    body_excerpt: &str,
    dom_hash: Option<&str>,
    outcomes: &[FieldOutcome],
    ts_ms: i64,
) -> bool {
    if let Some(p) = gold_path.parent() {
        let _ = fs::create_dir_all(p);
    }
    let failed_fields: Vec<&str> = outcomes
        .iter()
        .filter(|o| !o.ok)
        .map(|o| o.field.as_str())
        .collect();
    let fixture = json!({
        "id": format!("drift_{}_{}", recipe.id, ts_ms),
        "kind": "selector_drift",
        "ts_ms": ts_ms,
        "recipe_id": recipe.id,
        "domain": recipe.domain,
        "url": redact_sensitive(url),
        "title": redact_sensitive(title),
        "dom_hash": dom_hash,
        "failed_fields": failed_fields,
        "body_excerpt": redact_sensitive(&body_excerpt.chars().take(600).collect::<String>()),
        "expected_page_validity": "VALID"
    });
    if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(gold_path) {
        if let Ok(line) = serde_json::to_string(&fixture) {
            return writeln!(f, "{}", line).is_ok();
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_recipe() -> SiteRecipe {
        SiteRecipe {
            id: "test_jobs".into(),
            version: 1,
            domain: "example.com".into(),
            timeout_ms: 10_000,
            min_items: 1,
            fields: vec![RecipeField {
                name: "job_cards".into(),
                selectors: vec![".old-card".into(), "[data-job-card]".into()],
                required: true,
                attr: None,
                max_matches: 10,
            }],
        }
    }

    #[test]
    fn challenge_page_never_flags_selector_drift_or_exports_gold_fixture() {
        let recipe = sample_recipe();
        let dir = std::env::temp_dir().join(format!("station-recipe-chal-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let gold = dir.join("gold.jsonl");

        let eval = json!({
            "url": "https://www.upwork.com/nx/find-work/",
            "title": "Just a moment...",
            "bodyExcerpt": "Verify you are human cf-turnstile checking connection security",
            "domHash": "deadbeef",
            "results": [{
                "field": "job_cards",
                "required": true,
                "matchedIdx": null,
                "matchedCount": 0,
                "values": [],
                "attempts": [{"idx": 0, "count": 0}, {"idx": 1, "count": 0}]
            }]
        });

        let res = process_recipe_eval(&recipe, &eval, "st_test", None, Some(&gold));
        assert_eq!(res.page_validity, PageValidity::ChallengeCaptcha);
        assert!(!res.ok);
        assert!(!res.drift_detected);
        assert!(!res.gold_fixture_exported);
        assert!(!gold.exists());
    }

    #[test]
    fn valid_page_total_miss_exports_sanitized_drift_fixture() {
        let recipe = sample_recipe();
        let dir = std::env::temp_dir().join(format!("station-recipe-drift-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let gold = dir.join("gold.jsonl");

        let eval = json!({
            "url": "https://example.com/jobs?__Secure-1PSID=SECRET999",
            "title": "Open Engineering Jobs",
            "bodyExcerpt": "We have 42 open senior Rust engineering roles available right now across remote teams worldwide.",
            "domHash": "1234abcd",
            "results": [{
                "field": "job_cards",
                "required": true,
                "matchedIdx": null,
                "matchedCount": 0,
                "values": [],
                "attempts": [{"idx": 0, "count": 0}, {"idx": 1, "count": 0}]
            }]
        });

        let res = process_recipe_eval(&recipe, &eval, "st_test2", None, Some(&gold));
        assert_eq!(res.page_validity, PageValidity::Valid);
        assert!(res.drift_detected);
        assert!(res.gold_fixture_exported);
        let raw = fs::read_to_string(&gold).unwrap();
        assert!(!raw.contains("SECRET999"));
        assert!(raw.contains("[REDACTED]"));
        let _ = fs::remove_dir_all(&dir);
    }
}
