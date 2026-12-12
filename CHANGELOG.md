# Changelog

All notable changes to **Station** are documented in this file.

## [3.0.0] - 2026-12-12

### Added
- **Isolated-World `WeakMap` Snapshots & `0 B` Steady-State Diffs (`daemon/src/dom.rs`):** Zero-DOM-mutation snapshot engine with Open Shadow DOM traversal, `mode="deep"` native C++ `Accessibility.getFullAXTree` + flattened OOPIF (`@axN`) fallback, and `diff_only=true` incremental updates.
- **Trusted CDP Actions & Epoch Guards (`daemon/src/cdp.rs`, `mcp.rs`):** Native `Input.dispatchMouseEvent` / `Input.insertText` execution (`event.isTrusted === true`) with monotonic `expected_epoch` (`409 STALE_EPOCH`) fail-closed race protection.
- **Zero-Trust Capability Leases & Monotonic Taint Tracking (`daemon/src/leases.rs`, `safety.rs`):** Origin-scoped `allowed_origins` leases, `<UNTRUSTED_WEB_CONTENT>` prompt-injection boundaries, monotonic `tainted` state latched until human reset, sensitive-domain mutation blocks, and anti-poisoning page-validity classification.
- **Tab Performance Tiers & V8 Memory Watchdog (`daemon/src/server.rs`, `mcp.rs`):** Added `station_tab_tier` (`human`, `agent_fast` via `Network.setBlockedURLs`, `frozen`) and `station_tabs_memory` (`JSHeapUsedSize` inspection and cookie-safe tab recycling).
- **Tailscale Mesh Federation & Persona Launcher (`daemon/src/mesh.rs`):** Cross-device `node_id:persona:tab_id` command routing (`station_mesh_nodes`, `station_mesh_route`) with strict loopback/Tailscale/RFC1918 host validation and `station_persona_launch` with fail-closed RFC 1928 SOCKS5 verification + WebRTC UDP leak protection.
- **Station Studio v3 (`studio-app/`):** Added Touch ID / Device Owner `BiometricHITL` gating for tainted lease resets and high-risk approvals, plus Human/Agent Tab Quarantine and 1-click Baton Pass (`Take Over` / `Hand Back`) in `TabsView.swift`.
- **Station Mobile v3 (`mobile/android-app/`, `3.1.0-gecko-browser`):** Embedded Mozilla GeckoView 140 ESR browser engine (`GeckoBrowserEngine.kt`), built-in `station-ext` WebExtension, zero-picker `StationFileProvider`, screen-off offscreen `SurfaceTexture` execution in `StationForegroundService`, and `mobile/mcp-gateway/`.
- **Benchmarks & Evals (`benchmarks/`, `evals/`):** Empirical v3 spike bake-offs (`spikes_v3.json`), chaos self-healing tests, and external oracle validation.

### Changed
- Expanded native `station mcp` server from 13 to **18 tools** (`station_tab_tier`, `station_tabs_memory`, `station_mesh_nodes`, `station_mesh_route`, `station_persona_launch`).
- Updated `landing/` site and `scripts/sync_landing_kernels.py` parity bundle for v3.0.0, removing hardcoded v0.4 release URLs and sanitizing sample data.

---

## [2.0.0] - 2026-12-05

### Added
- **Multi-AI Window & Lease Isolation (`daemon/src/leases.rs`):** Added `station_windows` and `station_leases` with sliding monotonic TTLs, `read_only` and `ephemeral` lease options, and background orphan reaping.
- **Self-Healing Supervisor & Evolution Ledger (`daemon/src/healer.rs`, `evolve.rs`):** Added `SingletonLock` inspection/recovery, telemetry anomaly tracking (`/telemetry/summary`, `/telemetry/anomalies`), and `/evolve/{tune,rollback}` recipe optimization.
- **Declarative Recipes & Canonical SDKs (`recipes/`, `sdks/`):** Added JSON recipe runner (`/recipes`, `/recipe/run`) and zero-dependency Python (`station_sdk`), TypeScript (`@station/sdk`), and Shell (`station.sh`) SDKs.
- **Pocket Engine (`core/pocket-engine/`):** Added TypeScript Pocket Engine bridge and cookie sync utilities.

---

## [0.4.0] - 2026-11-28

### Added
- Initial public release of the `0.36 ms` Rust CDP daemon (`daemon/`) and native stdio `station mcp` server (`--auto-start`) with `@e1..@eN` DOM snapshots, React/Vue/Angular-safe `act`, Clean Markdown `/read`, and gesture-free `DataTransfer` `/upload`.
- Native Swift 6 **Station Studio** macOS app (`studio-app/`) with menu bar cockpit, Auto-Jobs (`job-finder/`, `rent-finder/`), SQLite CRM, and Swift Charts.
- Zero-dependency interactive `landing/` page with differential DOM/MCP kernel parity verification (`scripts/verify_landing_parity.py`).
