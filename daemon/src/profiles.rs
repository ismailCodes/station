//! Browser profile discovery, `DevToolsActivePort` resolution (Chromium 136+ / Dia / Chrome / Brave / Arc),
//! and security guardrails (profile allowlist & cookie-dump CDP blocklist).

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use serde::{Deserialize, Serialize};

use crate::browser::ChromeTarget;

#[derive(Debug, Clone)]
pub struct ActivePortInfo {
    pub browser: String,
    pub port: u16,
    #[allow(dead_code)]
    pub ws_path: String,
    pub ws_url: String,
    pub file_path: PathBuf,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProfileInfo {
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub browser_context_id: Option<String>,
    pub tab_count: usize,
    pub active: bool,
    pub allowed: bool,
}

#[derive(Debug, Clone, Default)]
pub struct ProfilePolicy {
    /// If `Some`, only profiles whose names match (case-insensitively) are accessible.
    /// Fail-closed: targets with unknown/unmapped profiles are denied when an allowlist is set.
    pub allow_profiles: Option<Vec<String>>,
    /// If `Some`, profiles whose names match (case-insensitively) are blocked; all other named
    /// profiles (including newly created ones) are allowed. Fail-closed on unknown/unmapped contexts.
    pub deny_profiles: Option<Vec<String>>,
    /// Blocks cookie-dumping raw CDP methods (`Network.getAllCookies`, `Network.getCookies`, `Storage.getCookies`) by default.
    pub allow_cookie_cdp: bool,
}

fn parse_csv_list(csv: Option<&str>) -> Option<Vec<String>> {
    csv.and_then(|raw| {
        let items: Vec<String> = raw
            .split(',')
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();
        if items.is_empty() { None } else { Some(items) }
    })
}

impl ProfilePolicy {
    pub fn from_lists(allow_csv: Option<&str>, deny_csv: Option<&str>, allow_cookie_cdp: bool) -> Self {
        Self {
            allow_profiles: parse_csv_list(allow_csv),
            deny_profiles: parse_csv_list(deny_csv),
            allow_cookie_cdp,
        }
    }

    #[allow(dead_code)]
    pub fn from_csv(csv: Option<&str>, allow_cookie_cdp: bool) -> Self {
        Self::from_lists(csv, None, allow_cookie_cdp)
    }

    pub fn has_restrictions(&self) -> bool {
        self.allow_profiles.is_some() || self.deny_profiles.is_some()
    }

    pub fn is_profile_allowed(&self, profile_name: Option<&str>) -> bool {
        if !self.has_restrictions() {
            return true;
        }
        let Some(name) = profile_name.map(|s| s.trim()).filter(|s| !s.is_empty()) else {
            // Fail-closed: never allow unmapped/unknown contexts when any allow/deny rule is active.
            return false;
        };
        if name.starts_with("context-") {
            return false;
        }
        let lower = name.to_ascii_lowercase();
        if let Some(ref denied) = self.deny_profiles {
            if denied.iter().any(|d| d.to_ascii_lowercase() == lower) {
                return false;
            }
        }
        if let Some(ref allowed) = self.allow_profiles {
            return allowed.iter().any(|a| a.to_ascii_lowercase() == lower);
        }
        true
    }

