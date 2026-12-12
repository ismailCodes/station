//! Unified Safety Policy, PII/Secret Redactor & Anti-Poisoning Page-Validity Classifier.
//!
//! Protects real logged-in accounts (Google, Upwork, Meta, Gmail, Codementor, banking)
//! and guarantees telemetry logs & self-improvement statistics are never poisoned by
//! transient Cloudflare Turnstile, CAPTCHA, HTTP 403/429, or login walls.

use crate::contract::{OpClass, PageValidity};

/// Sensitive domains where autonomous mutations are blocked by default.
const DEFAULT_SENSITIVE_PATTERNS: &[&str] = &[
    "bank.",
    "onlinebanking",
    "paypal.com/checkout",
    "paypal.com/myaccount/transfer",
    "stripe.com/payments",
    "upwork.com/nx/payments",
    "upwork.com/ab/payments",
    "accounts.google.com/signin/v2/challenge",
    "myaccount.google.com/security",
];

/// Returns true if `url` targets a sensitive financial/security surface.
pub fn is_sensitive_domain(url: &str) -> bool {
    let low = url.trim().to_ascii_lowercase();
    if DEFAULT_SENSITIVE_PATTERNS.iter().any(|p| low.contains(p)) {
        return true;
    }
    if let Ok(extra) = std::env::var("STATION_DENY_DOMAINS") {
        for item in extra.split(',').map(str::trim).filter(|s| !s.is_empty()) {
            if low.contains(&item.to_ascii_lowercase()) {
                return true;
            }
        }
    }
    false
}

/// Enforces lease read-only mode & sensitive-domain protection at the daemon boundary.
pub fn check_write_policy(
    lease_read_only: bool,
    op_class: OpClass,
    target_url: Option<&str>,
) -> Result<(), String> {
    if op_class == OpClass::ReadOnly {
        return Ok(());
    }
    if lease_read_only {
        return Err("POLICY_DENIED: lease is read_only=true; mutating operation rejected".to_string());
    }
    if let Some(url) = target_url {
        if is_sensitive_domain(url) {
            return Err(format!(
                "POLICY_DENIED: sensitive domain '{}' blocked for autonomous mutation",
                redact_sensitive(url)
            ));
        }
    }
    Ok(())
}

/// Classifies whether a loaded page is valid for DOM scraping/recipe tuning or
/// represents a challenge/login/error page that MUST be excluded from drift tuning.
pub fn classify_page_validity(
    url: &str,
    title: &str,
    body_excerpt: &str,
    http_status: Option<u16>,
) -> PageValidity {
    let u = url.to_ascii_lowercase();
    let t = title.to_ascii_lowercase();
    let b = body_excerpt.to_ascii_lowercase();

    // 1. Challenge / CAPTCHA / Turnstile detection (highest priority: never retry, never tune!)
    let challenge_markers = [
        "just a moment...",
        "attention required! | cloudflare",
        "verify you are human",
        "cf-turnstile",
        "challenges.cloudflare.com",
        "checking if the site connection is secure",
        "g-recaptcha",
        "hcaptcha",
        "access denied - sucuri",
        "pardon our interruption",
        "unusual traffic from your computer network",
    ];
    if challenge_markers
        .iter()
        .any(|m| t.contains(m) || b.contains(m) || u.contains(m))
    {
        return PageValidity::ChallengeCaptcha;
    }

    // 2. Login / Checkpoint wall detection
    let login_url_markers = [
        "accounts.google.com/v3/signin",
        "accounts.google.com/servicelogin",
        "facebook.com/checkpoint",
        "facebook.com/login",
        "upwork.com/ab/account-security/login",
        "linkedin.com/login",
        "linkedin.com/checkpoint",
        "/signin?",
        "/login?",
    ];
    if login_url_markers.iter().any(|m| u.contains(m))
        || (t.contains("sign in") && b.contains("password") && b.len() < 1500)
        || (t.contains("log in") && b.contains("password") && b.len() < 1500)
    {
        return PageValidity::LoginWall;
    }

    // 3. Browser / HTTP error pages
    if u.starts_with("chrome-error://")
        || matches!(http_status, Some(403) | Some(429) | Some(500..=599))
        || t.contains("403 forbidden")
        || t.contains("429 too many requests")
        || t.contains("502 bad gateway")
        || t.contains("503 service unavailable")
    {
        return PageValidity::HttpError;
    }

    // 4. Empty / unhydrated shell
    let trimmed = body_excerpt.trim();
    if trimmed.len() < 40 && !u.starts_with("about:") {
        return PageValidity::EmptyLoad;
    }

    PageValidity::Valid
}

