//! Station Mesh — Distributed PC <-> Phone Fleet Router & Fail-Closed Persona Launcher.
//!
//! - Parses `node_id:persona:tab_id` addressing so any Mac AI agent / MCP tool can transparently
//!   drive Android phone nodes or remote Windows PCs over Tailscale.
//! - Enforces `Invariant 4` (RFC 1928 SOCKS5 egress verification + `--host-resolver-rules` DNS
//!   leak prevention) before spawning a phone-synced persona on PC.

use std::collections::HashMap;
use std::io::Write;
use std::net::{Ipv4Addr, Ipv6Addr};
#[cfg(unix)]
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::RwLock;

use crate::browser::BrowserManager;
use crate::telemetry::default_station_home;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MeshNode {
    pub node_id: String,
    /// Base HTTP(S) URL of the node (e.g. `http://100.64.0.1:19840`, `https://your-node.tailnet.ts.net/phone-station`, or `http://127.0.0.1:19827`).
    pub base_url: String,
    /// `"android"` | `"pc_mac"` | `"pc_windows"` | `"pc_linux"`
    #[serde(default = "default_device_type")]
    pub device_type: String,
    #[serde(default)]
    pub persona: Option<String>,
    /// Optional local Tailscale-forwarded `microsocks` 4G SOCKS5 port for egress-locked PC persona launches.
    #[serde(default)]
    pub socks5_port: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token: Option<String>,
    #[serde(default)]
    pub updated_at_ms: u64,
}

fn is_allowed_mesh_ipv4(ip: Ipv4Addr) -> bool {
    if ip.is_loopback() || ip.is_private() {
        return true;
    }
    let octets = ip.octets();
    // Tailscale CGNAT 100.64.0.0/10
    octets[0] == 100 && (64..=127).contains(&octets[1])
}

fn is_allowed_mesh_host(host: &str) -> bool {
    let lower = host.trim().to_ascii_lowercase();
    if lower.is_empty() {
        return false;
    }
    if lower == "localhost" {
        return true;
    }
    if let Ok(ip4) = lower.parse::<Ipv4Addr>() {
        return is_allowed_mesh_ipv4(ip4);
    }
    if let Ok(ip6) = lower.parse::<Ipv6Addr>() {
        return ip6.is_loopback();
    }
    if let Some(prefix) = lower.strip_suffix(".ts.net") {
        return !prefix.is_empty()
            && !prefix.starts_with('.')
            && !prefix.ends_with('.')
            && !prefix.contains("..")
            && prefix
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'.');
    }
    false
}

/// Validates and normalizes a `/mesh/register` node `base_url`.
/// Allows ONLY `http://` or `https://` targeting loopback, `localhost`, Tailscale CGNAT (`100.64.0.0/10`),
/// `*.ts.net`, or RFC1918 private LAN addresses.
pub fn validate_mesh_base_url(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("base_url cannot be empty".to_string());
    }
    if trimmed.bytes().any(|b| b.is_ascii_control() || b.is_ascii_whitespace()) {
        return Err("base_url must not contain whitespace or control characters".to_string());
    }
    let Some(scheme_idx) = trimmed.find("://") else {
        return Err("base_url must include http:// or https:// scheme".to_string());
    };
    let scheme = trimmed[..scheme_idx].to_ascii_lowercase();
    if scheme != "http" && scheme != "https" {
        return Err(format!("Unsupported base_url scheme '{}': only http and https are allowed", scheme));
    }
    let rest = &trimmed[scheme_idx + 3..];
    if rest.is_empty() || rest.contains('?') || rest.contains('#') {
        return Err("base_url must not contain query parameters or fragments".to_string());
    }
    let (authority, path) = match rest.find('/') {
        Some(idx) => (&rest[..idx], &rest[idx..]),
        None => (rest, ""),
    };
    if authority.is_empty() || authority.contains('@') {
        return Err("base_url authority is invalid or contains credentials".to_string());
    }

    let host = if authority.starts_with('[') {
        let Some(end_bracket) = authority.find(']') else {
            return Err("Malformed IPv6 host in base_url".to_string());
        };
        let ip_part = &authority[1..end_bracket];
        let after = &authority[end_bracket + 1..];
        if !after.is_empty() {
            let Some(port_str) = after.strip_prefix(':') else {
                return Err("Invalid port suffix after IPv6 host".to_string());
            };
            let port: u16 = port_str.parse().map_err(|_| "Invalid port in base_url".to_string())?;
            if port == 0 {
                return Err("Port in base_url must be > 0".to_string());
            }
        }
        ip_part
    } else if let Some((h, port_str)) = authority.rsplit_once(':') {
        if h.contains(':') {
            return Err("Malformed host/port in base_url".to_string());
        }
        let port: u16 = port_str.parse().map_err(|_| "Invalid port in base_url".to_string())?;
        if port == 0 {
            return Err("Port in base_url must be > 0".to_string());
        }
        h
    } else {
        authority
    };

    if !is_allowed_mesh_host(host) {
        return Err(format!(
            "Disallowed mesh host '{}': only localhost, loopback, Tailscale (100.64.0.0/10, *.ts.net), or RFC1918 LAN targets are permitted",
            host
        ));
    }

    let clean_path = path.trim_end_matches('/');
    Ok(format!("{}://{}{}", scheme, authority, clean_path))
}