    pub fn check_cdp_method(&self, method: &str) -> Result<(), String> {
        if self.allow_cookie_cdp {
            return Ok(());
        }
        let lower = method.trim().to_ascii_lowercase();
        const BLOCKED: &[&str] = &[
            "network.getallcookies",
            "network.getcookies",
            "storage.getcookies",
        ];
        if BLOCKED.contains(&lower.as_str()) {
            return Err(format!(
                "CDP method '{}' is blocked by default to protect browser cookies. Restart station with --allow-cookie-cdp to opt in.",
                method
            ));
        }
        Ok(())
    }
}

/// Candidate `DevToolsActivePort` paths for Chromium 136+ `chrome://inspect/#remote-debugging`
/// across Dia, Google Chrome, Brave, Arc, and Chromium.
pub fn candidate_active_port_paths(browser_hint: Option<&str>) -> Vec<(&'static str, PathBuf)> {
    let home = std::env::var("HOME")
        .or_else(|_| std::env::var("USERPROFILE"))
        .unwrap_or_else(|_| ".".to_string());
    let home = PathBuf::from(home);

    #[cfg(target_os = "macos")]
    let all: Vec<(&'static str, PathBuf)> = vec![
        ("dia", home.join("Library/Application Support/Dia/User Data/DevToolsActivePort")),
        ("chrome", home.join("Library/Application Support/Google/Chrome/DevToolsActivePort")),
        ("brave", home.join("Library/Application Support/BraveSoftware/Brave-Browser/DevToolsActivePort")),
        ("arc", home.join("Library/Application Support/Arc/User Data/DevToolsActivePort")),
        ("chromium", home.join("Library/Application Support/Chromium/DevToolsActivePort")),
    ];

    #[cfg(not(target_os = "macos"))]
    let all: Vec<(&'static str, PathBuf)> = vec![
        ("chrome", home.join(".config/google-chrome/DevToolsActivePort")),
        ("chromium", home.join(".config/chromium/DevToolsActivePort")),
        ("brave", home.join(".config/BraveSoftware/Brave-Browser/DevToolsActivePort")),
    ];

    if let Some(hint) = browser_hint.map(|s| s.trim().to_ascii_lowercase()).filter(|s| !s.is_empty()) {
        let filtered: Vec<_> = all.iter().filter(|(name, _)| *name == hint).cloned().collect();
        if !filtered.is_empty() {
            return filtered;
        }
    }
    all
}

pub fn parse_active_port_file(browser: &str, path: &Path) -> Result<ActivePortInfo, String> {
    let raw = std::fs::read_to_string(path)
        .map_err(|e| format!("Failed to read {}: {}", path.display(), e))?;
    let mut lines = raw.lines().map(|l| l.trim()).filter(|l| !l.is_empty());
    let port_str = lines
        .next()
        .ok_or_else(|| format!("Empty DevToolsActivePort file: {}", path.display()))?;
    let ws_path = lines
        .next()
        .ok_or_else(|| format!("Missing WebSocket path in {}", path.display()))?;
    let port: u16 = port_str
        .parse()
        .map_err(|_| format!("Invalid port '{}' in {}", port_str, path.display()))?;
    if !ws_path.starts_with("/devtools/") {
        return Err(format!("Unexpected DevTools path '{}' in {}", ws_path, path.display()));
    }
    Ok(ActivePortInfo {
        browser: browser.to_string(),
        port,
        ws_path: ws_path.to_string(),
        ws_url: format!("ws://127.0.0.1:{}{}", port, ws_path),
        file_path: path.to_path_buf(),
    })
}

pub fn discover_active_port(
    browser_hint: Option<&str>,
    explicit_path: Option<&Path>,
) -> Result<ActivePortInfo, String> {
    if let Some(path) = explicit_path {
        let label = browser_hint.unwrap_or("browser");
        return parse_active_port_file(label, path);
    }

    let candidates = candidate_active_port_paths(browser_hint);
    for (name, path) in &candidates {
        if path.exists() {
            if let Ok(info) = parse_active_port_file(name, path) {
                return Ok(info);
            }
        }
    }

    let hint_label = browser_hint.unwrap_or("Dia/Chrome/Brave/Arc");
    Err(format!(
        "No DevToolsActivePort file found for {}. Open `chrome://inspect/#remote-debugging` in {} and enable remote debugging.",
        hint_label, hint_label
    ))
}

#[derive(Debug, Clone, Deserialize)]
pub struct DiaJxaTab {
    pub url: String,
    pub title: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct DiaJxaProfile {
    pub name: String,
    pub active: bool,
    pub tabs: Vec<DiaJxaTab>,
}

/// Queries Dia's native AppleScript/JXA dictionary for all profiles and their tabs.
/// Fast (~40ms), read-only, and returns exact user-visible profile names.
#[cfg(target_os = "macos")]
pub fn query_dia_profiles_jxa() -> Option<Vec<DiaJxaProfile>> {
    use std::process::Command;

    const JXA_SCRIPT: &str = r#"
const Dia = Application("Dia");
if (!Dia.running()) {
  "[]";
} else {
  const byName = {};
  for (const w of Dia.windows()) {
    let activeName = "";
    try { activeName = w.activeProfile().name(); } catch (_) {}
    for (const p of w.profiles()) {
      const name = p.name();
      if (!byName[name]) {
        byName[name] = { name, active: false, tabs: [] };
      }
      if (name === activeName) byName[name].active = true;
      let urls = [];
      let titles = [];
      try { urls = p.tabs.url(); } catch (_) {}
      try { titles = p.tabs.title(); } catch (_) {}
      for (let i = 0; i < urls.length; i++) {
        byName[name].tabs.push({ url: urls[i] || "", title: titles[i] || "" });
      }
    }
  }
  JSON.stringify(Object.values(byName));
}
"#;

    let out = Command::new("osascript")
        .args(["-l", "JavaScript", "-e", JXA_SCRIPT])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    serde_json::from_str::<Vec<DiaJxaProfile>>(stdout.trim()).ok()
}

#[cfg(not(target_os = "macos"))]
pub fn query_dia_profiles_jxa() -> Option<Vec<DiaJxaProfile>> {
    None
}

/// Creates a new tab inside a specific Dia profile via AppleScript.
/// If `background` is true, immediately restores focus to whichever profile was active before.
#[cfg(target_os = "macos")]
pub fn create_dia_tab_in_profile(profile_name: &str, url: &str, background: bool) -> Result<(), String> {
    use std::process::Command;

    let script = r#"
on run argv
  set targetProfile to item 1 of argv
  set targetUrl to item 2 of argv
  set keepBg to (item 3 of argv) is "true"
  tell application "Dia"
    set prevProf to active profile of front window
    set prevName to name of prevProf
    set p to first profile of front window whose name is targetProfile
    make new tab at p with properties {URL:targetUrl}
    if keepBg and prevName is not targetProfile then
      focus prevProf
    end if
  end tell
end run
"#;

    let out = Command::new("osascript")
        .args(["-e", script, "--", profile_name, url, if background { "true" } else { "false" }])
        .output()
        .map_err(|e| format!("Failed to invoke osascript for Dia tab creation: {}", e))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        return Err(format!("Dia AppleScript tab creation failed: {}", stderr.trim()));
    }
    Ok(())
}

#[cfg(not(target_os = "macos"))]
pub fn create_dia_tab_in_profile(_profile_name: &str, _url: &str, _background: bool) -> Result<(), String> {
    Err("Dia AppleScript tab creation is only supported on macOS.".to_string())
}

fn strip_url_fragment_query(u: &str) -> &str {
    u.split(['#', '?']).next().unwrap_or(u)
}

fn url_host(u: &str) -> &str {
    let rest = u.split("://").nth(1).unwrap_or("");
    rest.split(['/', '?', '#']).next().unwrap_or("")
}

/// Maps CDP `browserContextId`s to Dia profile names by matching open tab URLs & titles.
/// Returns `(profiles, context_id_to_profile_name)`.
pub fn map_contexts_to_profiles(
    targets: &[ChromeTarget],
    jxa_profiles: &[DiaJxaProfile],
    policy: &ProfilePolicy,
) -> (Vec<ProfileInfo>, HashMap<String, String>) {
    // Group page targets by browserContextId
    let mut ctx_targets: HashMap<String, Vec<&ChromeTarget>> = HashMap::new();
    for t in targets {
        if let Some(ref ctx) = t.browser_context_id {
            ctx_targets.entry(ctx.clone()).or_default().push(t);
        }
    }

    // Score every (ctx_id, profile_idx) pair by URL/title overlap
    let mut scores: Vec<(usize, String, usize)> = Vec::new();
    for (ctx_id, t_list) in &ctx_targets {
        for (p_idx, prof) in jxa_profiles.iter().enumerate() {
            let mut score = 0usize;
            for t in t_list {
                if t.url.is_empty() || t.url.starts_with("chrome://") || t.url == "about:blank" {
                    continue;
                }
                let t_base = strip_url_fragment_query(&t.url);
                let t_host = url_host(&t.url);
                for jt in &prof.tabs {
                    if !jt.url.is_empty() && jt.url == t.url {
                        score += 10;
                        break;
                    } else if !jt.url.is_empty() && strip_url_fragment_query(&jt.url) == t_base {
                        score += 5;
                        break;
                    } else if !t.title.is_empty() && !jt.title.is_empty() && jt.title == t.title {
                        score += 3;
                        break;
                    } else if !t_host.is_empty() && url_host(&jt.url) == t_host {
                        score += 1;
                    }
                }
            }
            if score > 0 {
                scores.push((score, ctx_id.clone(), p_idx));
            }
        }
    }

    // Greedy 1-to-1 assignment from highest overlap score down
    scores.sort_by(|a, b| b.0.cmp(&a.0));
    let mut ctx_to_name: HashMap<String, String> = HashMap::new();
    let mut name_to_ctx: HashMap<String, String> = HashMap::new();
    let mut used_profiles: HashSet<usize> = HashSet::new();

    for (_, ctx_id, p_idx) in scores {
        if ctx_to_name.contains_key(&ctx_id) || used_profiles.contains(&p_idx) {
            continue;
        }
        let pname = jxa_profiles[p_idx].name.clone();
        ctx_to_name.insert(ctx_id.clone(), pname.clone());
        name_to_ctx.insert(pname, ctx_id);
        used_profiles.insert(p_idx);
    }

    // If exactly one CDP context and one JXA profile (with tabs) remain unmatched, pair them by elimination.
    let unmatched_ctxs: Vec<String> = ctx_targets
        .keys()
        .filter(|c| !ctx_to_name.contains_key(*c))
        .cloned()
        .collect();
    let unmatched_profs: Vec<usize> = (0..jxa_profiles.len())
        .filter(|i| !used_profiles.contains(i) && !jxa_profiles[*i].tabs.is_empty())
        .collect();
    if unmatched_ctxs.len() == 1 && unmatched_profs.len() == 1 {
        let ctx_id = unmatched_ctxs[0].clone();
        let p_idx = unmatched_profs[0];
        let pname = jxa_profiles[p_idx].name.clone();
        ctx_to_name.insert(ctx_id.clone(), pname.clone());
        name_to_ctx.insert(pname, ctx_id);
        used_profiles.insert(p_idx);
    }

    // Build ProfileInfo list preserving Dia's profile order
    let mut profiles: Vec<ProfileInfo> = Vec::new();
    for prof in jxa_profiles {
        let ctx = name_to_ctx.get(&prof.name).cloned();
        let cdp_tab_count = ctx
            .as_ref()
            .and_then(|c| ctx_targets.get(c))
            .map(|v| v.len())
            .unwrap_or(0);
        profiles.push(ProfileInfo {
            name: prof.name.clone(),
            browser_context_id: ctx,
            tab_count: cdp_tab_count,
            active: prof.active,
            allowed: policy.is_profile_allowed(Some(&prof.name)),
        });
    }

    // Include any unmapped CDP browserContextIds so non-Dia Chromium browsers still expose contexts
    for (ctx_id, t_list) in &ctx_targets {
        if !ctx_to_name.contains_key(ctx_id) {
            let fallback_name = format!("context-{}", ctx_id.chars().take(8).collect::<String>());
            let allowed = policy.is_profile_allowed(Some(&fallback_name));
            ctx_to_name.insert(ctx_id.clone(), fallback_name.clone());
            profiles.push(ProfileInfo {
                name: fallback_name,
                browser_context_id: Some(ctx_id.clone()),
                tab_count: t_list.len(),
                active: false,
                allowed,
            });
        }
    }

    (profiles, ctx_to_name)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk_target(id: &str, url: &str, title: &str, ctx: &str) -> ChromeTarget {
        ChromeTarget {
            id: id.into(),
            title: title.into(),
            target_type: "page".into(),
            url: url.into(),
            websocket_debugger_url: None,
            browser_context_id: Some(ctx.into()),
            profile: None,
        }
    }

    #[test]
    fn policy_allowlist_is_case_insensitive_and_fail_closed() {
        let pol = ProfilePolicy::from_csv(Some("Goodu Foodu, SM1"), false);
        assert!(pol.has_restrictions());
        assert!(pol.is_profile_allowed(Some("goodu foodu")));
        assert!(pol.is_profile_allowed(Some("SM1")));
        assert!(!pol.is_profile_allowed(Some("Personal_")));
        assert!(!pol.is_profile_allowed(Some("LLC")));
        assert!(!pol.is_profile_allowed(None));
    }

    #[test]
    fn policy_denylist_blocks_listed_and_allows_new_profiles() {
        let pol = ProfilePolicy::from_lists(None, Some("Personal_, Metastreet, LLC"), false);
        assert!(pol.has_restrictions());
        assert!(!pol.is_profile_allowed(Some("personal_")));
        assert!(!pol.is_profile_allowed(Some("Metastreet")));
        assert!(!pol.is_profile_allowed(Some("LLC")));
        assert!(!pol.is_profile_allowed(None));
        assert!(!pol.is_profile_allowed(Some("context-4D24201B")));
        assert!(pol.is_profile_allowed(Some("SM1")));
        assert!(pol.is_profile_allowed(Some("Jannah")));
        assert!(pol.is_profile_allowed(Some("Goodu Foodu")));
        assert!(pol.is_profile_allowed(Some("Brand New Profile")));
    }

    #[test]
    fn policy_blocks_cookie_cdp_methods_by_default() {
        let pol = ProfilePolicy::from_csv(None, false);
        assert!(pol.check_cdp_method("Network.getAllCookies").is_err());
        assert!(pol.check_cdp_method("network.getCookies").is_err());
        assert!(pol.check_cdp_method("Storage.getCookies").is_err());
        assert!(pol.check_cdp_method("Runtime.evaluate").is_ok());

        let opt_in = ProfilePolicy::from_csv(None, true);
        assert!(opt_in.check_cdp_method("Network.getAllCookies").is_ok());
    }

    #[test]
    fn maps_cdp_contexts_to_dia_profiles_by_tab_overlap() {
        let targets = vec![
            mk_target("t1", "https://github.com/usdai-foundation/repo", "PR #1", "CTX_WORK"),
            mk_target("t2", "https://mail.google.com/mail/u/0/#inbox", "Inbox", "CTX_WORK"),
            mk_target("t3", "https://outlook.live.com/mail/0/", "LLC Mail", "CTX_LLC"),
            mk_target("t4", "https://console.cloud.google.com/welcome?project=gf", "GCP", "CTX_GF"),
        ];
        let jxa = vec![
            DiaJxaProfile {
                name: "Metastreet".into(),
                active: true,
                tabs: vec![
                    DiaJxaTab { url: "https://github.com/usdai-foundation/repo".into(), title: "PR #1".into() },
                ],
            },
            DiaJxaProfile {
                name: "LLC".into(),
                active: false,
                tabs: vec![
                    DiaJxaTab { url: "https://outlook.live.com/mail/0/".into(), title: "LLC Mail".into() },
                ],
            },
            DiaJxaProfile {
                name: "Goodu Foodu".into(),
                active: false,
                tabs: vec![
                    DiaJxaTab { url: "https://console.cloud.google.com/welcome?project=gf".into(), title: "GCP".into() },
                ],
            },
        ];
        let pol = ProfilePolicy::from_csv(Some("Goodu Foodu"), false);
        let (profiles, map) = map_contexts_to_profiles(&targets, &jxa, &pol);
        assert_eq!(map.get("CTX_WORK").map(|s| s.as_str()), Some("Metastreet"));
        assert_eq!(map.get("CTX_LLC").map(|s| s.as_str()), Some("LLC"));
        assert_eq!(map.get("CTX_GF").map(|s| s.as_str()), Some("Goodu Foodu"));

        let gf = profiles.iter().find(|p| p.name == "Goodu Foodu").unwrap();
        assert!(gf.allowed);
        assert_eq!(gf.tab_count, 1);

        let llc = profiles.iter().find(|p| p.name == "LLC").unwrap();
        assert!(!llc.allowed);
    }
}