/// Extracts normalized `scheme://host[:port]` origin from a URL string.
pub fn extract_origin(url: &str) -> Option<String> {
    let trimmed = url.trim();
    let scheme_end = trimmed.find("://")?;
    let scheme = trimmed[..scheme_end].to_ascii_lowercase();
    if scheme != "http" && scheme != "https" {
        return None;
    }
    let rest = &trimmed[scheme_end + 3..];
    let authority = rest.split(&['/', '?', '#'][..]).next()?.trim();
    if authority.is_empty() {
        return None;
    }
    // Strip optional userinfo@
    let host_port = authority.rsplit('@').next()?.to_ascii_lowercase();
    Some(format!("{}://{}", scheme, host_port))
}

/// Checks if `url` matches an origin allowlist (`empty` allowlist = unrestricted).
/// Supports exact origins (`https://upwork.com`) or domain suffix entries (`upwork.com`).
pub fn is_origin_allowed(url: &str, allowed_origins: &[String]) -> bool {
    if allowed_origins.is_empty() {
        return true;
    }
    let trimmed = url.trim().to_ascii_lowercase();
    if trimmed == "about:blank" || trimmed.is_empty() {
        return true;
    }
    let Some(origin) = extract_origin(&trimmed) else {
        return false;
    };
    let host = origin
        .split("://")
        .nth(1)
        .unwrap_or("")
        .split(':')
        .next()
        .unwrap_or("");
    for raw_rule in allowed_origins {
        let rule = raw_rule.trim().to_ascii_lowercase();
        if rule.is_empty() {
            continue;
        }
        if rule.contains("://") {
            if let Some(norm_rule) = extract_origin(&rule) {
                if origin == norm_rule {
                    return true;
                }
            }
        } else if host == rule || host.ends_with(&format!(".{}", rule)) {
            return true;
        }
    }
    false
}

/// Deterministic anti-DNS-rebinding & anti-cross-origin browser fetch middleware check (`Invariant 2`).
/// Rejects non-loopback `Host` headers and any browser `Origin` or cross-site `Sec-Fetch-Site`.
pub fn validate_local_request_headers(
    host: Option<&str>,
    origin: Option<&str>,
    sec_fetch_site: Option<&str>,
) -> Result<(), String> {
    if let Some(h) = host.map(str::trim).filter(|s| !s.is_empty()) {
        let h_low = h.to_ascii_lowercase();
        let host_only = if h_low.starts_with('[') {
            h_low.split(']').next().unwrap_or("").trim_start_matches('[')
        } else {
            h_low.split(':').next().unwrap_or("")
        };
        if !matches!(host_only, "127.0.0.1" | "localhost" | "::1") {
            return Err(format!(
                "FORBIDDEN_HOST: rejected non-loopback Host header '{}' (DNS rebinding defense)",
                h
            ));
        }
    }
    if let Some(orig) = origin.map(str::trim).filter(|s| !s.is_empty()) {
        return Err(format!(
            "FORBIDDEN_ORIGIN: browser cross-origin request rejected ('{}')",
            orig
        ));
    }
    if let Some(sfs) = sec_fetch_site.map(str::trim).filter(|s| !s.is_empty()) {
        let sfs_low = sfs.to_ascii_lowercase();
        if sfs_low != "none" {
            return Err(format!(
                "FORBIDDEN_FETCH_SITE: rejected Sec-Fetch-Site='{}'",
                sfs
            ));
        }
    }
    Ok(())
}