fn default_device_type() -> String {
    "android".to_string()
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Parses `"node_id"`, `"node_id:persona"`, or `"node_id:persona:tab_id"` into structured parts.
pub fn parse_mesh_target(raw: &str) -> (String, Option<String>, Option<String>) {
    let mut parts = raw.trim().splitn(3, ':');
    let node_id = parts.next().unwrap_or("").trim().to_string();
    let persona = parts.next().map(str::trim).filter(|s| !s.is_empty()).map(String::from);
    let tab_id = parts.next().map(str::trim).filter(|s| !s.is_empty()).map(String::from);
    (node_id, persona, tab_id)
}

/// Verifies a local SOCKS5 proxy (e.g. 4G `microsocks` on `:10808`) completes an RFC 1928 handshake
/// (`0x05 0x01 0x00` -> `0x05 <method!=0xFF>`) before booting a persona browser (`Invariant 4`).
pub async fn verify_socks5_port(host: &str, port: u16, timeout_ms: u64) -> Result<(), String> {
    let addr = format!("{}:{}", host, port);
    let mut stream = tokio::time::timeout(Duration::from_millis(timeout_ms), TcpStream::connect(&addr))
        .await
        .map_err(|_| format!("EGRESS_LOCK_FAILED: SOCKS5 {} timed out after {}ms", addr, timeout_ms))?
        .map_err(|e| format!("EGRESS_LOCK_FAILED: SOCKS5 {} unreachable ({})", addr, e))?;

    stream
        .write_all(&[0x05, 0x01, 0x00])
        .await
        .map_err(|e| format!("EGRESS_LOCK_FAILED: SOCKS5 write failed ({})", e))?;

    let mut reply = [0u8; 2];
    tokio::time::timeout(Duration::from_millis(timeout_ms), stream.read_exact(&mut reply))
        .await
        .map_err(|_| format!("EGRESS_LOCK_FAILED: SOCKS5 {} greeting reply timed out", addr))?
        .map_err(|e| format!("EGRESS_LOCK_FAILED: SOCKS5 read failed ({})", e))?;

    if reply[0] == 0x05 && reply[1] != 0xFF {
        Ok(())
    } else {
        Err(format!(
            "EGRESS_LOCK_FAILED: invalid SOCKS5 reply [{:#x}, {:#x}] from {}",
            reply[0], reply[1], addr
        ))
    }
}

#[derive(Clone)]
pub struct MeshRegistry {
    nodes: Arc<RwLock<HashMap<String, MeshNode>>>,
    store_path: PathBuf,
    http: reqwest::Client,
}

impl MeshRegistry {
    pub fn load_default() -> Self {
        Self::load_from_path(default_station_home().join("mesh_nodes.json"))
    }

    pub fn load_from_path(store_path: PathBuf) -> Self {
        let mut initial: HashMap<String, MeshNode> = std::fs::read_to_string(&store_path)
            .ok()
            .and_then(|txt| serde_json::from_str::<Vec<MeshNode>>(&txt).ok())
            .map(|list| list.into_iter().map(|n| (n.node_id.clone(), n)).collect())
            .unwrap_or_default();

        if initial.is_empty() {
            if let Some(phone1_url) = std::env::var("STATION_PHONE_URL")
                .ok()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .and_then(|u| validate_mesh_base_url(&u).ok())
            {
                let node_id = std::env::var("STATION_PHONE_ID")
                    .ok()
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or_else(|| "phone-1".to_string());
                let persona = std::env::var("STATION_PHONE_PERSONA")
                    .ok()
                    .filter(|s| !s.trim().is_empty());
                let socks5_port = std::env::var("STATION_PHONE_SOCKS5_PORT")
                    .ok()
                    .and_then(|s| s.trim().parse::<u16>().ok());
                initial.insert(
                    node_id.clone(),
                    MeshNode {
                        node_id,
                        base_url: phone1_url,
                        device_type: "android".to_string(),
                        persona,
                        socks5_port,
                        token: None,
                        updated_at_ms: now_ms(),
                    },
                );
            }
            if let Some(phone2_url) = std::env::var("STATION_PHONE2_URL")
                .ok()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .and_then(|u| validate_mesh_base_url(&u).ok())
            {
                let node_id = std::env::var("STATION_PHONE2_ID")
                    .ok()
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or_else(|| "phone-2".to_string());
                let persona = std::env::var("STATION_PHONE2_PERSONA")
                    .ok()
                    .filter(|s| !s.trim().is_empty());
                initial.insert(
                    node_id.clone(),
                    MeshNode {
                        node_id,
                        base_url: phone2_url,
                        device_type: "android".to_string(),
                        persona,
                        socks5_port: None,
                        token: None,
                        updated_at_ms: now_ms(),
                    },
                );
            }
        }

        let ts_proxy_url = std::env::var("STATION_TAILSCALE_PROXY")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .or_else(|| {
                if std::net::TcpStream::connect_timeout(
                    &std::net::SocketAddr::from(([127, 0, 0, 1], 1055)),
                    Duration::from_millis(120),
                )
                .is_ok()
                {
                    Some("http://127.0.0.1:1055".to_string())
                } else {
                    None
                }
            });

        let mut http_builder = reqwest::Client::builder().timeout(Duration::from_millis(4000));
        if let Some(proxy_str) = ts_proxy_url {
            if let Ok(proxy_parsed) = reqwest::Url::parse(&proxy_str) {
                http_builder = http_builder.proxy(reqwest::Proxy::custom(move |url| {
                    let host = url.host_str().unwrap_or("").to_ascii_lowercase();
                    let is_ts = host.ends_with(".ts.net")
                        || host
                            .parse::<std::net::Ipv4Addr>()
                            .map(|ip| {
                                let o = ip.octets();
                                o[0] == 100 && (o[1] & 0b1100_0000) == 64
                            })
                            .unwrap_or(false);
                    if is_ts {
                        Some(proxy_parsed.clone())
                    } else {
                        None
                    }
                }));
            }
        }
        let http = http_builder
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());

        Self {
            nodes: Arc::new(RwLock::new(initial)),
            store_path,
            http,
        }
    }

    fn write_store(&self, snapshot: &[MeshNode]) -> Result<(), String> {
        if let Some(parent) = self.store_path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        let txt = serde_json::to_string_pretty(snapshot).map_err(|e| e.to_string())?;
        let tmp_path = self.store_path.with_extension("json.tmp");
        #[cfg(unix)]
        {
            let mut f = std::fs::OpenOptions::new()
                .create(true)
                .write(true)
                .truncate(true)
                .mode(0o600)
                .open(&tmp_path)
                .map_err(|e| e.to_string())?;
            f.write_all(txt.as_bytes()).map_err(|e| e.to_string())?;
            f.sync_all().map_err(|e| e.to_string())?;
            std::fs::set_permissions(&tmp_path, std::fs::Permissions::from_mode(0o600))
                .map_err(|e| e.to_string())?;
            std::fs::rename(&tmp_path, &self.store_path).map_err(|e| e.to_string())?;
            std::fs::set_permissions(&self.store_path, std::fs::Permissions::from_mode(0o600))
                .map_err(|e| e.to_string())?;
        }
        #[cfg(not(unix))]
        {
            std::fs::write(&tmp_path, txt.as_bytes()).map_err(|e| e.to_string())?;
            std::fs::rename(&tmp_path, &self.store_path).map_err(|e| e.to_string())?;
        }
        Ok(())
    }

    pub async fn register(&self, mut node: MeshNode) -> Result<MeshNode, String> {
        node.node_id = node.node_id.trim().to_string();
        if node.node_id.is_empty() {
            return Err("node_id cannot be empty".to_string());
        }
        node.base_url = validate_mesh_base_url(&node.base_url)?;
        node.updated_at_ms = now_ms();
        let snapshot: Vec<MeshNode> = {
            let mut map = self.nodes.write().await;
            map.insert(node.node_id.clone(), node.clone());
            map.values().cloned().collect()
        };
        self.write_store(&snapshot)?;
        Ok(node)
    }

    pub async fn list_with_vitals(&self) -> Vec<Value> {
        let nodes: Vec<MeshNode> = self.nodes.read().await.values().cloned().collect();
        let mut futs = Vec::with_capacity(nodes.len());
        for node in nodes {
            let client = self.http.clone();
            futs.push(async move {
                let base = node.base_url.trim_end_matches('/');
                let candidates = [
                    ("/ping", format!("{}/ping", base)),
                    ("/api/v1/health", format!("{}/api/v1/health", base)),
                    ("/health", format!("{}/health", base)),
                ];
                let t0 = std::time::Instant::now();
                let mut last_status: Option<u16> = None;
                let mut last_err: Option<String> = None;

                for (idx, (probe_path, probe_url)) in candidates.iter().enumerate() {
                    let mut req = client.get(probe_url);
                    if let Some(ref tok) = node.token {
                        req = req.header("X-Station-Token", tok);
                    }
                    match req.send().await {
                        Ok(resp) if resp.status().is_success() => {
                            let lat_ms = (t0.elapsed().as_secs_f64() * 1000.0 * 10.0).round() / 10.0;
                            let body = resp.json::<Value>().await.unwrap_or_else(|_| json!({}));
                            return json!({
                                "node_id": node.node_id,
                                "base_url": node.base_url,
                                "device_type": node.device_type,
                                "persona": node.persona,
                                "socks5_port": node.socks5_port,
                                "online": true,
                                "probe_path": probe_path,
                                "latency_ms": lat_ms,
                                "vitals": body,
                            });
                        }
                        Ok(resp) => {
                            let code = resp.status().as_u16();
                            last_status = Some(code);
                            if (code == 404 || code == 405 || code == 501) && idx + 1 < candidates.len() {
                                continue;
                            }
                            break;
                        }
                        Err(e) => {
                            last_err = Some(e.to_string());
                            break;
                        }
                    }
                }

                if let Some(code) = last_status {
                    json!({
                        "node_id": node.node_id,
                        "base_url": node.base_url,
                        "device_type": node.device_type,
                        "persona": node.persona,
                        "socks5_port": node.socks5_port,
                        "online": false,
                        "http_status": code,
                    })
                } else {
                    json!({
                        "node_id": node.node_id,
                        "base_url": node.base_url,
                        "device_type": node.device_type,
                        "persona": node.persona,
                        "socks5_port": node.socks5_port,
                        "online": false,
                        "error": last_err.unwrap_or_else(|| "probe failed".to_string()),
                    })
                }
            });
        }
        futures_util::future::join_all(futs).await
    }

    /// Routes an SPv3 request to a remote mesh peer (`target = "node_id[:persona[:tab_id]]"`).
    pub async fn route(
        &self,
        target: &str,
        method: &str,
        path: &str,
        mut body: Option<Value>,
    ) -> Result<Value, (u16, String)> {
        let (node_id, persona, tab_id) = parse_mesh_target(target);
        let node = self
            .nodes
            .read()
            .await
            .get(&node_id)
            .cloned()
            .ok_or_else(|| (404, format!("Unknown mesh node '{}'", node_id)))?;

        if let Some(ref tid) = tab_id {
            if let Some(Value::Object(ref mut obj)) = body {
                obj.entry("target_id".to_string()).or_insert_with(|| json!(tid));
            }
        }
        if let Some(ref p) = persona {
            if let Some(Value::Object(ref mut obj)) = body {
                obj.entry("persona_id".to_string()).or_insert_with(|| json!(p));
            }
        }

        let clean_path = if path.starts_with('/') {
            path.to_string()
        } else {
            format!("/{}", path)
        };
        let url = format!("{}{}", node.base_url.trim_end_matches('/'), clean_path);
        let m = method.trim().to_ascii_uppercase();
        let mut req = match m.as_str() {
            "GET" => self.http.get(&url),
            "POST" => self.http.post(&url),
            "DELETE" => self.http.delete(&url),
            _ => return Err((400, format!("Unsupported mesh route method '{}'", method))),
        };
        req = req.header("X-Station-Device-Id", &node_id);
        if let Some(ref tok) = node.token {
            req = req.header("X-Station-Token", tok);
        }
        if let Some(b) = body {
            req = req.json(&b);
        }
        let resp = req
            .timeout(Duration::from_secs(15))
            .send()
            .await
            .map_err(|e| (502, format!("Mesh route to '{}' failed: {}", node_id, e)))?;
        let status = resp.status().as_u16();
        let parsed = resp
            .json::<Value>()
            .await
            .unwrap_or_else(|_| json!({"ok": status < 400}));
        if status >= 400 {
            return Err((status, parsed.to_string()));
        }
        Ok(json!({
            "ok": true,
            "mesh_node": node_id,
            "persona": persona,
            "tab_id": tab_id,
            "response": parsed,
        }))
    }
}

