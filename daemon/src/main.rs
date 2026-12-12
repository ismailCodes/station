mod browser;
mod cdp;
mod contract;
mod dom;
mod evolve;
mod gemini;
mod healer;
mod leases;
mod lockfile;
mod mcp;
mod mesh;
mod recipes;
mod safety;
mod server;
mod telemetry;

use std::path::PathBuf;
use std::sync::atomic::AtomicU64;
use std::sync::Arc;
use std::time::Duration;
use clap::{Parser, Subcommand};
use colored::Colorize;
use serde_json::{json, Value};
use tokio::net::TcpListener;

use crate::browser::BrowserManager;
use crate::cdp::{CdpClient, CdpTabPool};
use crate::healer::{inspect_and_clean_singleton_lock, ProbeAction, SupervisorHandle};
use crate::leases::LeaseManager;
use crate::lockfile::{acquire_or_handoff, default_lock_path, LockAcquireOutcome};
use crate::server::{close_tab_and_cleanup, create_router, AppState};
use crate::telemetry::TelemetrySink;

#[derive(Subcommand, Debug, Clone)]
enum CliSubcommand {
    /// Start the Model Context Protocol (MCP) server over stdio (for Claude, Cursor, Windsurf, Antigravity)
    Mcp {
        /// Automatically start the Station daemon in the background if it is offline (default: true)
        #[arg(long, default_value_t = true)]
        auto_start: bool,

        /// Disable automatic daemon startup when offline
        #[arg(long)]
        no_auto_start: bool,

        /// Browser profile name when auto-starting
        #[arg(long)]
        profile_name: Option<String>,

        /// Explicit agent ID for multi-AI window/tab leases (defaults to unique per-process ID)
        #[arg(long)]
        agent_id: Option<String>,
    },
    /// Run health diagnostics on Chrome, CDP, auth token, tab pool, windows, leases, and MCP readiness
    Doctor {
        /// Output raw JSON instead of human-readable checklist
        #[arg(long)]
        json: bool,
    },
    /// Manage multiple Chrome windows (list, open, close)
    Windows {
        /// Action: list | open | close (default: list)
        #[arg(default_value = "list")]
        action: String,
        /// URL to open when action=open
        #[arg(long)]
        url: Option<String>,
        /// Chrome window_id when action=close
        #[arg(long)]
        window_id: Option<i64>,
        /// Optional agent_id to lease the opened window or authorize closing
        #[arg(long)]
        agent_id: Option<String>,
        /// Open in an isolated incognito BrowserContext (separate cookies)
        #[arg(long)]
        isolated: bool,
        /// Force closing a window leased by another agent
        #[arg(long)]
        force: bool,
    },
    /// Manage active multi-AI window/tab leases (list, release)
    Leases {
        /// Action: list | release (default: list)
        #[arg(default_value = "list")]
        action: String,
        /// Agent ID filter/owner
        #[arg(long)]
        agent_id: Option<String>,
        /// Target tab ID
        #[arg(long)]
        target_id: Option<String>,
        /// Close the tab/window when releasing
        #[arg(long)]
        close_window: bool,
        /// Force release even if owned by another agent
        #[arg(long)]
        force: bool,
    },
    /// Print the compact interactive @e1..@eN DOM snapshot of a tab
    Snapshot {
        /// Optional session alias or host (e.g. linkedin, github)
        #[arg(short, long)]
        session: Option<String>,
        /// Optional exact tab target_id
        #[arg(long)]
        target_id: Option<String>,
        /// Optional agent_id for lease routing
        #[arg(long)]
        agent_id: Option<String>,
        /// Only include elements currently visible in the viewport
        #[arg(long)]
        viewport_only: bool,
    },
    /// Extract clean Markdown from an open tab or any URL (using your logged-in browser session)
    Read {
        /// Optional URL to open briefly in a background tab, extract Markdown, and close
        url: Option<String>,
        /// Optional session alias or host when reading an open tab
        #[arg(short, long)]
        session: Option<String>,
        /// Optional exact tab target_id
        #[arg(long)]
        target_id: Option<String>,
        /// Optional agent_id for lease routing
        #[arg(long)]
        agent_id: Option<String>,
    },
    /// Interact with an element by @eN snapshot ref or CSS selector (click, fill, press, select, scroll)
    Act {
        /// Action: click | fill | press | select | hover | focus | scroll
        action: String,
        /// Target @eN ref (e.g. @e3) or CSS selector
        target: Option<String>,
        /// Value to fill/select, key to press, or scroll direction
        value: Option<String>,
        /// Optional session alias or host
        #[arg(short, long)]
        session: Option<String>,
        /// Optional exact tab target_id
        #[arg(long)]
        target_id: Option<String>,
        /// Optional agent_id for lease routing
        #[arg(long)]
        agent_id: Option<String>,
    },
    /// Show SQLite WAL telemetry insights, p50/p95 latencies, error classes, and selector-drift candidates
    Insights {
        /// Trailing window in hours (default: 24)
        #[arg(long, default_value_t = 24)]
        hours: i64,
        /// Output raw JSON
        #[arg(long)]
        json: bool,
    },
    /// Run bounded deterministic self-improvement (tune | rollback | ledger)
    Evolve {
        /// Action: tune | rollback | ledger (default: tune)
        #[arg(default_value = "tune")]
        action: String,
        /// Preview tuning changes without writing recipe files
        #[arg(long)]
        dry_run: bool,
        /// Ledger ID to roll back when action=rollback
        #[arg(long)]
        ledger_id: Option<i64>,
        /// Output raw JSON
        #[arg(long)]
        json: bool,
    },
}