/// Checks if an action/label/URL combination represents an irreversible human-gated operation.
pub fn check_hitl_irreversible(
    action: &str,
    target_label: Option<&str>,
    url: Option<&str>,
) -> Option<String> {
    let act = action.to_ascii_lowercase();
    if !matches!(act.as_str(), "click" | "press" | "submit") {
        return None;
    }
    if let Some(u) = url {
        if is_sensitive_domain(u) {
            return Some(format!("APPROVAL_REQUIRED: irreversible '{}' on sensitive domain", act));
        }
    }
    if let Some(lbl) = target_label {
        let l = lbl.to_ascii_lowercase();
        let high_risk = [
            "pay now", "confirm payment", "wire transfer", "delete account",
            "permanently delete", "place order", "complete purchase",
        ];
        if high_risk.iter().any(|k| l.contains(k)) {
            return Some(format!("APPROVAL_REQUIRED: high-risk irreversible button '{}'", lbl));
        }
    }
    None
}

/// Minimal zero-dependency FIPS 180-4 SHA-256 hex digest for hash-chained audit logs.
pub fn sha256_hex(data: &[u8]) -> String {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
        0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
        0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
        0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
        0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
        0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
        0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
    ];
    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a,
        0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19,
    ];
    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut msg = data.to_vec();
    msg.push(0x80);
    while (msg.len() % 64) != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_be_bytes());

    for chunk in msg.chunks_exact(64) {
        let mut w = [0u32; 64];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([chunk[4 * i], chunk[4 * i + 1], chunk[4 * i + 2], chunk[4 * i + 3]]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16].wrapping_add(s0).wrapping_add(w[i - 7]).wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let t1 = hh.wrapping_add(s1).wrapping_add(ch).wrapping_add(K[i]).wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let t2 = s0.wrapping_add(maj);
            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(t1);
            d = c;
            c = b;
            b = a;
            a = t1.wrapping_add(t2);
        }
        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
        h[5] = h[5].wrapping_add(f);
        h[6] = h[6].wrapping_add(g);
        h[7] = h[7].wrapping_add(hh);
    }
    h.iter().map(|v| format!("{:08x}", v)).collect()
}

/// Appends a tamper-evident SHA-256 hash-chained audit record to `audit.jsonl`.
pub fn append_audit_event(
    path: &std::path::Path,
    event: &str,
    actor: &str,
    detail: &str,
) -> std::io::Result<String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let prev_hash = std::fs::read_to_string(path)
        .ok()
        .and_then(|txt| {
            txt.lines()
                .rev()
                .find(|l| !l.trim().is_empty())
                .and_then(|l| serde_json::from_str::<serde_json::Value>(l).ok())
                .and_then(|v| v.get("hash").and_then(|h| h.as_str()).map(String::from))
        })
        .unwrap_or_else(|| "0".repeat(64));
    let ts_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    let clean_detail = redact_sensitive(detail);
    let payload = format!("{}|{}|{}|{}|{}", prev_hash, ts_ms, event, actor, clean_detail);
    let hash = sha256_hex(payload.as_bytes());
    let line = serde_json::json!({
        "ts_ms": ts_ms,
        "event": event,
        "actor": actor,
        "detail": clean_detail,
        "prev_hash": prev_hash,
        "hash": hash,
    });
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)?;
    use std::io::Write;
    writeln!(file, "{}", line)?;
    Ok(hash)
}