/// Launches an isolated per-persona Chrome instance (`~/.station/profiles/<persona>`) compliant with
/// Chrome 136+ default-profile CDP locks and optional fail-closed 4G SOCKS5 egress pinning (`Invariant 4`).
pub async fn launch_persona_browser(
    persona: &str,
    cdp_port: u16,
    url: &str,
    socks5_port: Option<u16>,
) -> Result<Value, String> {
    let clean_persona: String = persona
        .trim()
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
        .collect();
    if clean_persona.is_empty() {
        return Err("Invalid persona name (alphanumeric, '-', '_' only)".to_string());
    }
    if let Some(sp) = socks5_port {
        verify_socks5_port("127.0.0.1", sp, 2000).await?;
    }

    let chrome_bin = BrowserManager::find_chrome_binary()?;
    let profile_dir = default_station_home().join("profiles").join(&clean_persona);
    std::fs::create_dir_all(&profile_dir).map_err(|e| e.to_string())?;

    let mut cmd = std::process::Command::new(&chrome_bin);
    cmd.arg(format!("--remote-debugging-port={}", cdp_port))
        .arg(format!("--user-data-dir={}", profile_dir.display()))
        .arg("--no-first-run")
        .arg("--no-default-browser-check")
        .arg("--process-per-site");

    if let Some(sp) = socks5_port {
        cmd.arg(format!("--proxy-server=socks5://127.0.0.1:{}", sp))
            .arg("--host-resolver-rules=MAP * ~NOTFOUND , EXCLUDE 127.0.0.1")
            // S-03: Block non-proxied WebRTC UDP STUN leaks + align locale/timezone to US 4G egress!
            .arg("--force-webrtc-ip-handling-policy=disable_non_proxied_udp")
            .arg("--lang=en-US")
            .env("TZ", std::env::var("STATION_PROXY_TZ").unwrap_or_else(|_| "America/New_York".to_string()));
    }
    if !url.trim().is_empty() {
        cmd.arg(url.trim());
    }

    let child = cmd
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map_err(|e| format!("Failed to spawn persona Chrome '{}': {}", clean_persona, e))?;

    Ok(json!({
        "ok": true,
        "persona": clean_persona,
        "pid": child.id(),
        "cdp_port": cdp_port,
        "profile_dir": profile_dir.display().to_string(),
        "socks5_egress_locked": socks5_port.is_some(),
        "socks5_port": socks5_port,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::TcpListener;

    #[test]
    fn parse_mesh_target_handles_all_forms() {
        assert_eq!(parse_mesh_target("phone-1"), ("phone-1".into(), None, None));
        assert_eq!(parse_mesh_target("phone-1:work"), ("phone-1".into(), Some("work".into()), None));
        assert_eq!(
            parse_mesh_target("phone-1:work:tab-2"),
            ("phone-1".into(), Some("work".into()), Some("tab-2".into()))
        );
    }

    #[tokio::test]
    async fn socks5_egress_lock_passes_rfc1928_and_fails_closed_when_dead() {
        assert!(verify_socks5_port("127.0.0.1", 1, 300).await.is_err());

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            if let Ok((mut sock, _)) = listener.accept().await {
                let mut buf = [0u8; 3];
                if sock.read_exact(&mut buf).await.is_ok() && buf[0] == 0x05 {
                    let _ = sock.write_all(&[0x05, 0x00]).await;
                }
            }
        });
        assert!(verify_socks5_port("127.0.0.1", port, 1000).await.is_ok());
    }

    #[test]
    fn mesh_url_validation_allows_tailscale_loopback_lan_and_blocks_ssrf() {
        assert_eq!(
            validate_mesh_base_url("http://127.0.0.1:19827/").unwrap(),
            "http://127.0.0.1:19827"
        );
        assert!(validate_mesh_base_url("http://localhost:19840").is_ok());
        assert!(validate_mesh_base_url("http://100.64.0.1:19840").is_ok());
        assert!(validate_mesh_base_url("http://100.64.0.2:19829").is_ok());
        assert!(validate_mesh_base_url("https://your-node.tailnet.ts.net/phone-station").is_ok());
        assert!(validate_mesh_base_url("http://192.168.1.44:19840").is_ok());
        assert!(validate_mesh_base_url("http://10.0.0.12:19840").is_ok());
        assert!(validate_mesh_base_url("http://172.16.4.8:19840").is_ok());

        assert!(validate_mesh_base_url("file:///etc/passwd").is_err());
        assert!(validate_mesh_base_url("ftp://127.0.0.1:21").is_err());
        assert!(validate_mesh_base_url("http://169.254.169.254/latest/meta-data").is_err());
        assert!(validate_mesh_base_url("https://evil.example.com/hook").is_err());
        assert!(validate_mesh_base_url("http://100.128.0.1:19840").is_err());
        assert!(validate_mesh_base_url("http://127.0.0.1@evil.com:19840").is_err());
        assert!(validate_mesh_base_url("http://100.64.0.1:notaport").is_err());
        assert!(validate_mesh_base_url("not-a-url").is_err());
    }

    #[tokio::test]
    async fn mesh_token_persists_with_0600_and_loads_legacy_without_token() {
        let dir = std::env::temp_dir().join(format!("station-mesh-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let store = dir.join("mesh_nodes.json");

        // Legacy file without `token` field deserializes cleanly
        std::fs::write(
            &store,
            r#"[{"node_id":"legacy","base_url":"http://127.0.0.1:19827","device_type":"android"}]"#,
        )
        .unwrap();
        let reg = MeshRegistry::load_from_path(store.clone());
        assert_eq!(reg.nodes.read().await.get("legacy").unwrap().token, None);

        // Registering with a token persists it and sets 0600 permissions on Unix
        let saved = reg
            .register(MeshNode {
                node_id: "phone-1".into(),
                base_url: "http://100.64.0.1:19840".into(),
                device_type: "android".into(),
                persona: Some("work".into()),
                socks5_port: Some(10808),
                token: Some("secret-tok-123".into()),
                updated_at_ms: 0,
            })
            .await
            .unwrap();
        assert_eq!(saved.token.as_deref(), Some("secret-tok-123"));

        #[cfg(unix)]
        {
            let mode = std::fs::metadata(&store).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }

        let reloaded = MeshRegistry::load_from_path(store.clone());
        assert_eq!(
            reloaded.nodes.read().await.get("phone-1").unwrap().token.as_deref(),
            Some("secret-tok-123")
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn mesh_list_falls_back_from_404_ping_to_api_v1_health() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            for _ in 0..2 {
                if let Ok((mut sock, _)) = listener.accept().await {
                    let mut buf = [0u8; 1024];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    if req.starts_with("GET /ping ") {
                        let _ = sock
                            .write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 9\r\nConnection: close\r\n\r\nnot found")
                            .await;
                    } else if req.starts_with("GET /api/v1/health ") {
                        let body = r#"{"ok":true,"node":"phone-1"}"#;
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            body.len(),
                            body
                        );
                        let _ = sock.write_all(resp.as_bytes()).await;
                    }
                }
            }
        });

        let dir = std::env::temp_dir().join(format!("station-mesh-probe-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let reg = MeshRegistry::load_from_path(dir.join("mesh_nodes.json"));
        {
            let mut map = reg.nodes.write().await;
            map.clear();
            map.insert(
                "phone-1".into(),
                MeshNode {
                    node_id: "phone-1".into(),
                    base_url: format!("http://127.0.0.1:{}", port),
                    device_type: "android".into(),
                    persona: Some("work".into()),
                    socks5_port: Some(10808),
                    token: None,
                    updated_at_ms: 1,
                },
            );
        }

        let vitals = reg.list_with_vitals().await;
        assert_eq!(vitals.len(), 1);
        assert_eq!(vitals[0]["online"], true);
        assert_eq!(vitals[0]["probe_path"], "/api/v1/health");
        assert_eq!(vitals[0]["vitals"]["node"], "phone-1");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
