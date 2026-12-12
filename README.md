# Station v3.0.0

**Your real logged-in Chrome & Android GeckoView fleet as a `0.36 ms` Rust CDP daemon, 18-tool native MCP server, Swift 6 macOS Studio, and Tailscale browser mesh.**

[![Download macOS Studio](https://img.shields.io/badge/Download-macOS%20Studio%20(.dmg)-0F52BA?style=for-the-badge&logo=apple)](https://github.com/selibrah/station/releases/latest/download/Station-Studio-v3.0.0-macOS-arm64.dmg)
[![Download Android APK](https://img.shields.io/badge/Download-Android%20GeckoView%20(.apk)-2DD4BF?style=for-the-badge&logo=android)](https://github.com/selibrah/station/releases/latest/download/Station-Mobile-v3.1.0-gecko-browser.apk)
[![CLI macOS](https://img.shields.io/badge/CLI%20%2B%20MCP-macOS%20arm64-10B981?style=for-the-badge&logo=rust)](https://github.com/selibrah/station/releases/latest/download/station-cli-v3.0.0-macos-arm64.tar.gz)
[![CLI Linux](https://img.shields.io/badge/CLI%20%2B%20MCP-Linux%20x86__64-6366F1?style=for-the-badge&logo=linux)](https://github.com/selibrah/station/releases/latest/download/station-cli-v3.0.0-linux-x86_64.tar.gz)
[![License: MIT](https://img.shields.io/badge/License-MIT-slate?style=for-the-badge)](LICENSE)

---

## Why Station v3?

AI agents and local automations shouldn't fail on Manifest V3 extension limits, burn 48,000 tokens reading raw HTML, leak prompt injections across tabs, or hit login walls:

| Capability | **Station v3.0.0** | OpenCLI | Agent-Reach | Playwright MCP |
|---|---|---|---|---|
| **Median command latency** | **`0.36 ms` (Rust persistent WS)** | `28–310 ms` | `400 ms–2.5 s` | `120–450 ms` |
| **Snapshots & incremental diffs** | **Isolated-World `WeakMap` (`0 B` steady-state `diff_only`)** | Full DOM re-dump | Read-only | Verbose AX/HTML |
| **Closed Shadow DOM & OOPIFs** | **Hybrid `mode='deep'` (`Accessibility.getFullAXTree` + `@axN`)** | Misses OOPIFs | N/A | Partial |
| **Uses your logged-in sessions** | **Yes (Isolated profiles + per-persona SOCKS5 egress)** | Yes | No (Public scrapers) | Logged-out / Bot-flagged |
| **Multi-AI concurrency & security** | **Origin-scoped capability leases + monotonic taint + `409 STALE_EPOCH`** | Shared tab races | N/A | Single context |
| **Tab RAM & speed control** | **V8 `JSHeapUsedSize` watchdog + `agent_fast` / `frozen` tiers** | None | N/A | Headless only |
| **Cross-device fleet** | **Tailscale Mesh (`macOS / Linux / Windows / Android GeckoView`)** | Single machine | Local CLI | Local Node |
| **Desktop & mobile UI** | **Swift 6 macOS Studio (Touch ID HITL + Baton Pass) + Android APK** | CLI only | CLI only | None |

### Measured v3 Benchmarks (`benchmarks/spikes_v3.json`)

- **`0.36 ms` p50** loopback CDP round-trip (`2,601 ops/sec` on `4.5 MB` daemon RSS).
- **`0.97–2.52 ms` p50** Isolated-World `WeakMap` snapshots with **0 DOM mutations**, **0 `Runtime.enable` frames**, and **`0 B` steady-state diffs** under `diff_only=true`.
- **`11.5 ms` p50** page load under `agent_fast` (`Network.setBlockedURLs`) vs **`27.2 ms`** baseline and **`19.5 ms`** `Fetch.enable`—with zero extra CDP round-trips.
- **`event.isTrusted === true`** native CDP `Input.dispatchMouseEvent` / `Input.insertText` actions + `409 STALE_EPOCH` fail-closed race protection.

---

## 60-Second Quick Start

### 1. Build the Rust CDP Daemon & MCP Server

```bash
git clone https://github.com/selibrah/station.git
cd station/daemon
cargo build --release
./target/release/station doctor
```

### 2. Launch Chrome / Brave with CDP Enabled

Start your browser with remote debugging on loopback `127.0.0.1:9222` (or let `station mcp --auto-start` launch an isolated profile under `$HOME/.station/`):

```bash
# macOS (Google Chrome)
open -na "Google Chrome" --args \
  --remote-debugging-port=9222 \
  --remote-debugging-address=127.0.0.1 \
  --user-data-dir="$HOME/.station/chrome-profile"
```

### 3. Connect Native MCP to Claude Code, Cursor, Windsurf, or Antigravity

```bash
claude mcp add station -- /path/to/station/daemon/target/release/station mcp --auto-start
```

Or add to `mcpServers` in `~/.cursor/mcp.json`, `~/.codeium/windsurf/mcp_config.json`, or `claude_desktop_config.json`:

```json
{
  "mcpServers": {
    "station": {
      "command": "/path/to/station/daemon/target/release/station",
      "args": ["mcp", "--auto-start"]
    }
  }
}
```

With `--auto-start`, your AI client automatically wakes the local Station daemon on its first tool call.

### 4. Optional: Build Station Studio (macOS) & Station Mobile (Android)

```bash
# macOS Swift 6 Studio app (bundles Rust daemon + Touch ID Biometric HITL)
./studio-app/scripts/package_app.sh

# Android 3.1.0-gecko-browser APK (requires Android SDK 35 + OpenJDK 21)
cd mobile/android-app && ./gradlew assembleDebug
```

---

## Station v3 Architecture

```mermaid
flowchart LR
    AI["Claude / Cursor / Antigravity<br/>(stdio MCP or SDK)"] -->|"18 MCP Tools / JSON-RPC"| Daemon["Rust CDP Daemon v3<br/>127.0.0.1:19826 (0.36ms RTT)"]
    Studio["Station Studio v3 (Swift 6)<br/>Touch ID HITL · Baton Pass · CRM"] -->|"X-Station-Token"| Daemon
    Daemon -->|"Isolated-World WeakMap + AXTree<br/>Origin Leases & Taint Guard"| Chrome["Local Chrome / Brave<br/>(Human + Agent Tabs)"]
    Daemon -->|"Tailscale Mesh<br/>node_id:persona:tab_id"| Android["Station Mobile v3<br/>GeckoView 140 ESR + station-ext"]
    Daemon -->|"Fail-Closed SOCKS5 Personas"| Personas["Isolated Persona Browsers<br/>($HOME/.station/profiles/*)"]
```

### 1. Rust CDP Daemon v3 (`daemon/`)

- **Sub-Millisecond CDP Pool (`daemon/src/cdp.rs`, `dom.rs`):** Persistent per-tab WebSocket pooling (`0.36 ms` p50), zero-mutation Isolated-World `WeakMap` snapshots (`@e1..@eN`) with Open Shadow DOM traversal, and **`0 B` steady-state incremental diffs** via `diff_only=true`.
- **Hybrid Deep Mode (`mode='deep'`):** Combines fast Isolated-World snapshots with native C++ `Accessibility.getFullAXTree` + `Target.setAutoAttach(flatten=true)` (`@axN` refs) to pierce Closed Shadow DOM and cross-origin OOPIF iframes.
- **V8 Heap Memory Watchdog & Tab Resource Tiers (`station_tab_tier`, `station_tabs_memory`):** Switch agent tabs between `agent_fast` (native C++ `Network.setBlockedURLs` blocking heavy media/fonts/trackers), `frozen` (`Page.setWebLifecycleState`), and `human`, and inspect/recycle high-heap V8 tabs without losing cookies or active leases.
- **Zero-Trust Capability Leases & Monotonic Taint Tracking (`daemon/src/leases.rs`, `safety.rs`):** Enforces origin-scoped `allowed_origins` leases, monotonic `tainted` flags on untrusted web reads (`<UNTRUSTED_WEB_CONTENT>` boundaries), `read_only` lease locks, sensitive financial/auth domain blocks, and `expected_epoch` (`409 STALE_EPOCH`) guards against navigation races.
- **Tailscale Mesh Federation & Persona Launcher (`daemon/src/mesh.rs`):** Route commands transparently across macOS, Linux, Windows, and Android phone nodes using `node_id:persona:tab_id` addressing (`station_mesh_nodes`, `station_mesh_route`), and spawn isolated per-persona Chrome instances (`station_persona_launch`) with fail-closed RFC 1928 SOCKS5 verification and WebRTC UDP IP leak protection.
- **Self-Healing & Evolution Loop (`daemon/src/healer.rs`, `evolve.rs`, `recipes.rs`):** Automatic zombie lock recovery, anti-poisoning page-validity classifier (`ChallengeCaptcha` / `LoginWall` / `HttpError` exclusion), and telemetry-backed recipe tuning with rollback.

<details>
<summary><strong>18 Built-In MCP Tools, 6 Resources &amp; 3 Prompts (<code>station mcp</code>)</strong></summary>

- **Core DOM & Actions:** `station_snapshot` (`fast` / `deep`, `diff_only`, `taint_wrap`), `station_act` (`trusted` CDP `Input.*` + `expected_epoch`), `station_read` (Clean Markdown), `station_upload` (chunked `DataTransfer`), `station_eval`, `station_screenshot`, `station_inject`
- **Multi-Agent Windows & Leases:** `station_windows`, `station_leases`, `station_tabs`, `station_navigate`
- **v3 Performance & Memory:** `station_tab_tier` (`human` / `agent_fast` / `frozen`), `station_tabs_memory` (live `JSHeapUsedSize` + cookie-safe recycle)
- **v3 Mesh & Personas:** `station_mesh_nodes`, `station_mesh_route`, `station_persona_launch`
- **Diagnostics:** `station_status`, `station_doctor`
- **MCP Resources:** `station://doctor`, `station://tabs`, `station://windows`, `station://leases`, `station://active/markdown`, `station://active/snapshot`
- **MCP Prompts:** `job_hunt_scan`, `rent_listing_scan`, `authenticated_assist`

</details>

### 2. Station Studio v3 (`studio-app/` — macOS Swift 6)

- **Touch ID Biometric HITL (`BiometricHITL.swift`):** Uses native macOS `LocalAuthentication` (`LAContext`) to gate resetting tainted leases, approving high-risk submissions, and unlocking protected actions.
- **Human / Agent Tab Quarantine & 1-Click Baton Pass (`TabsView.swift`):** Separates human-focused tabs from agent-leased tabs and provides instant `Take Over` / `Hand Back` Baton Pass switching between Human focus and `agent_fast` execution without tab collisions.
- **Live Playground, Auto-Jobs & Local SQLite CRM (`PlaygroundView.swift`, `FindingsStore.swift`):** Test `@eN` snapshots live, run scheduled authenticated watchers (`job-finder/`, `rent-finder/`), manage leads in SQLite, and inspect Conversion Funnels and Swift Charts histograms.

### 3. Station Mobile v3 (`mobile/` — Android `3.1.0-gecko-browser`)

- **Embedded Mozilla GeckoView 140 ESR (`GeckoBrowserEngine.kt`):** Runs inside `dev.phonestation.v2` with zero native C++ build overhead, replacing blocked Termux-to-Chrome CDP paths on non-rooted Android.
- **Built-In WebExtension (`station-ext`):** Communicates via native messaging (`station_v3`) for zero-mutation `WeakMap` `@eN` DOM snapshots and incremental diffs.
- **Zero-Picker `StationFileProvider` (`StationFileProvider.kt`):** Serves queued upload files (`content://dev.phonestation.v2.files/<id>`) directly to GeckoView's `onFilePrompt` without triggering Android DocumentsUI picker popups.
- **Screen-Off Background DOM Execution (`StationForegroundService.kt`):** Maintains an offscreen `SurfaceTexture` `GeckoDisplay` so DOM/JS execution stays alive with the screen off, with automatic crash/kill tab recovery and `POST /browser/pause` mutex support.
- **MCP Gateway (`mobile/mcp-gateway/`):** Bridges mobile browser sessions over Tailscale into the desktop MCP mesh.

### 4. Pocket Engine, Multi-Language SDKs, Recipes & Evals

- **Pocket Engine (`core/pocket-engine/`):** TypeScript headless/browser bridge and cookie sync utilities (`pocket-station.ts`, `pocket_station_bridge.mjs`, `sync-pocket-cookies.mjs`).
- **Zero-Dependency SDKs (`sdks/`):**
  - Python (`sdks/python/station_sdk/` — stdlib-only `StationClient` & `LeasedWindow`)
  - TypeScript (`sdks/typescript/station-sdk/` — `@station/sdk`, Node >= 20)
  - Shell (`sdks/shell/station.sh` — `curl`-based CLI wrapper)
- **Declarative Recipes & Evals (`recipes/`, `evals/`):** JSON automation recipes (`gmail_inbox.json`, `upwork_jobs.json`, `codementor_requests.json`, `gemini_chat.json`), chaos self-heal tests, gold replay evals (`evals/gold.jsonl`), and v3 external oracle verifiers.

---

## Repository Structure

| Directory | Description |
|---|---|
| `daemon/` | Rust HTTP/CDP daemon + native stdio MCP server (`dom.rs`, `mcp.rs`, `leases.rs`, `mesh.rs`, `safety.rs`, `healer.rs`, `evolve.rs`) |
| `studio-app/` | Native Swift 6 macOS app (`StationCore` + `StationStudio` + `BiometricHITL` + Baton Pass + Swift Charts + SQLite) |
| `mobile/` | Android `3.1.0-gecko-browser` (`GeckoView 140 ESR`, `StationFileProvider`, `StationForegroundService`) + `mcp-gateway/` |
| `core/pocket-engine/` | TypeScript Pocket Engine bridge & cookie synchronization helpers |
| `sdks/` | Zero-dependency Python (`station_sdk`), TypeScript (`@station/sdk`), and Shell (`station.sh`) clients |
| `recipes/` & `evals/` | Declarative JSON site recipes, chaos self-heal tests, and gold replay benchmarks |
| `job-finder/` & `rent-finder/` | Authenticated multi-board job watcher and housing radar + local SQLite/dashboard mirror |
| `landing/` | Zero-dependency landing page with live Rust-parity DOM/MCP studio (`scripts/verify_landing_parity.py`) |
| `benchmarks/` | Empirical v3 latency, WeakMap diff, AXTree/OOPIF, and RAM blocking bake-off harnesses |

---

## Security & Responsible Use

- **100% Local by Default:** The daemon binds strictly to `127.0.0.1:19826` with CORS disabled and constant-time verified `0600` local tokens (`$HOME/.station/station.token`, `X-Station-Token`).
- **Origin-Scoped & Taint-Tracked:** Capability leases can lock an agent to explicit `allowed_origins`, block mutations on `read_only` leases or sensitive banking/security domains, wrap untrusted page reads in `<UNTRUSTED_WEB_CONTENT>`, and latch monotonic `tainted` flags until human Touch ID approval.
- **Mesh Allowlist:** Tailscale Mesh `/mesh/register` permits only `localhost`, loopback, Tailscale CGNAT (`100.64.0.0/10`), `*.ts.net`, or RFC 1918 LAN targets.
- **Human-in-the-Loop:** Station never attempts to solve or bypass CAPTCHAs, Turnstile, or anti-bot challenges; it pauses cleanly and returns control to the user before irreversible actions.

## License

[MIT](LICENSE)