#[derive(Parser, Debug)]
#[command(name = "station")]
#[command(author = "Station Contributors")]
#[command(version)]
#[command(about = "Sub-ms Authenticated Browser Daemon & Native MCP Server in Rust", long_about = None)]
struct Args {
    #[command(subcommand)]
    command: Option<CliSubcommand>,

    /// Port for the HTTP daemon (19825 belongs to OpenCLI's own daemon, so don't use it)
    #[arg(short, long, default_value_t = 19826, global = true)]
    port: u16,

    /// Initial URL to load (e.g. https://claude.ai, https://x.com). Default: about:blank, or Gemini with --gemini
    #[arg(short, long)]
    url: Option<String>,

    /// Gemini preset: opens gemini.google.com with the saved Gemini profile (~/.station/gemini_profile)
    #[arg(long)]
    gemini: bool,

    /// Open standard browser window with multi-tabs & address bar instead of single app frame
    #[arg(long)]
    standard_window: bool,

    /// Profile name, stored in ~/.station/profiles/<name> (default: "default")
    #[arg(long)]
    profile_name: Option<String>,

    /// Chrome remote debugging CDP port
    #[arg(long, default_value_t = 9222)]
    cdp_port: u16,

    /// Custom persistent browser profile directory path
    #[arg(long)]
    profile_dir: Option<PathBuf>,

    /// Connect to existing Chrome without spawning a new window
    #[arg(long)]
    no_browser: bool,

    /// Check status of running daemon and exit
    #[arg(long)]
    status: bool,

    /// Run health diagnostics and exit
    #[arg(long)]
    doctor: bool,

    /// List all open tabs/pages in the browser and exit
    #[arg(long)]
    tabs: bool,

    /// Navigate active browser tab to a URL and exit
    #[arg(long)]
    navigate: Option<String>,

    /// Capture screenshot of active page to a file and exit
    #[arg(long)]
    screenshot: Option<PathBuf>,

    /// Evaluate JavaScript expression against active window and exit
    #[arg(long)]
    eval: Option<String>,

    /// Replace an older station already running on the port (never kills other programs)
    #[arg(short, long)]
    force: bool,
}

fn print_banner(port: u16, cdp_port: u16, url: &str, profile: &str) {
    println!();
    println!("{}", "  ╔══════════════════════════════════════════════════════════════╗".cyan());
    let banner_title = format!("STATION v{} · MULTI-WINDOW CDP & MCP", env!("CARGO_PKG_VERSION"));
    println!("{}", format!("  ║{:^62}║", banner_title).cyan().bold());
    println!("{}", "  ║     Sub-ms Authenticated Browser Daemon · Zero Extensions    ║".cyan());
    println!("{}", "  ╚══════════════════════════════════════════════════════════════╝".cyan());
    println!();
    println!("  • HTTP RPC Daemon:  {}", format!("http://127.0.0.1:{}", port).green().bold());
    println!("  • MCP Stdio Server: {}", "station mcp --auto-start".cyan().bold());
    println!("  • Chrome CDP Port:  {}", format!("127.0.0.1:{}", cdp_port).yellow());
    println!("  • Active URL:       {}", url.bold());
    println!("  • Isolated Profile: {}", profile.magenta());
    println!();
}

