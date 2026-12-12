/**
 * Canonical Station v2 TypeScript / Node 22 SDK (zero external dependencies).
 *
 * Replaces fragmented TypeScript clients
 * with one contract-checked client aligned to the Station v2 error envelope.
 */

import fs from "node:fs";
import os from "node:os";
import path from "node:path";

export type FaultClass =
  | "TRANSIENT_TRANSPORT"
  | "CHROME_OFFLINE"
  | "CONTEXT_RESET"
  | "TIMEOUT"
  | "CONFLICT"
  | "SELECTOR_DRIFT"
  | "CHALLENGE_BLOCKED"
  | "AUTH_EXPIRED"
  | "POLICY_DENIED"
  | "BAD_REQUEST"
  | "INTERNAL_BUG";

export type PageValidity =
  | "VALID"
  | "CHALLENGE_CAPTCHA"
  | "LOGIN_WALL"
  | "HTTP_ERROR"
  | "EMPTY_LOAD"
  | "UNKNOWN";

export interface StationErrorPayload {
  ok: false;
  trace_id?: string;
  latency_ms?: number;
  error: string;
  code?: string;
  fault_class?: FaultClass;
  retryable?: boolean;
  side_effect_uncertain?: boolean;
  page_validity?: PageValidity;
  recovery_hint?: string;
  conflict?: Record<string, unknown>;
}

export class StationError extends Error {
  readonly statusCode: number;
  readonly code: string;
  readonly faultClass: FaultClass;
  readonly retryable: boolean;
  readonly sideEffectUncertain: boolean;
  readonly pageValidity: PageValidity;
  readonly traceId?: string;
  readonly payload: Record<string, unknown>;

  constructor(statusCode: number, payload: StationErrorPayload) {
    super(payload.error || `Station HTTP ${statusCode}`);
    this.name = "StationError";
    this.statusCode = statusCode;
    this.code = payload.code || `HTTP_${statusCode}`;
    this.faultClass = payload.fault_class || "BAD_REQUEST";
    this.retryable = Boolean(payload.retryable);
    this.sideEffectUncertain = Boolean(payload.side_effect_uncertain);
    this.pageValidity = payload.page_validity || "UNKNOWN";
    this.traceId = payload.trace_id;
    this.payload = payload as unknown as Record<string, unknown>;
  }
}

export interface StationClientOptions {
  baseUrl?: string;
  token?: string;
  tokenPath?: string;
  agentId?: string;
  defaultTimeoutMs?: number;
}

export interface LeasedWindowOptions {
  agentId: string;
  url?: string;
  width?: number;
  height?: number;
  ttlMs?: number;
  readOnly?: boolean;
  ephemeral?: boolean;
  isolated?: boolean;
  autoDismissDialogs?: boolean;
}

export function loadStationToken(tokenPath?: string): string {
  if (tokenPath) {
    return fs.readFileSync(tokenPath, "utf8").trim();
  }
  if (process.env.STATION_TOKEN_FILE) {
    return fs.readFileSync(process.env.STATION_TOKEN_FILE, "utf8").trim();
  }
  const primary = path.join(os.homedir(), ".station", "station.token");
  if (fs.existsSync(primary)) {
    return fs.readFileSync(primary, "utf8").trim();
  }
  const legacy = path.join(os.homedir(), ".flossi", "station.token");
  if (fs.existsSync(legacy)) {
    return fs.readFileSync(legacy, "utf8").trim();
  }
  return fs.readFileSync(primary, "utf8").trim();
}

export class StationClient {
  readonly baseUrl: string;
  readonly agentId?: string;
  readonly defaultTimeoutMs: number;
  private cachedToken?: string;
  private readonly tokenPath?: string;

  constructor(opts: StationClientOptions = {}) {
    this.baseUrl = (
      opts.baseUrl ||
      process.env.STATION_URL ||
      "http://127.0.0.1:19826"
    ).replace(/\/+$/, "");
    this.cachedToken = opts.token;
    this.tokenPath = opts.tokenPath;
    this.agentId = opts.agentId;
    this.defaultTimeoutMs = opts.defaultTimeoutMs ?? 30_000;
  }

  get token(): string {
    if (!this.cachedToken) {
      this.cachedToken = loadStationToken(this.tokenPath);
    }
    return this.cachedToken;
  }