/// Verifies every hash link in an `audit.jsonl` file (`Ok(count)` if intact, `Err` if tampered).
#[allow(dead_code)]
pub fn verify_audit_chain(path: &std::path::Path) -> Result<usize, String> {
    let txt = std::fs::read_to_string(path).map_err(|e| e.to_string())?;
    let mut expected_prev = "0".repeat(64);
    let mut count = 0usize;
    for (idx, line) in txt.lines().enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        let v: serde_json::Value = serde_json::from_str(line)
            .map_err(|e| format!("Line {}: invalid JSON: {}", idx + 1, e))?;
        let prev = v.get("prev_hash").and_then(|s| s.as_str()).unwrap_or("");
        if prev != expected_prev {
            return Err(format!("Line {}: broken prev_hash chain", idx + 1));
        }
        let ts_ms = v.get("ts_ms").and_then(|x| x.as_u64()).unwrap_or(0);
        let event = v.get("event").and_then(|s| s.as_str()).unwrap_or("");
        let actor = v.get("actor").and_then(|s| s.as_str()).unwrap_or("");
        let detail = v.get("detail").and_then(|s| s.as_str()).unwrap_or("");
        let hash = v.get("hash").and_then(|s| s.as_str()).unwrap_or("");
        let computed = sha256_hex(format!("{}|{}|{}|{}|{}", prev, ts_ms, event, actor, detail).as_bytes());
        if computed != hash {
            return Err(format!("Line {}: hash mismatch (tampered)", idx + 1));
        }
        expected_prev = hash.to_string();
        count += 1;
    }
    Ok(count)
}

/// Scrubs cookies, auth tokens, API keys, and sensitive headers before writing any log or DB row.
pub fn redact_sensitive(input: &str) -> String {
    let mut out = input.to_string();

    // Order matters: redact specific multi-token schemes & raw prefixes BEFORE generic header names!
    let secret_keys = [
        "__Secure-1PSIDTS",
        "__Secure-1PSIDCC",
        "__Secure-1PSID",
        "__Secure-3PSID",
        "SAPISID",
        "Bearer ",
        "bearer ",
        "Basic ",
        "basic ",
        "X-Station-Token",
        "x-station-token",
        "Authorization",
        "authorization",
        "eyJ",
        "AIza",
        "sk-",
    ];

    for key in secret_keys {
        out = redact_after_marker(&out, key);
    }

    out
}