async fn run_cli_doctor(client: &reqwest::Client, port: u16, token: &str, as_json: bool) -> Result<(), Box<dyn std::error::Error>> {
    let chrome_bin = BrowserManager::find_chrome_binary().ok().map(|p| p.display().to_string());
    let tok_path = server::token_path();
    let tok_ok = tok_path.exists();
    let exe_path = std::env::current_exe().ok().map(|p| p.display().to_string()).unwrap_or_else(|| "station".into());

    let daemon_url = format!("http://127.0.0.1:{}/doctor", port);
    let live = match client.get(&daemon_url).header(server::TOKEN_HEADER, token).timeout(std::time::Duration::from_secs(3)).send().await {
        Ok(r) if r.status().is_success() => r.json::<Value>().await.ok(),
        _ => None,
    };

    if as_json {
        if let Some(v) = live {
            println!("{}", serde_json::to_string_pretty(&v)?);
        } else {
            println!("{}", serde_json::to_string_pretty(&json!({
                "ok": false,
                "daemon_running": false,
                "http_port": port,
                "chrome_binary": chrome_bin,
                "token_file": tok_path.display().to_string(),
                "token_present": tok_ok,
                "mcp_command": format!("{} mcp --auto-start", exe_path),
            }))?);
        }
        return Ok(());
    }

    println!();
    println!("  {}", "Station Doctor".bold());
    println!("  {}", "──────────────".dimmed());
    match &chrome_bin {
        Some(bin) => println!("  {} Chrome binary:    {}", "✔".green(), bin),
        None => println!("  {} Chrome binary:    {}", "✖".red(), "Not found (install Google Chrome, Brave, or Chromium)".red()),
    }
    if tok_ok {
        println!("  {} Auth token:       {} (loaded)", "✔".green(), tok_path.display());
    } else {
        println!("  {} Auth token:       {} (missing)", "✖".red(), tok_path.display());
    }
    println!("  {} MCP server cmd:   {} mcp --auto-start", "✔".green(), exe_path);

    if let Some(v) = live {
        let lat = v.get("cdp").and_then(|c| c.get("eval_latency_ms")).and_then(|n| n.as_f64()).unwrap_or(0.0);
        let tabs = v.get("cdp").and_then(|c| c.get("open_page_tabs")).and_then(|n| n.as_u64()).unwrap_or(0);
        let pooled = v.get("cdp").and_then(|c| c.get("pooled_secondary_sockets")).and_then(|n| n.as_u64()).unwrap_or(0);
        let wins = v.get("browser").and_then(|b| b.get("open_windows")).and_then(|n| n.as_u64()).unwrap_or(0);
        let leases = v.get("concurrency").and_then(|c| c.get("active_leases")).and_then(|n| n.as_u64()).unwrap_or(0);
        let prod = v.get("browser").and_then(|b| b.get("product")).and_then(|s| s.as_str()).unwrap_or("Connected");
        println!("  {} Station daemon:   {} on 127.0.0.1:{}", "✔".green(), "ONLINE".green().bold(), port);
        println!("  {} Browser CDP:      {} · {:.2} ms eval · {} window(s), {} tab(s) ({} pooled, {} lease(s))", "✔".green(), prod, lat, wins, tabs, pooled, leases);
    } else {
        println!("  {} Station daemon:   {} on 127.0.0.1:{} (start with `station --standard-window`)", "ℹ".yellow(), "OFFLINE".yellow().bold(), port);
    }
    println!();
    Ok(())
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args = Args::parse();

    // Subcommand: MCP stdio server (must never write banner/logs to stdout!)
    if let Some(CliSubcommand::Mcp { auto_start, no_auto_start, profile_name, agent_id }) = args.command {
        return mcp::run_stdio_server(mcp::McpConfig {
            port: args.port,
            auto_start: auto_start && !no_auto_start,
            profile_name: profile_name.or(args.profile_name),
            agent_id,
        })
        .await;
    }

    let client = reqwest::Client::builder().no_proxy().build().unwrap_or_default();
    let token = server::load_or_create_token()?;

    if args.doctor {
        return run_cli_doctor(&client, args.port, &token, false).await;
    }

    if let Some(sub) = args.command {
        match sub {
            CliSubcommand::Doctor { json: as_json } => {
                return run_cli_doctor(&client, args.port, &token, as_json).await;
            }
            CliSubcommand::Windows { action, url, window_id, agent_id, isolated, force } => {
                let resp: Value = match action.as_str() {
                    "list" => client
                        .get(format!("http://127.0.0.1:{}/windows", args.port))
                        .header(server::TOKEN_HEADER, &token)
                        .send()
                        .await?
                        .json()
                        .await?,
                    "open" | "new" => client
                        .post(format!("http://127.0.0.1:{}/windows/new", args.port))
                        .header(server::TOKEN_HEADER, &token)
                        .json(&json!({
                            "url": url,
                            "agent_id": agent_id,
                            "isolated": isolated,
                        }))
                        .send()
                        .await?
                        .json()
                        .await?,
                    "close" => {
                        let Some(wid) = window_id else {
                            eprintln!("{}", "Missing --window-id for `station windows close`".red());
                            std::process::exit(1);
                        };
                        client
                            .post(format!("http://127.0.0.1:{}/windows/close", args.port))
                            .header(server::TOKEN_HEADER, &token)
                            .json(&json!({
                                "window_id": wid,
                                "agent_id": agent_id,
                                "force": force,
                            }))
                            .send()
                            .await?
                            .json()
                            .await?
                    }
                    other => {
                        eprintln!("{}", format!("Unknown windows action '{}'. Expected list, open, or close.", other).red());
                        std::process::exit(1);
                    }
                };
                println!("{}", serde_json::to_string_pretty(&resp)?);
                return Ok(());
            }
            CliSubcommand::Leases { action, agent_id, target_id, close_window, force } => {
                let resp: Value = match action.as_str() {
                    "list" => client
                        .get(format!("http://127.0.0.1:{}/leases", args.port))
                        .header(server::TOKEN_HEADER, &token)
                        .send()
                        .await?
                        .json()
                        .await?,
                    "release" => client
                        .post(format!("http://127.0.0.1:{}/leases/release", args.port))
                        .header(server::TOKEN_HEADER, &token)
                        .json(&json!({
                            "agent_id": agent_id,
                            "target_id": target_id,
                            "close_window": close_window,
                            "force": force,
                        }))
                        .send()
                        .await?
                        .json()
                        .await?,
                    other => {
                        eprintln!("{}", format!("Unknown leases action '{}'. Expected list or release.", other).red());
                        std::process::exit(1);
                    }
                };
                println!("{}", serde_json::to_string_pretty(&resp)?);
                return Ok(());
            }
            CliSubcommand::Snapshot { session, target_id, agent_id, viewport_only } => {
                let endpoint = format!("http://127.0.0.1:{}/snapshot", args.port);
                let resp: Value = client
                    .post(&endpoint)
                    .header(server::TOKEN_HEADER, &token)
                    .json(&json!({ "session": session, "target_id": target_id, "agent_id": agent_id, "viewport_only": viewport_only }))
                    .send()
                    .await?
                    .json()
                    .await?;
                if let Some(txt) = resp.get("data").and_then(|d| d.get("snapshot_text")).and_then(|s| s.as_str()) {
                    println!("{}", txt);
                } else {
                    println!("{}", serde_json::to_string_pretty(&resp)?);
                }
                return Ok(());
            }
            CliSubcommand::Read { url, session, target_id, agent_id } => {
                let endpoint = format!("http://127.0.0.1:{}/read", args.port);
                let resp: Value = client
                    .post(&endpoint)
                    .header(server::TOKEN_HEADER, &token)
                    .json(&json!({ "url": url, "session": session, "target_id": target_id, "agent_id": agent_id }))
                    .send()
                    .await?
                    .json()
                    .await?;
                if let Some(md) = resp.get("data").and_then(|d| d.get("markdown")).and_then(|s| s.as_str()) {
                    println!("{}", md);
                } else {
                    println!("{}", serde_json::to_string_pretty(&resp)?);
                }
                return Ok(());
            }
            CliSubcommand::Act { action, target, value, session, target_id, agent_id } => {
                let endpoint = format!("http://127.0.0.1:{}/act", args.port);
                let resp: Value = client
                    .post(&endpoint)
                    .header(server::TOKEN_HEADER, &token)
                    .json(&json!({
                        "action": action,
                        "target": target,
                        "value": value,
                        "session": session,
                        "target_id": target_id,
                        "agent_id": agent_id,
                    }))
                    .send()
                    .await?
                    .json()
                    .await?;
                println!("{}", serde_json::to_string_pretty(&resp)?);
                return Ok(());
            }
            CliSubcommand::Insights { hours, json: raw_json } => {
                let tel = TelemetrySink::spawn_default();
                let summary = tel.query_summary(hours).unwrap_or_else(|e| json!({"error": e}));
                let anomalies = tel.query_anomalies(hours).unwrap_or_else(|e| json!({"error": e}));
                let combined = json!({ "summary": summary, "anomalies": anomalies });
                if raw_json {
                    println!("{}", serde_json::to_string_pretty(&combined)?);
                } else {
                    println!("{}", format!("Station v{} Telemetry Insights", env!("CARGO_PKG_VERSION")).cyan().bold());
                    println!("{}", serde_json::to_string_pretty(&combined)?);
                }
                return Ok(());
            }
            CliSubcommand::Evolve { action, dry_run, ledger_id, json: _ } => {
                let db_path = telemetry::default_station_home().join("telemetry").join("station.db");
                let recipes_dir = recipes::default_recipes_dir();
                match action.as_str() {
                    "ledger" => {
                        let rows = evolve::list_ledger(&db_path, 50)
                            .map_err(|e| std::io::Error::new(std::io::ErrorKind::Other, e))?;
                        println!("{}", serde_json::to_string_pretty(&json!({ "ok": true, "entries": rows }))?);
                    }
                    "rollback" => {
                        let id = ledger_id.ok_or_else(|| {
                            std::io::Error::new(std::io::ErrorKind::InvalidInput, "--ledger-id is required for rollback")
                        })?;
                        let res = evolve::rollback_tuning(&db_path, &recipes_dir, id)
                            .map_err(|e| std::io::Error::new(std::io::ErrorKind::Other, e))?;
                        println!("{}", serde_json::to_string_pretty(&res)?);
                    }
                    _ => {
                        let report = evolve::run_tune(&db_path, &recipes_dir, dry_run)
                            .map_err(|e| std::io::Error::new(std::io::ErrorKind::Other, e))?;
                        println!("{}", serde_json::to_string_pretty(&report)?);
                    }
                }
                return Ok(());
            }
            CliSubcommand::Mcp { .. } => unreachable!(),
        }
    }

    // CLI Mode: --status
    if args.status {
        let url = format!("http://127.0.0.1:{}/status", args.port);
        match client.get(&url).header(server::TOKEN_HEADER, &token).send().await {
            Ok(resp) => {
                let text = resp.text().await.unwrap_or_default();
                println!("{}", "Station Daemon: ONLINE".green().bold());
                println!("Response: {}", text);
                return Ok(());
            }
            Err(e) => {
                eprintln!("{}", format!("Station Daemon: OFFLINE ({})", e).red().bold());
                std::process::exit(1);
            }
        }
    }

    // CLI Mode: --tabs
    if args.tabs {
        let url = format!("http://127.0.0.1:{}/tabs", args.port);
        match client.get(&url).header(server::TOKEN_HEADER, &token).send().await {
            Ok(resp) => {
                let json_resp: Value = resp.json().await?;
                println!("{}", serde_json::to_string_pretty(&json_resp)?);
                return Ok(());
            }
            Err(e) => {
                eprintln!("{}", format!("Failed to fetch tabs: {}", e).red());
                std::process::exit(1);
            }
        }
    }

    // CLI Mode: --navigate <URL>
    if let Some(nav_url) = args.navigate {
        let endpoint = format!("http://127.0.0.1:{}/navigate", args.port);
        let payload = json!({
            "url": nav_url,
            "new_tab": false,
        });
        match client.post(&endpoint).header(server::TOKEN_HEADER, &token).json(&payload).send().await {
            Ok(resp) => {
                let json_resp: Value = resp.json().await?;
                println!("{}", serde_json::to_string_pretty(&json_resp)?);
                return Ok(());
            }
            Err(e) => {
                eprintln!("{}", format!("Navigation failed: {}", e).red());
                std::process::exit(1);
            }
        }
    }

    // CLI Mode: --screenshot <FILE>
    if let Some(out_path) = args.screenshot {
        let endpoint = format!("http://127.0.0.1:{}/screenshot", args.port);
        match client.post(&endpoint).header(server::TOKEN_HEADER, &token).send().await {
            Ok(resp) => {
                let json_resp: Value = resp.json().await?;
                if let Some(b64) = json_resp.get("image_base64").and_then(|s| s.as_str()) {
                    use base64::Engine;
                    let bytes = base64::engine::general_purpose::STANDARD.decode(b64)?;
                    std::fs::write(&out_path, bytes)?;
                    println!("{} Screenshot saved to {}", "✔".green(), out_path.display());
                    return Ok(());
                } else {
                    eprintln!("{}", "No image data returned from screenshot endpoint".red());
                    std::process::exit(1);
                }
            }
            Err(e) => {
                eprintln!("{}", format!("Screenshot request failed: {}", e).red());
                std::process::exit(1);
            }
        }
    }

    // CLI Mode: --eval "<code>"
    if let Some(code) = args.eval {
        let url = format!("http://127.0.0.1:{}/command", args.port);
        let payload = json!({
            "action": "exec",
            "code": code,
        });

        match client.post(&url).header(server::TOKEN_HEADER, &token).json(&payload).send().await {
            Ok(resp) => {
                let json_resp: Value = resp.json().await?;
                println!("{}", serde_json::to_string_pretty(&json_resp)?);
                return Ok(());
            }
            Err(e) => {
                eprintln!("{}", format!("Failed to evaluate command: {}", e).red());
                std::process::exit(1);
            }
        }
    }

    // --gemini only fills in what the caller left out.
    let start_url = args.url.unwrap_or_else(|| if args.gemini { gemini::URL } else { "about:blank" }.to_string());
    let station_home = telemetry::default_station_home();
    let profile_dir = match (args.profile_dir, args.profile_name) {
        (Some(p), _) => p,
        (None, Some(name)) => station_home.join("profiles").join(name),
        (None, None) if args.gemini => station_home.join(gemini::LEGACY_PROFILE),
        (None, None) => station_home.join("profiles").join("default"),
    };

    let browser_mgr = Arc::new(BrowserManager::new(
        args.cdp_port,
        profile_dir,
        start_url.clone(),
        args.standard_window,
    ));

    // FSM 1 — STEP 0: Acquire OS flock BEFORE touching Chrome or :9222 (eliminates 12,792x AddrInUse storm!)
    let lock_path = default_lock_path(args.port);
    let _instance_lock = match acquire_or_handoff(lock_path, args.port, args.force).await {
        LockAcquireOutcome::Acquired(guard) => guard,
        LockAcquireOutcome::AlreadyRunning { pid, port } => {
            println!(
                "  {} Station already healthy on port {} (PID {:?}); exiting cleanly.",
                "✔".green(),
                port,
                pid
            );
            return Ok(());
        }
        LockAcquireOutcome::HandoffTimeout(msg) | LockAcquireOutcome::Error(msg) => {
            eprintln!("  {} {}", "✖ Lock Error:".red().bold(), msg);
            std::process::exit(75);
        }
    };

    // FSM 1 — STEP 1: Bind HTTP listener BEFORE launching Chrome (prevents foreign-port Chrome churn)
    let addr = format!("127.0.0.1:{}", args.port);
    let listener = match TcpListener::bind(&addr).await {
        Ok(l) => l,
        Err(e) => {
            eprintln!("  {} Failed to bind to {}: {}", "✖".red(), addr, e);
            eprintln!(
                "  {} Another non-Station program holds port {}. Use --port <PORT>.",
                "ℹ".yellow(),
                args.port
            );
            std::process::exit(78);
        }
    };

    let profile_display = browser_mgr.profile_dir.display().to_string();
    print_banner(args.port, args.cdp_port, &start_url, &profile_display);

    let telemetry = TelemetrySink::spawn_default();
    let supervisor = SupervisorHandle::new();

    // 2. Launch or attach to Chrome (non-fatal degraded start so /health & Chrome Supervisor stay live!)
    if !args.no_browser {
        if let Err(e) = browser_mgr.ensure_browser_running().await {
            eprintln!("  {} {}", "✖ Browser Launch Error:".red().bold(), e);
            let rogue = e.contains("ROGUE_CHROME_NO_CDP");
            let _ = supervisor.on_probe_fail(e.clone(), rogue).await;
            telemetry.record_heal("chrome", "boot_launch_failed", &e, None, false);
        } else {
            supervisor.on_probe_ok().await;
        }
    }

    // 3. Discover initial target if available (falls back to empty URL so auto-reconnecting CDP stays alive)
    let initial_ws = match browser_mgr.resolve_target(None, Some(&url_host(&start_url))).await {
        Ok(t) => {
            println!("  {} Connected Target: {} ({})", "✔".green(), t.title.bold(), t.url.dimmed());
            t.websocket_debugger_url.unwrap_or_default()
        }
        Err(e) => {
            eprintln!("  {} {} (daemon starting in degraded mode; Chrome Supervisor active)", "ℹ".yellow(), e);
            String::new()
        }
    };

    // 4. Connect Page CDP WebSocket client + Browser-Level CDP client + Tab Pool + Lease Manager
    let cdp = Arc::new(
        CdpClient::connect_with_telemetry(
            args.cdp_port,
            initial_ws,
            url_host(&start_url),
            Some(telemetry.clone()),
        )
        .await?,
    );
    let browser_cdp = Arc::new(CdpClient::connect_browser(args.cdp_port).await?);
    let tab_pool = Arc::new(CdpTabPool::with_telemetry(telemetry.clone()));
    let leases = Arc::new(LeaseManager::new());
    let mesh = Arc::new(mesh::MeshRegistry::load_default());
    let window_seq = Arc::new(AtomicU64::new(0));
    if browser_cdp.is_alive() {
        println!("  {} Browser-level CDP connected (multi-window enabled)", "✔".green());
    } else {
        println!("  {} Browser-level CDP reconnecting in background...", "ℹ".yellow());
    }

    let app_state = AppState {
        cdp: Arc::clone(&cdp),
        browser_cdp,
        tab_pool,
        browser_mgr: Arc::clone(&browser_mgr),
        leases,
        mesh,
        telemetry: telemetry.clone(),
        supervisor: supervisor.clone(),
        recipes_dir: recipes::default_recipes_dir(),
        gold_eval_path: recipes::default_gold_eval_path(),
        window_seq,
        port: args.port,
        token: Arc::new(token),
        main_host: url_host(&start_url).into(),
    };

    // 5. Background FSM 2 — Bounded Chrome CDP Supervisor (5s heartbeat, max 3 respawns / 5 min -> CIRCUIT_OPEN)
    if !args.no_browser {
        let sup_state = app_state.clone();
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(Duration::from_secs(5));
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                tick.tick().await;
                if sup_state.browser_mgr.is_running().await {
                    sup_state.supervisor.on_probe_ok().await;
                    continue;
                }
                let rogue = inspect_and_clean_singleton_lock(&sup_state.browser_mgr.profile_dir);
                match sup_state
                    .supervisor
                    .on_probe_fail("Chrome CDP :9222 probe failed".to_string(), rogue)
                    .await
                {
                    ProbeAction::None => {}
                    ProbeAction::CircuitOpened => {
                        sup_state.telemetry.record_heal(
                            "chrome",
                            if rogue { "rogue_chrome_no_cdp" } else { "restart_budget_exhausted" },
                            "circuit_open",
                            None,
                            false,
                        );
                    }
                    ProbeAction::AttemptRelaunch { backoff } => {
                        tokio::time::sleep(backoff).await;
                        let t0 = std::time::Instant::now();
                        match sup_state.browser_mgr.ensure_browser_running().await {
                            Ok(()) => {
                                sup_state.supervisor.on_probe_ok().await;
                                sup_state.telemetry.record_heal(
                                    "chrome",
                                    "cdp_offline",
                                    "auto_relaunch",
                                    Some(t0.elapsed().as_millis() as u64),
                                    true,
                                );
                            }
                            Err(err) => {
                                sup_state.telemetry.record_heal(
                                    "chrome",
                                    "cdp_offline",
                                    &format!("relaunch_failed: {}", err),
                                    Some(t0.elapsed().as_millis() as u64),
                                    false,
                                );
                            }
                        }
                    }
                }
            }
        });
    }

    // 6. Background FSM 3 — 15s Monotonic Ephemeral Lease & Orphan Tab-Lock Reaper
    {
        let reap_state = app_state.clone();
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(Duration::from_secs(15));
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                tick.tick().await;
                let live_ids: Option<Vec<String>> = reap_state
                    .browser_mgr
                    .get_all_targets()
                    .await
                    .ok()
                    .map(|ts| ts.into_iter().map(|t| t.id).collect());
                let expired = reap_state.leases.reap_expired(live_ids.as_deref()).await;
                for lease in expired {
                    if lease.ephemeral {
                        close_tab_and_cleanup(&reap_state, &lease.target_id).await;
                        reap_state.telemetry.record_heal(
                            "leases",
                            "ephemeral_expired",
                            &format!("closed target={} agent={}", lease.target_id, lease.agent_id),
                            None,
                            true,
                        );
                    }
                }
            }
        });
    }

    // 6b. Background FSM 4 — 30s Renderer JSHeapUsedSize Memory Watchdog (recycles bloated agent tabs with 0 cookie loss)
    if std::env::var("STATION_MEM_WATCHDOG").map(|v| v != "0").unwrap_or(true) {
        let mem_state = app_state.clone();
        tokio::spawn(async move {
            let policy = healer::TabMemoryWatchdogPolicy::default();
            let mut tick = tokio::time::interval(Duration::from_secs(30));
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                tick.tick().await;
                let targets = match mem_state.browser_mgr.get_all_targets().await {
                    Ok(ts) => ts,
                    Err(_) => continue,
                };
                for t in targets {
                    let tier = mem_state.leases.tab_tier_for(&t.id).await;
                    if tier == "human" || tier == "frozen" {
                        continue; // Never auto-recycle human tabs OR wake already-frozen tabs (`S-04`)
                    }
                    let Some(ws) = t.websocket_debugger_url.as_deref() else {
                        continue;
                    };
                    if let Ok(c) = mem_state.tab_pool.get_or_connect(&t.id, ws).await {
                        if let Ok(heap_mb) = c.get_js_heap_used_mb().await {
                            if policy.should_recycle(heap_mb, &tier) && t.url.starts_with("http") {
                                let mut create_params = serde_json::json!({"url": t.url});
                                if let Some(bctx) = mem_state.leases.browser_context_for(&t.id).await {
                                    create_params["browserContextId"] = serde_json::json!(bctx);
                                }
                                if let Ok(created) = mem_state
                                    .browser_cdp
                                    .send_cdp("Target.createTarget", create_params, 4000)
                                    .await
                                {
                                    if let Some(new_tid) = created.get("targetId").and_then(|s| s.as_str()) {
                                        // S-04: Atomically migrate Lease (incl. taint & allowed_origins) + re-apply Agent-Fast!
                                        let _ = mem_state.leases.rebind_target(&t.id, new_tid).await;
                                        let _ = mem_state
                                            .browser_cdp
                                            .send_cdp("Target.closeTarget", serde_json::json!({"targetId": t.id}), 4000)
                                            .await;
                                        mem_state.tab_pool.remove(&t.id).await;
                                        if let Ok(new_tgt) = mem_state.browser_mgr.resolve_strict_target(Some(new_tid), None).await {
                                            if let Some(new_ws) = new_tgt.websocket_debugger_url.as_deref() {
                                                if let Ok(nc) = mem_state.tab_pool.get_or_connect(new_tid, new_ws).await {
                                                    let _ = nc.apply_agent_fast_blocking(&[]).await;
                                                }
                                            }
                                        }
                                        mem_state.telemetry.record_heal(
                                            "memory_watchdog_30s",
                                            "js_heap_exceeded",
                                            &format!("recycled {}->{} heap_mb={:.1} (lease+blocking preserved)", t.id, new_tid, heap_mb),
                                            None,
                                            true,
                                        );
                                    }
                                }
                            }
                        }
                    }
                }
            }
        });
    }

    // 6c. Background FSM 5 — Self-Improving Loop (`evolve::run_tune` after 90s warmup, then every 60 minutes)
    {
        let evolve_db = app_state.telemetry.db_path.clone();
        let evolve_recipes = app_state.recipes_dir.clone();
        let evolve_telemetry = app_state.telemetry.clone();
        tokio::spawn(async move {
            let warmup_secs = std::env::var("STATION_EVOLVE_WARMUP_SECS")
                .ok()
                .and_then(|v| v.parse::<u64>().ok())
                .unwrap_or(90);
            let interval_secs = std::env::var("STATION_EVOLVE_INTERVAL_SECS")
                .ok()
                .and_then(|v| v.parse::<u64>().ok())
                .unwrap_or(3600)
                .max(60);

            tokio::time::sleep(Duration::from_secs(warmup_secs)).await;
            let mut tick = tokio::time::interval(Duration::from_secs(interval_secs));
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                tick.tick().await;
                let db = evolve_db.clone();
                let recipes = evolve_recipes.clone();
                let t0 = std::time::Instant::now();
                match tokio::task::spawn_blocking(move || evolve::run_tune(&db, &recipes, false)).await {
                    Ok(Ok(report)) => {
                        let elapsed_ms = t0.elapsed().as_millis() as u64;
                        let summary = format!(
                            "actions={} skipped_challenge_domains={}",
                            report.actions.len(),
                            report.skipped_challenge_domains.len()
                        );
                        if !report.actions.is_empty() || !report.skipped_challenge_domains.is_empty() {
                            println!(
                                "  [evolve] tuned actions={} skipped_domains={:?} latency_ms={}",
                                report.actions.len(),
                                report.skipped_challenge_domains,
                                elapsed_ms
                            );
                        }
                        evolve_telemetry.record_heal(
                            "evolve",
                            "periodic_tune",
                            &summary,
                            Some(elapsed_ms),
                            true,
                        );
                    }
                    Ok(Err(err)) => {
                        eprintln!("  [evolve] periodic run_tune error: {}", err);
                        evolve_telemetry.record_heal(
                            "evolve",
                            "periodic_tune_error",
                            &err,
                            Some(t0.elapsed().as_millis() as u64),
                            false,
                        );
                    }
                    Err(join_err) => {
                        eprintln!("  [evolve] background task panicked/cancelled: {}", join_err);
                    }
                }
            }
        });
    }

    // 7. Start Axum HTTP Server with graceful SIGTERM/SIGINT drain + ephemeral window cleanup
    let shutdown_state = app_state.clone();
    let router = create_router(app_state);

    println!();
    println!("  {} Station v{} Ready! Listening on http://{}", "🚀".green(), env!("CARGO_PKG_VERSION"), addr.bold());
    println!("  {} Primitives: /health · /windows · /leases · /recipe/run · /cookies/export · /telemetry/summary · /evolve/tune", "💡".cyan());
    println!();

    axum::serve(listener, router)
        .with_graceful_shutdown(async move {
            #[cfg(unix)]
            {
                let mut sigterm = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
                    .expect("install SIGTERM handler");
                tokio::select! {
                    _ = tokio::signal::ctrl_c() => {}
                    _ = sigterm.recv() => {}
                }
            }
            #[cfg(not(unix))]
            {
                let _ = tokio::signal::ctrl_c().await;
            }
            let ephs = shutdown_state.leases.take_all_ephemeral().await;
            for lease in ephs {
                close_tab_and_cleanup(&shutdown_state, &lease.target_id).await;
            }
        })
        .await?;

    Ok(())
}

/// "https://www.linkedin.com/jobs" -> "www.linkedin.com"; used to pick the right tab.
fn url_host(url: &str) -> String {
    let rest = url.split("://").nth(1).unwrap_or(url);
    rest.split(['/', '?', '#']).next().unwrap_or(rest).to_string()
}