  async request<T = Record<string, unknown>>(
    method: "GET" | "POST",
    endpoint: string,
    body?: Record<string, unknown>,
    opts: {
      agentId?: string;
      traceId?: string;
      timeoutMs?: number;
      auth?: boolean;
      throwOnError?: boolean;
    } = {}
  ): Promise<T> {
    const headers: Record<string, string> = { Accept: "application/json" };
    if (opts.auth !== false) {
      headers["X-Station-Token"] = this.token;
    }
    const effAgent = opts.agentId || this.agentId;
    if (effAgent) headers["X-Station-Agent"] = effAgent;
    if (opts.traceId) headers["X-Station-Trace-Id"] = opts.traceId;
    if (body !== undefined) headers["Content-Type"] = "application/json";

    const controller = new AbortController();
    const timer = setTimeout(
      () => controller.abort(),
      opts.timeoutMs ?? this.defaultTimeoutMs
    );
    try {
      const resp = await fetch(`${this.baseUrl}${endpoint}`, {
        method,
        headers,
        body: body !== undefined ? JSON.stringify(body) : undefined,
        signal: controller.signal,
      });
      const raw = await resp.text();
      let parsed: Record<string, unknown> = {};
      try {
        parsed = raw ? JSON.parse(raw) : {};
      } catch {
        parsed = { ok: false, error: raw.slice(0, 300) };
      }
      if (opts.throwOnError && (!resp.ok || parsed.ok === false)) {
        throw new StationError(resp.status, parsed as unknown as StationErrorPayload);
      }
      return parsed as T;
    } catch (err) {
      if (err instanceof StationError) throw err;
      throw new StationError(0, {
        ok: false,
        error: err instanceof Error ? err.message : String(err),
        code: "TRANSIENT_TRANSPORT",
        fault_class: "TRANSIENT_TRANSPORT",
        retryable: true,
        side_effect_uncertain: false,
      });
    } finally {
      clearTimeout(timer);
    }
  }

  ping() {
    return this.request("GET", "/ping", undefined, { auth: false, timeoutMs: 3000 });
  }

  health() {
    return this.request("GET", "/health", undefined, { auth: false, timeoutMs: 5000 });
  }

  doctor() {
    return this.request("GET", "/doctor", undefined, { timeoutMs: 10_000 });
  }

  evalJs(
    code: string,
    opts: {
      targetId?: string;
      session?: string;
      agentId?: string;
      readOnly?: boolean;
      timeoutMs?: number;
    } = {}
  ) {
    return this.request(
      "POST",
      "/command",
      {
        action: "exec",
        code,
        target_id: opts.targetId,
        session: opts.session,
        read_only: opts.readOnly ?? false,
        timeout: opts.timeoutMs ?? 20_000,
      },
      { agentId: opts.agentId, throwOnError: true }
    );
  }

  runRecipe(recipeId: string, opts: { targetId?: string; session?: string } = {}) {
    return this.request("POST", "/recipe/run", {
      recipe_id: recipeId,
      target_id: opts.targetId,
      session: opts.session,
    });
  }

  exportCookies(domain?: string) {
    const q = domain ? `?domain=${encodeURIComponent(domain)}` : "";
    return this.request<{ ok: boolean; count: number; cookies: Array<Record<string, unknown>> }>(
      "GET",
      `/cookies/export${q}`,
      undefined,
      { throwOnError: true }
    );
  }

  telemetrySummary(hours = 24) {
    return this.request("GET", `/telemetry/summary?hours=${hours}`, undefined, {
      throwOnError: true,
    });
  }

  evolveTune(dryRun = false) {
    return this.request("POST", "/evolve/tune", { dry_run: dryRun }, { throwOnError: true });
  }

  evolveRollback(ledgerId: number) {
    return this.request("POST", "/evolve/rollback", { ledger_id: ledgerId }, { throwOnError: true });
  }

  async openLeasedWindow(opts: LeasedWindowOptions) {
    const created = await this.request<{
      ok: boolean;
      window_id?: number;
      target?: { id: string };
      lease?: { lease_id: string };
    }>(
      "POST",
      "/windows/new",
      {
        url: opts.url ?? "about:blank",
        width: opts.width ?? 1440,
        height: opts.height ?? 960,
        agent_id: opts.agentId,
        ttl_ms: opts.ttlMs ?? 300_000,
        read_only: opts.readOnly ?? false,
        ephemeral: opts.ephemeral ?? true,
        isolated: opts.isolated ?? false,
        auto_dismiss_dialogs: opts.autoDismissDialogs ?? true,
      },
      { agentId: opts.agentId, throwOnError: true }
    );
    const targetId = created.target?.id;
    const windowId = created.window_id;
    return {
      targetId,
      windowId,
      leaseId: created.lease?.lease_id,
      evalJs: (code: string, readOnly = opts.readOnly ?? false) =>
        this.evalJs(code, { targetId, agentId: opts.agentId, readOnly }),
      runRecipe: (recipeId: string) => this.runRecipe(recipeId, { targetId }),
      close: async () => {
        if (!targetId) return;
        await this.request(
          "POST",
          "/leases/release",
          { agent_id: opts.agentId, target_id: targetId, close_window: true },
          { agentId: opts.agentId, timeoutMs: 8000 }
        ).catch(() => undefined);
      },
    };
  }
}