fn redact_after_marker(text: &str, marker: &str) -> String {
    if !text.contains(marker) {
        return text.to_string();
    }
    let mut result = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(idx) = rest.find(marker) {
        result.push_str(&rest[..idx]);
        let after_start = idx + marker.len();
        let after = &rest[after_start..];

        if marker == "AIza" || marker == "sk-" || marker == "eyJ" {
            result.push_str("[REDACTED_KEY]");
            let end = after
                .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == '-' || c == '.'))
                .unwrap_or(after.len());
            rest = &after[end..];
            continue;
        }

        result.push_str(marker);
        // Optional separator (= or : with optional whitespace/quote)
        let mut sep_len = 0;
        for ch in after.chars() {
            if ch == '=' || ch == ':' || ch == ' ' || ch == '"' || ch == '\'' {
                sep_len += ch.len_utf8();
            } else {
                break;
            }
        }
        result.push_str(&after[..sep_len]);
        let val_slice = &after[sep_len..];
        let val_end = val_slice
            .find(|c: char| {
                c.is_whitespace() || matches!(c, ';' | '"' | '\'' | ',' | '}' | ']' | '&' | '\n' | '\r')
            })
            .unwrap_or(val_slice.len());
        if val_end > 0 {
            result.push_str("[REDACTED]");
        }
        rest = &val_slice[val_end..];
    }
    result.push_str(rest);
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redacts_cookies_tokens_and_keys() {
        let raw = "Cookie: __Secure-1PSID=g.a000secret123; __Secure-1PSIDTS=sidts-xyz999; X-Station-Token: deadbeefcafebabe0123456789abcdef; Authorization: Bearer eyJhbGciOiJIUzI1NiJ9.payload.sig; key=AIzaSyTestKey123456";
        let clean = redact_sensitive(raw);
        assert!(!clean.contains("g.a000secret123"));
        assert!(!clean.contains("sidts-xyz999"));
        assert!(!clean.contains("deadbeefcafebabe"));
        assert!(!clean.contains("eyJhbGciOiJIUzI1NiJ9"));
        assert!(!clean.contains("AIzaSyTestKey123456"));
        assert!(clean.contains("[REDACTED]"));
        assert!(clean.contains("[REDACTED_KEY]"));
    }

    #[test]
    fn classifies_challenge_login_error_and_valid_pages() {
        assert_eq!(
            classify_page_validity("https://www.upwork.com/nx/find-work/", "Just a moment...", "Verify you are human cf-turnstile", Some(403)),
            PageValidity::ChallengeCaptcha
        );
        assert_eq!(
            classify_page_validity("https://www.upwork.com/ab/account-security/login", "Log In - Upwork", "Username and password required", Some(200)),
            PageValidity::LoginWall
        );
        assert_eq!(
            classify_page_validity("chrome-error://chromewebdata/", "This site can't be reached", "ERR_CONNECTION_REFUSED", None),
            PageValidity::HttpError
        );
        assert_eq!(
            classify_page_validity("https://www.upwork.com/nx/find-work/", "Upwork Jobs", "Loading...", Some(200)),
            PageValidity::EmptyLoad
        );
        assert_eq!(
            classify_page_validity("https://www.upwork.com/nx/find-work/", "Best Matches - Upwork", "Senior Rust Distributed Systems Engineer $120/hr posted 3 minutes ago — Build reliable CDP infrastructure.", Some(200)),
            PageValidity::Valid
        );
    }

    #[test]
    fn enforces_readonly_and_sensitive_domain_policy() {
        assert!(check_write_policy(true, OpClass::ReadOnly, Some("https://bank.example.com")).is_ok());
        assert!(check_write_policy(false, OpClass::Mutating, Some("https://bank.example.com/transfer")).is_err());
        assert!(check_write_policy(true, OpClass::Mutating, Some("https://upwork.com")).is_err());
        assert!(check_write_policy(false, OpClass::Mutating, Some("https://www.upwork.com/nx/payments/withdraw")).is_err());
        assert!(check_write_policy(false, OpClass::Mutating, Some("https://www.upwork.com/nx/find-work")).is_ok());
    }

    #[test]
    fn blocks_dns_rebinding_and_cross_origin_headers() {
        assert!(validate_local_request_headers(Some("127.0.0.1:19826"), None, None).is_ok());
        assert!(validate_local_request_headers(Some("localhost:19826"), None, Some("none")).is_ok());
        assert!(validate_local_request_headers(Some("evil.attacker.com:19826"), None, None).is_err());
        assert!(validate_local_request_headers(Some("127.0.0.1:19826"), Some("https://evil.com"), None).is_err());
        assert!(validate_local_request_headers(Some("127.0.0.1:19826"), None, Some("cross-site")).is_err());
    }

    #[test]
    fn origin_allowlist_and_hitl_irreversible_checks() {
        let allow = vec!["upwork.com".to_string(), "https://mail.google.com".to_string()];
        assert!(is_origin_allowed("https://www.upwork.com/nx/find-work", &allow));
        assert!(is_origin_allowed("https://mail.google.com/mail/u/0/", &allow));
        assert!(!is_origin_allowed("https://evil-upwork.com/phish", &allow));
        assert!(!is_origin_allowed("http://mail.google.com/downgrade", &allow));
        assert!(check_hitl_irreversible("click", Some("Pay Now"), Some("https://example.com")).is_some());
        assert!(check_hitl_irreversible("click", Some("Next Page"), Some("https://upwork.com/nx/find-work")).is_none());
    }

    #[test]
    fn sha256_fips_vector_and_hash_chained_audit_detects_tampering() {
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        let tmp = std::env::temp_dir().join(format!("station_audit_test_{}.jsonl", std::process::id()));
        let _ = std::fs::remove_file(&tmp);
        append_audit_event(&tmp, "lease_taint_reset", "human", "target=t1").unwrap();
        append_audit_event(&tmp, "hitl_approve", "human", "op=publish").unwrap();
        assert_eq!(verify_audit_chain(&tmp).unwrap(), 2);

        // Tamper with line 1 -> chain verification MUST fail!
        let tampered = std::fs::read_to_string(&tmp).unwrap().replace("target=t1", "target=t9");
        std::fs::write(&tmp, tampered).unwrap();
        assert!(verify_audit_chain(&tmp).is_err());
        let _ = std::fs::remove_file(&tmp);
    }
}
