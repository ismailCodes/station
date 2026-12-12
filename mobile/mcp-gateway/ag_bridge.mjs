/**
 * Antigravity Mission Control Bridge — Async Job Queue + Dual-Layer Safety Gate
 *
 * Zero-dependency Node 22 ESM module designed to plug directly into
 * Station Mobile MCP Gateway (server.mjs).
 *
 * Controls Antigravity cleanly via the official `agy` CLI:
 *   - Non-blocking async dispatch (<100ms RPC return; avoids MCP client timeouts)
 *   - Real-time NDJSON (`--output-format stream-json`) progress parsing & disk persistence
 *   - 2-phase Plan -> Approve -> Execute workflow via `--resume <conversation_id>`
 *   - Dual-layer Safety Gate:
 *       1) Pre-flight workspace realpath whitelist + prompt risk classifier
 *       2) Mechanical Antigravity CLI `--sandbox` + inline `--settings` `permissions.deny`
 *   - Deterministic local `git status` / `git diff` reporting + secret/egress scrubbing
 */

import { spawn, execFileSync } from "node:child_process";
import crypto from "node:crypto";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { fileURLToPath } from "node:url";

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const HOME = os.homedir();
const DEFAULT_AGY_BIN = path.join(HOME, ".local", "bin", "agy");

const MAX_CONCURRENT_JOBS = Math.max(1, Number(process.env.AG_MAX_CONCURRENT || 3));
const DEFAULT_TIMEOUT_SEC = 600;
const MAX_TIMEOUT_SEC = 1800;
const MAX_RECENT_EVENTS = 30;
const MAX_PERSISTED_JOBS = 100;
const MAX_RESPONSE_CHARS = 12_000;

// Elemental Lossless Token Router v3.1 compliant model registry
const MODEL_ALIASES = {
  hydrogen: "gemini-4-hydrogen-high",
  "hydrogen-low": "gemini-4-hydrogen-low",
  "hydrogen-medium": "gemini-4-hydrogen-medium",
  "hydrogen-high": "gemini-4-hydrogen-high",
  "hydrogen-xhigh": "gemini-4-hydrogen-xhigh",
  fast: "gemini-4-hydrogen-medium",
  neon: "gemini-4-neon-high",
  "neon-low": "gemini-4-neon-low",
  "neon-medium": "gemini-4-neon-medium",
  "neon-high": "gemini-4-neon-high",
  "neon-xhigh": "gemini-4-neon-xhigh",
  carbon: "gemini-4-carbon-high",
  "carbon-low": "gemini-4-carbon-low",
  "carbon-medium": "gemini-4-carbon-medium",
  "carbon-high": "gemini-4-carbon-high",
  orchestrator: "gemini-pro-orchestrator-neon",
};

const ALLOWED_MODELS = new Set([
  "gemini-4-hydrogen-low",
  "gemini-4-hydrogen-medium",
  "gemini-4-hydrogen-high",
  "gemini-4-hydrogen-xhigh",
  "gemini-4-neon-low",
  "gemini-4-neon-medium",
  "gemini-4-neon-high",
  "gemini-4-neon-xhigh",
  "gemini-4-carbon-low",
  "gemini-4-carbon-medium",
  "gemini-4-carbon-high",
  "gemini-pro-orchestrator-neon",
  "gemini-pro-orchestrator",
]);

const BANNED_MODEL_PATTERNS = [
  /flash[-_]?lite/i,
  /3\.5[-_]?flash/i,
  /3\.8[-_]?flash/i,
  /argon/i,
  /sonnet-4-6/i,
  /opus-4-6/i,
  /gpt-oss/i,
];

const DEFAULT_MODEL = "gemini-4-hydrogen-high";

// Hard-blocked paths that can NEVER be targeted as a workspace
const FORBIDDEN_PATH_PREFIXES = [
  path.join(HOME, ".ssh"),
  path.join(HOME, ".aws"),
  path.join(HOME, ".gnupg"),
  path.join(HOME, "Library", "Keychains"),
  "/etc",
  "/System",
  "/private/etc",
  "/usr",
  "/bin",
  "/sbin",
];

// Built-in default workspace aliases (only existing directories are activated)
const BUILTIN_WORKSPACES = {
  station: process.env.STATION_WORKSPACE || path.resolve(__dirname, "..", ".."),
};

// Prompt-level risk detectors (forces Plan -> explicit confirm_danger approval)
const DANGER_PATTERNS = [
  { id: "destructive_rm", re: /\brm\s+-[a-zA-Z]*r[a-zA-Z]*f\b|\brm\s+-rf\b|\bshred\b|\bmkfs\b|\bdd\s+if=/i, reason: "Destructive file deletion command" },
  { id: "git_force_push", re: /\bgit\s+push\b[^\n]*(--force|-f\b|--force-with-lease)/i, reason: "Force git push" },
  { id: "git_destructive_reset", re: /\bgit\s+(reset\s+--hard|clean\s+-[a-zA-Z]*f|branch\s+-D)\b/i, reason: "Destructive git reset/clean/branch delete" },
  { id: "privilege_escalation", re: /\bsudo\b|\bchmod\s+777\b|\bchown\s+-R\b/i, reason: "Privilege escalation or insecure permissions" },
  { id: "service_destruction", re: /\blaunchctl\s+(unload|remove|bootout)\b|\bsystemctl\s+(stop|disable)\b/i, reason: "System service stop/removal" },
  { id: "secrets_or_env", re: /(?:^|[\s/`'"])\.env(?:\.[a-z0-9_-]+)?\b|\bid_rsa\b|\bkeychain\b|security\s+find-|oauth_state\.json|device\.token|station\.token/i, reason: "Access or modification of secrets / .env / credentials" },
  { id: "pipe_to_shell", re: /\b(curl|wget)\b[^\n|]*\|\s*(sh|bash|zsh)\b/i, reason: "Piping remote script into shell" },
  { id: "db_drop", re: /\b(DROP\s+TABLE|DROP\s+DATABASE|TRUNCATE\s+TABLE)\b/i, reason: "Destructive database operation" },
  { id: "prod_deploy", re: /\b(firebase\s+deploy|vercel\s+--prod|npm\s+publish|wrangler\s+deploy)\b/i, reason: "Production deployment or package publish" },
];

// Mechanical `agy --settings` permission deny lists
const HARD_DENY_RULES = [
  `read_file(${path.join(HOME, ".ssh")})`,
  `write_file(${path.join(HOME, ".ssh")})`,
  `read_file(${path.join(HOME, ".aws")})`,
  `write_file(${path.join(HOME, ".aws")})`,
  `read_file(${path.join(HOME, ".gnupg")})`,
  `write_file(${path.join(HOME, ".gnupg")})`,
  `read_file(${path.join(HOME, "Library", "Keychains")})`,
  `write_file(${path.join(HOME, "Library", "Keychains")})`,
  "command(sudo)",
  "command(security)",
  "command(regex:(^|[;&|]\\s*)rm\\s+-[a-zA-Z]*r[a-zA-Z]*f\\s+(/|~|\\$HOME|\\*))",
];

const DEFAULT_GUARD_DENY_RULES = [
  "command(rm -rf)",
  "command(regex:git\\s+push\\s+.*(--force|-f)\\b)",
  "command(git reset --hard)",
  "command(git clean -fd)",
  "command(chmod 777)",
  "command(launchctl unload)",
  "command(launchctl remove)",
  "command(launchctl bootout)",
];

function scrubSecrets(text) {
  return String(text || "")
    .replace(/\b(sk-[A-Za-z0-9_-]{20,}|AIza[0-9A-Za-z_-]{30,}|ghp_[A-Za-z0-9]{25,}|gho_[A-Za-z0-9]{25,}|psd_[a-f0-9]{32,}|xox[baprs]-[A-Za-z0-9-]{20,})\b/g, "[REDACTED_SECRET]")
    .replace(/(Bearer\s+)[A-Za-z0-9._~+/=-]{20,}/gi, "$1[REDACTED_TOKEN]")
    .replace(/(ANTIGRAVITY_CSRF_TOKEN|FIREBASE_TOKEN|API_KEY|CLIENT_SECRET|ACCESS_TOKEN|REFRESH_TOKEN)\s*[:=]\s*['"]?[^\s'"]{8,}['"]?/gi, "$1=[REDACTED]");
}

function classifyPromptRisk(prompt) {
  const text = String(prompt || "");
  const matches = [];
  for (const rule of DANGER_PATTERNS) {
    if (rule.re.test(text)) {
      matches.push({ id: rule.id, reason: rule.reason });
    }
  }
  return {
    flagged: matches.length > 0,
    flags: matches,
  };
}

function resolveModel(requested) {
  if (!requested || typeof requested !== "string" || !requested.trim()) {
    return { ok: true, model: DEFAULT_MODEL };
  }
  const raw = requested.trim();
  const normalized = MODEL_ALIASES[raw.toLowerCase()] || raw;
  for (const pat of BANNED_MODEL_PATTERNS) {
    if (pat.test(normalized)) {
      return {
        ok: false,
        error: `Model '${raw}' is blocked by Elemental Router v3.1 policy. Use gemini-4-hydrogen-high (default), gemini-4-neon-high, or gemini-4-carbon-high.`,
      };
    }
  }
  if (!ALLOWED_MODELS.has(normalized)) {
    return {
      ok: false,
      error: `Unsupported model '${raw}'. Allowed: hydrogen, neon, carbon, or exact Gemini 4 model IDs (${[...ALLOWED_MODELS].join(", ")}).`,
    };
  }
  return { ok: true, model: normalized };
}

function isPidAlive(pid) {
  if (!pid || typeof pid !== "number" || pid <= 0) return false;
  try {
    process.kill(pid, 0);
    return true;
  } catch {
    return false;
  }
}

function safeRealpath(p) {
  try {
    return fs.realpathSync(p);
  } catch {
    return null;
  }
}

function isSubpath(candidate, root) {
  const rel = path.relative(root, candidate);
  return rel === "" || (!rel.startsWith("..") && !path.isAbsolute(rel));
}

function truncateText(str, maxChars) {
  const s = String(str || "");
  if (s.length <= maxChars) return s;
  return s.slice(0, maxChars) + `\n...[truncated ${s.length - maxChars} chars]`;
}

export function createAntigravityBridge({
  stateDir,
  logWire = () => {},
  scrubEgressText = (t) => String(t || ""),
  agyBin = process.env.AGY_BIN || DEFAULT_AGY_BIN,
} = {}) {
  const jobsDir = path.join(stateDir, "ag_jobs");
  const workspacesConfigPath = path.join(stateDir, "ag_workspaces.json");
  fs.mkdirSync(jobsDir, { recursive: true, mode: 0o700 });

  const jobs = new Map(); // job_id -> job record
  const activeChildren = new Map(); // job_id -> { child, timer }

  function sanitizeOut(text) {
    return scrubEgressText(scrubSecrets(text));
  }

  function resolveAgyBinary() {
    if (fs.existsSync(agyBin)) return agyBin;
    if (fs.existsSync(DEFAULT_AGY_BIN)) return DEFAULT_AGY_BIN;
    return "agy";
  }

  function loadWorkspaceWhitelist() {
    const map = new Map(); // alias -> realpath
    const addEntry = (alias, rawPath) => {
      if (!rawPath || typeof rawPath !== "string") return;
      const expanded = rawPath.startsWith("~/") ? path.join(HOME, rawPath.slice(2)) : rawPath;
      const rp = safeRealpath(expanded);
      if (!rp) return;
      try {
        if (!fs.statSync(rp).isDirectory()) return;
      } catch {
        return;
      }
      if (FORBIDDEN_PATH_PREFIXES.some((f) => isSubpath(rp, f))) return;
      map.set(String(alias).toLowerCase(), rp);
    };

    for (const [alias, p] of Object.entries(BUILTIN_WORKSPACES)) {
      addEntry(alias, p);
    }

    // Optional env override/additions: AG_WORKSPACES="/path/one:/path/two"
    if (process.env.AG_WORKSPACES) {
      for (const p of process.env.AG_WORKSPACES.split(":").map((s) => s.trim()).filter(Boolean)) {
        addEntry(path.basename(p).toLowerCase().replace(/\s+/g, "-"), p);
      }
    }

    // Optional JSON config file in STATE_DIR/ag_workspaces.json
    if (fs.existsSync(workspacesConfigPath)) {
      try {
        const parsed = JSON.parse(fs.readFileSync(workspacesConfigPath, "utf8"));
        if (Array.isArray(parsed)) {
          for (const p of parsed) {
            if (typeof p === "string") {
              addEntry(path.basename(p).toLowerCase().replace(/\s+/g, "-"), p);
            }
          }
        } else if (parsed && typeof parsed === "object") {
          for (const [k, v] of Object.entries(parsed)) {
            if (typeof v === "string") addEntry(k, v);
          }
        }
      } catch (e) {
        logWire({ dir: "EVENT", event: "ag_workspaces_config_error", error: e.message });
      }
    }

    return map;
  }

  function resolveWorkspace(requested) {
    const whitelist = loadWorkspaceWhitelist();
    if (whitelist.size === 0) {
      return { ok: false, error: "No valid whitelisted workspaces found on host." };
    }

    const reqStr = String(requested || "station").trim();
    const aliasHit = whitelist.get(reqStr.toLowerCase()) || (reqStr.toLowerCase() === "default" ? whitelist.get("station") : null);
    if (aliasHit) {
      return { ok: true, workspace: aliasHit, alias: reqStr.toLowerCase(), whitelist };
    }

    // Support "<alias>/<subpath>" shorthand (e.g. "station/mobile/mcp-gateway")
    const slashIdx = reqStr.indexOf("/");
    if (slashIdx > 0 && !reqStr.startsWith("/") && !reqStr.startsWith("~")) {
      const prefix = reqStr.slice(0, slashIdx).toLowerCase();
      const rest = reqStr.slice(slashIdx + 1);
      const baseRoot = whitelist.get(prefix);
      if (baseRoot) {
        const candidate = safeRealpath(path.join(baseRoot, rest));
        if (candidate && isSubpath(candidate, baseRoot) && fs.statSync(candidate).isDirectory()) {
          return { ok: true, workspace: candidate, alias: prefix, whitelist };
        }
      }
    }

    const expanded = reqStr.startsWith("~/") ? path.join(HOME, reqStr.slice(2)) : reqStr;
    const candidate = safeRealpath(expanded);
    if (!candidate) {
      return {
        ok: false,
        error: `Workspace '${reqStr}' does not exist. Allowed aliases: ${[...whitelist.keys()].join(", ")}.`,
      };
    }

    try {
      if (!fs.statSync(candidate).isDirectory()) {
        return { ok: false, error: `Workspace '${reqStr}' is not a directory.` };
      }
    } catch {
      return { ok: false, error: `Workspace '${reqStr}' is not accessible.` };
    }

    if (FORBIDDEN_PATH_PREFIXES.some((f) => isSubpath(candidate, f))) {
      return { ok: false, error: `Safety Gate: workspace '${candidate}' is inside a forbidden system/secrets directory.` };
    }

    for (const [alias, root] of whitelist.entries()) {
      if (isSubpath(candidate, root)) {
        return { ok: true, workspace: candidate, alias, whitelist };
      }
    }

    return {
      ok: false,
      error: `Safety Gate: workspace '${candidate}' is outside the allowed whitelist. Allowed roots: ${[...whitelist.entries()].map(([k, v]) => `${k}=${v}`).join(", ")}. Add new roots in ${workspacesConfigPath}.`,
    };
  }

  function jobMetaPath(jobId) {
    return path.join(jobsDir, `${jobId}.json`);
  }

  function jobLogPath(jobId) {
    return path.join(jobsDir, `${jobId}.jsonl`);
  }

  function saveJob(job) {
    job.updated_at = new Date().toISOString();
    const p = jobMetaPath(job.job_id);
    const tmp = `${p}.tmp`;
    fs.writeFileSync(
      tmp,
      JSON.stringify(job, (k, v) => (k.startsWith("_") ? undefined : v), 2),
      { mode: 0o600 }
    );
    fs.renameSync(tmp, p);
  }

  function appendJobLog(jobId, objOrLine) {
    const line = typeof objOrLine === "string" ? objOrLine : JSON.stringify(objOrLine);
    fs.appendFile(jobLogPath(jobId), line.endsWith("\n") ? line : line + "\n", () => {});
  }

  function pushEvent(job, ev) {
    job.recent_events.push({ ts: new Date().toISOString(), ...ev });
    if (job.recent_events.length > MAX_RECENT_EVENTS) {
      job.recent_events.splice(0, job.recent_events.length - MAX_RECENT_EVENTS);
    }
  }

  function pruneOldJobs() {
    const all = [...jobs.values()].sort((a, b) => (b.updated_at || "").localeCompare(a.updated_at || ""));
    if (all.length <= MAX_PERSISTED_JOBS) return;
    for (const j of all.slice(MAX_PERSISTED_JOBS)) {
      if (j.status === "running" || j.status === "waiting_approval") continue;
      jobs.delete(j.job_id);
      try { fs.unlinkSync(jobMetaPath(j.job_id)); } catch {}
      try { fs.unlinkSync(jobLogPath(j.job_id)); } catch {}
    }
  }

  function loadPersistedJobs() {
    try {
      const files = fs.readdirSync(jobsDir).filter((f) => f.endsWith(".json"));
      for (const f of files) {
        try {
          const rec = JSON.parse(fs.readFileSync(path.join(jobsDir, f), "utf8"));
          if (!rec || !rec.job_id) continue;
          if (rec.status === "running" && !isPidAlive(rec.pid)) {
            rec.status = "error";
            rec.error = "Gateway restarted while job was running. Dispatch with resume_job_id to continue this conversation.";
            rec.finished_at = new Date().toISOString();
            rec.pid = null;
            saveJob(rec);
          }
          jobs.set(rec.job_id, rec);
        } catch {}
      }
      pruneOldJobs();
    } catch {}
  }

  loadPersistedJobs();

  function runningJobsCount() {
    let n = 0;
    for (const j of jobs.values()) {
      if (j.status === "running") n++;
    }
    return n;
  }

  function buildSettingsJson({ effectiveMode, confirmDanger }) {
    const deny = [...HARD_DENY_RULES];
    if (!confirmDanger) {
      deny.push(...DEFAULT_GUARD_DENY_RULES);
    }
    if (effectiveMode === "plan" || effectiveMode === "read_only") {
      deny.push("write_file(*)");
    }
    return JSON.stringify({ permissions: { deny } });
  }

  function buildChildEnv() {
    const env = { ...process.env };
    // Strip parent Antigravity session env vars if gateway was started from inside an agent shell
    delete env.ANTIGRAVITY_AGENT;
    delete env.ANTIGRAVITY_CONVERSATION_ID;
    delete env.ANTIGRAVITY_TRAJECTORY_ID;
    delete env.ANTIGRAVITY_SOURCE_METADATA;
    const neededPaths = [
      path.join(HOME, ".local", "bin"),
      path.dirname(process.execPath),
      "/opt/homebrew/bin",
      "/usr/local/bin",
      "/usr/bin",
      "/bin",
    ];
    const currentParts = String(env.PATH || "").split(":").filter(Boolean);
    const merged = [...new Set([...neededPaths, ...currentParts])];
    env.PATH = merged.join(":");
    env.HOME = HOME;
    return env;
  }

  function handleStreamLine(job, rawLine, source = "stdout") {
    const line = rawLine.trim();
    if (!line) return;
    appendJobLog(job.job_id, { ts: new Date().toISOString(), src: source, raw: line });

    if (source === "stderr") {
      const clean = sanitizeOut(line).slice(0, 300);
      if (clean && !clean.startsWith("warning:")) {
        pushEvent(job, { type: "stderr", text: clean });
      }
      return;
    }

    let parsed = null;
    try {
      parsed = JSON.parse(line);
    } catch {
      const clean = sanitizeOut(line).slice(0, 300);
      if (clean) pushEvent(job, { type: "notice", text: clean });
      return;
    }

    if (parsed.conversation_id && !job.conversation_id) {
      job.conversation_id = parsed.conversation_id;
    }

    if (parsed.event === "init") {
      const init = parsed.init || {};
      if (parsed.conversation_id) job.conversation_id = parsed.conversation_id;
      pushEvent(job, {
        type: "init",
        model: init.model || job.model,
        permission_mode: init.permission_mode,
      });
      saveJob(job);
      return;
    }

    if (parsed.event === "step_update") {
      const su = parsed.step_update || {};
      if (su.conversation_id && !job.conversation_id) job.conversation_id = su.conversation_id;

      if (su.step_type === "agent_response" && typeof su.text_delta === "string") {
        job._stream_response = (job._stream_response || "") + su.text_delta;
        if (su.state === "DONE") {
          const snippet = sanitizeOut(job._stream_response.trim()).slice(-280);
          if (snippet) pushEvent(job, { type: "response_chunk", text: snippet });
          saveJob(job);
        }
        return;
      }

      if (su.step_type === "tool") {
        const ti = su.tool_info || {};
        const toolName = su.tool_name || ti.name || "tool";
        if (su.state === "ACTIVE") {
          let summary = "";
          const p = ti.parameters || {};
          if (p.CommandLine) summary = sanitizeOut(String(p.CommandLine)).slice(0, 140);
          else if (p.Path || p.TargetFile || p.AbsolutePath) summary = String(p.Path || p.TargetFile || p.AbsolutePath);
          else if (p.Query) summary = String(p.Query).slice(0, 120);
          pushEvent(job, { type: "tool_start", tool: toolName, detail: summary });
          saveJob(job);
        } else if (su.state === "ERROR") {
          const errMsg = sanitizeOut(ti.error?.message || "tool error").slice(0, 220);
          pushEvent(job, { type: "tool_error", tool: toolName, error: errMsg });
          saveJob(job);
        } else if (su.state === "DONE") {
          pushEvent(job, {
            type: "tool_done",
            tool: toolName,
            duration_s: typeof su.duration_seconds === "number" ? Number(su.duration_seconds.toFixed(2)) : undefined,
          });
          saveJob(job);
        }
      }
      return;
    }

    if (parsed.event === "result") {
      const res = parsed.result || {};
      if (res.conversation_id) job.conversation_id = res.conversation_id;
      job._result_event = res;
      if (typeof res.response === "string" && res.response.trim()) {
        job.response_text = sanitizeOut(res.response.trim()).slice(0, MAX_RESPONSE_CHARS);
      } else if (job._stream_response && job._stream_response.trim()) {
        job.response_text = sanitizeOut(job._stream_response.trim()).slice(0, MAX_RESPONSE_CHARS);
      }
      if (Array.isArray(res.denied_actions) && res.denied_actions.length > 0) {
        job.denied_actions = res.denied_actions;
      }
      if (res.usage) job.usage = res.usage;
      if (typeof res.duration_seconds === "number") {
        job.duration_seconds = Number(res.duration_seconds.toFixed(2));
      }
      pushEvent(job, {
        type: "result",
        status: res.status || "UNKNOWN",
        num_turns: res.num_turns,
        denied_actions: res.denied_actions?.length || 0,
      });
      saveJob(job);
    }
  }

  function spawnAgyRun(job, { effectiveMode, promptText, model, resumeConversationId, confirmDanger, timeoutSec, phase }) {
    const bin = resolveAgyBinary();
    const cliMode = effectiveMode === "plan" || effectiveMode === "read_only" ? "plan" : "auto";
    const settingsJson = buildSettingsJson({ effectiveMode, confirmDanger });

    const args = [
      "--model",
      model,
      "--mode",
      cliMode,
      "--output-format",
      "stream-json",
      "--print-timeout",
      `${timeoutSec}s`,
      "--settings",
      settingsJson,
    ];

    if (job.sandbox !== false) {
      args.push("--sandbox");
    }

    if (resumeConversationId) {
      args.push("--resume", resumeConversationId);
    }

    // Attach prompt safely using -p=... so leading dashes in prompt can never be parsed as flags
    args.push(`-p=${promptText}`);

    job.status = "running";
    job.phase = phase;
    job.effective_mode = effectiveMode;
    job.model = model;
    job.error = null;
    job.denied_actions = [];
    job._stream_response = "";
    job._result_event = null;
    job.started_at = new Date().toISOString();
    job.finished_at = null;
    pushEvent(job, { type: "phase_start", phase, mode: effectiveMode, model, resumed: Boolean(resumeConversationId) });

    let child;
    try {
      child = spawn(bin, args, {
        cwd: job.workspace,
        env: buildChildEnv(),
        detached: true,
        stdio: ["ignore", "pipe", "pipe"],
      });
    } catch (e) {
      job.status = "error";
      job.error = `Failed to spawn agy (${bin}): ${e.message}`;
      job.finished_at = new Date().toISOString();
      saveJob(job);
      return { ok: false, error: job.error };
    }

    job.pid = child.pid;
    saveJob(job);
    logWire({
      dir: "EVENT",
      event: "ag_job_spawn",
      job_id: job.job_id,
      phase,
      mode: effectiveMode,
      model,
      workspace: job.workspace,
      pid: child.pid,
    });

    let stdoutBuf = "";
    let stderrBuf = "";

    child.stdout.on("data", (chunk) => {
      stdoutBuf += chunk.toString("utf8");
      let nl;
      while ((nl = stdoutBuf.indexOf("\n")) !== -1) {
        const line = stdoutBuf.slice(0, nl);
        stdoutBuf = stdoutBuf.slice(nl + 1);
        handleStreamLine(job, line, "stdout");
      }
    });

    child.stderr.on("data", (chunk) => {
      stderrBuf += chunk.toString("utf8");
      let nl;
      while ((nl = stderrBuf.indexOf("\n")) !== -1) {
        const line = stderrBuf.slice(0, nl);
        stderrBuf = stderrBuf.slice(nl + 1);
        handleStreamLine(job, line, "stderr");
      }
    });

    const killTimer = setTimeout(() => {
      if (job.status !== "running") return;
      job._timed_out = true;
      pushEvent(job, { type: "timeout", detail: `Exceeded ${timeoutSec}s watchdog limit; sending SIGTERM` });
      saveJob(job);
      try { process.kill(-child.pid, "SIGTERM"); } catch {}
      setTimeout(() => {
        try { process.kill(-child.pid, "SIGKILL"); } catch {}
      }, 3000);
    }, (timeoutSec + 30) * 1000);

    activeChildren.set(job.job_id, { child, timer: killTimer });

    child.on("error", (err) => {
      clearTimeout(killTimer);
      activeChildren.delete(job.job_id);
      if (job.status === "cancelled") return;
      job.status = "error";
      job.pid = null;
      job.error = sanitizeOut(`Process error: ${err.message}`);
      job.finished_at = new Date().toISOString();
      saveJob(job);
    });

    child.on("close", (code, signal) => {
      clearTimeout(killTimer);
      activeChildren.delete(job.job_id);
      if (stdoutBuf.trim()) handleStreamLine(job, stdoutBuf, "stdout");
      if (stderrBuf.trim()) handleStreamLine(job, stderrBuf, "stderr");

      job.pid = null;
      job.finished_at = new Date().toISOString();

      if (!job.response_text && job._stream_response && job._stream_response.trim()) {
        job.response_text = sanitizeOut(job._stream_response.trim()).slice(0, MAX_RESPONSE_CHARS);
      }

      if (job.status === "cancelled") {
        saveJob(job);
        return;
      }

      const resEv = job._result_event;
      const elapsed = job.started_at
        ? Number(((Date.now() - Date.parse(job.started_at)) / 1000).toFixed(2))
        : null;
      if (!job.duration_seconds && elapsed !== null) job.duration_seconds = elapsed;

      if (job._timed_out) {
        job.status = "error";
        job.error = `Job timed out after ${timeoutSec}s.`;
      } else if (code !== 0 && !resEv) {
        job.status = "error";
        job.error = `agy exited with code=${code} signal=${signal || "none"}. Check recent_events for details.`;
      } else if (resEv && resEv.status && resEv.status !== "SUCCESS") {
        job.status = "error";
        job.error = `Antigravity returned status=${resEv.status}.`;
      } else if (effectiveMode === "plan") {
        // 2-phase gate: hold plan for explicit user review & ag_approve
        job.plan_response = job.response_text || "(Plan produced empty text)";
        job.status = "waiting_approval";
        pushEvent(job, { type: "awaiting_approval", detail: "Plan complete; waiting for ag_approve(approve|reject)." });
      } else if (Array.isArray(job.denied_actions) && job.denied_actions.length > 0) {
        job.status = "waiting_approval";
        job.safety = {
          ...(job.safety || {}),
          requires_danger_confirm: true,
          denied_actions_note: `Blocked actions: ${job.denied_actions.map((d) => d.display_name || d.action).join(", ")}`,
        };
        pushEvent(job, {
          type: "awaiting_approval",
          detail: "One or more actions were blocked by permission rules; review and approve or adjust prompt.",
        });
      } else {
        job.status = "done";
      }

      job.runs.push({
        phase,
        mode: effectiveMode,
        model,
        exit_code: code,
        signal: signal || null,
        finished_at: job.finished_at,
        duration_seconds: job.duration_seconds,
      });

      // Clean transient private fields before saving
      delete job._stream_response;
      delete job._result_event;
      delete job._timed_out;

      saveJob(job);
      pruneOldJobs();
      logWire({
        dir: "EVENT",
        event: "ag_job_finish",
        job_id: job.job_id,
        status: job.status,
        phase,
        code,
        duration_s: job.duration_seconds,
      });
    });

    return { ok: true };
  }

  function runGit(workspace, args) {
    try {
      return {
        ok: true,
        out: execFileSync("git", args, {
          cwd: workspace,
          timeout: 5000,
          maxBuffer: 2 * 1024 * 1024,
          encoding: "utf8",
          stdio: ["ignore", "pipe", "pipe"],
        }),
      };
    } catch (e) {
      return { ok: false, error: e.stderr ? String(e.stderr).trim() : e.message };
    }
  }

  function getGitSummary(workspace, { includePatch = true, maxChars = 6000 } = {}) {
    const inside = runGit(workspace, ["rev-parse", "--is-inside-work-tree"]);
    if (!inside.ok || inside.out.trim() !== "true") {
      return { is_git_repo: false };
    }
    const branch = runGit(workspace, ["rev-parse", "--abbrev-ref", "HEAD"]);
    const status = runGit(workspace, ["status", "--short"]);
    const diffStat = runGit(workspace, ["diff", "--stat"]);
    const stagedStat = runGit(workspace, ["diff", "--cached", "--stat"]);

    const summary = {
      is_git_repo: true,
      branch: branch.ok ? branch.out.trim() : "unknown",
      status_short: status.ok ? truncateText(sanitizeOut(status.out.trim()), 2000) : "",
      diff_stat: diffStat.ok ? truncateText(sanitizeOut(diffStat.out.trim()), 2000) : "",
      staged_stat: stagedStat.ok ? truncateText(sanitizeOut(stagedStat.out.trim()), 1000) : "",
    };

    if (includePatch) {
      const diff = runGit(workspace, ["diff", "--no-color"]);
      summary.diff_preview = diff.ok ? truncateText(sanitizeOut(diff.out.trim()), maxChars) : "";
    }
    return summary;
  }

  function nextStepHint(job) {
    if (job.status === "running") {
      return `Job is running (${job.phase}). Wait 10-20s and call ag_status(job_id="${job.job_id}").`;
    }
    if (job.status === "waiting_approval") {
      const dangerHint = job.safety?.requires_danger_confirm
        ? " Safety Gate flagged risky operations: get EXPLICIT user confirmation before passing confirm_danger=true."
        : "";
      return `Plan/gate ready for review. Summarize the plan for the user; if they approve, call ag_approve(job_id="${job.job_id}", decision="approve").${dangerHint}`;
    }
    if (job.status === "done") {
      return `Completed. Call ag_get_diff(job_id="${job.job_id}") to inspect full output and git diff.`;
    }
    if (job.status === "error") {
      return `Job ended with error: ${job.error || "unknown"}. Inspect recent_events or dispatch a follow-up with resume_job_id="${job.job_id}".`;
    }
    return `Job status: ${job.status}.`;
  }

  // ---- MCP Tool Handlers ----

  function handleDispatch(args = {}) {
    const prompt = String(args.prompt || "").trim();
    if (!prompt) {
      return { ok: false, error: "prompt is required." };
    }
    if (prompt.length > 20_000) {
      return { ok: false, error: "prompt exceeds 20,000 character limit." };
    }

    if (runningJobsCount() >= MAX_CONCURRENT_JOBS) {
      const activeIds = [...jobs.values()].filter((j) => j.status === "running").map((j) => j.job_id);
      return {
        ok: false,
        error: `Concurrency limit reached (${MAX_CONCURRENT_JOBS} running jobs: ${activeIds.join(", ")}). Wait for one to finish or call ag_cancel.`,
      };
    }

    // Optional resume from previous job
    let parentJob = null;
    if (args.resume_job_id) {
      parentJob = jobs.get(String(args.resume_job_id).trim());
      if (!parentJob) {
        return { ok: false, error: `resume_job_id '${args.resume_job_id}' not found.` };
      }
      if (!parentJob.conversation_id) {
        return { ok: false, error: `Parent job '${parentJob.job_id}' has no conversation_id yet and cannot be resumed.` };
      }
    }

    const wsRes = resolveWorkspace(args.workspace || parentJob?.workspace || "station");
    if (!wsRes.ok) return { ok: false, error: wsRes.error };

    const modelRes = resolveModel(args.model);
    if (!modelRes.ok) return { ok: false, error: modelRes.error };

    const requestedMode = ["plan", "auto", "read_only"].includes(args.mode) ? args.mode : "plan";
    const timeoutSec = Math.min(MAX_TIMEOUT_SEC, Math.max(30, Number(args.timeout_sec) || DEFAULT_TIMEOUT_SEC));

    const risk = classifyPromptRisk(prompt);
    let effectiveMode = requestedMode;
    let downgraded = false;
    if (risk.flagged && requestedMode === "auto") {
      effectiveMode = "plan";
      downgraded = true;
    }

    const jobId = `ag_${crypto.randomBytes(5).toString("hex")}`;
    const job = {
      job_id: jobId,
      parent_job_id: parentJob ? parentJob.job_id : null,
      status: "running",
      phase: effectiveMode === "plan" ? "plan" : effectiveMode === "read_only" ? "read_only" : "execute",
      requested_mode: requestedMode,
      effective_mode: effectiveMode,
      model: modelRes.model,
      sandbox: true,
      workspace: wsRes.workspace,
      workspace_alias: wsRes.alias,
      prompt: sanitizeOut(prompt),
      conversation_id: parentJob ? parentJob.conversation_id : null,
      pid: null,
      created_at: new Date().toISOString(),
      started_at: null,
      updated_at: new Date().toISOString(),
      finished_at: null,
      duration_seconds: null,
      safety: {
        flagged: risk.flagged,
        flags: risk.flags,
        downgraded_to_plan: downgraded,
        requires_danger_confirm: risk.flagged,
      },
      plan_response: null,
      response_text: "",
      denied_actions: [],
      error: null,
      usage: null,
      recent_events: [],
      runs: [],
    };

    jobs.set(jobId, job);

    const wrappedPrompt =
      effectiveMode === "read_only"
        ? `[READ-ONLY AUDIT MODE — DO NOT MODIFY FILES]\n\n${prompt}`
        : effectiveMode === "plan"
          ? `[PLANNING PHASE — DO NOT MODIFY FILES YET. Produce a concise, concrete step-by-step plan listing files to touch, commands to run, and risks. Execution will happen only after user approval.]\n\n${prompt}`
          : prompt;

    const spawned = spawnAgyRun(job, {
      effectiveMode,
      promptText: wrappedPrompt,
      model: modelRes.model,
      resumeConversationId: job.conversation_id,
      confirmDanger: false,
      timeoutSec,
      phase: job.phase,
    });

    if (!spawned.ok) return { ok: false, error: spawned.error, job_id: jobId };

    return {
      ok: true,
      job_id: jobId,
      status: job.status,
      phase: job.phase,
      workspace: job.workspace,
      requested_mode: requestedMode,
      effective_mode: effectiveMode,
      model: job.model,
      sandbox: job.sandbox,
      safety: job.safety,
      next_step: nextStepHint(job),
    };
  }

  function handleStatus(args = {}) {
    const jobId = String(args.job_id || "").trim();
    const job = jobs.get(jobId);
    if (!job) {
      return { ok: false, error: `Job '${jobId}' not found. Call ag_list_jobs to see recent jobs.` };
    }
    const tail = Math.min(MAX_RECENT_EVENTS, Math.max(1, Number(args.tail_events) || 12));
    const elapsedSec =
      job.status === "running" && job.started_at
        ? Number(((Date.now() - Date.parse(job.started_at)) / 1000).toFixed(1))
        : job.duration_seconds;

    const livePreview =
      job.status === "running" && job._stream_response
        ? sanitizeOut(job._stream_response.trim()).slice(-1500)
        : truncateText(job.response_text || job.plan_response || "", 3000);

    return {
      ok: true,
      job_id: job.job_id,
      status: job.status,
      phase: job.phase,
      workspace: job.workspace,
      model: job.model,
      effective_mode: job.effective_mode,
      conversation_id: job.conversation_id,
      elapsed_sec: elapsedSec,
      safety: job.safety,
      denied_actions: job.denied_actions,
      error: job.error,
      recent_events: job.recent_events.slice(-tail),
      response_preview: livePreview,
      usage: job.usage,
      next_step: nextStepHint(job),
    };
  }

  function handleGetDiff(args = {}) {
    const jobId = String(args.job_id || "").trim();
    const job = jobs.get(jobId);
    if (!job) {
      return { ok: false, error: `Job '${jobId}' not found.` };
    }
    const includePatch = args.include_patch !== false;
    const maxChars = Math.min(12_000, Math.max(500, Number(args.max_chars) || 6000));
    const git = getGitSummary(job.workspace, { includePatch, maxChars });

    return {
      ok: true,
      job_id: job.job_id,
      status: job.status,
      phase: job.phase,
      workspace: job.workspace,
      model: job.model,
      conversation_id: job.conversation_id,
      duration_seconds: job.duration_seconds,
      safety: job.safety,
      plan_response: job.plan_response ? truncateText(job.plan_response, 4000) : null,
      response: truncateText(job.response_text || "", maxChars),
      git,
      next_step: nextStepHint(job),
    };
  }

  function handleApprove(args = {}) {
    const jobId = String(args.job_id || "").trim();
    const decision = String(args.decision || "").trim().toLowerCase();
    const job = jobs.get(jobId);
    if (!job) {
      return { ok: false, error: `Job '${jobId}' not found.` };
    }
    if (!["approve", "reject"].includes(decision)) {
      return { ok: false, error: "decision must be 'approve' or 'reject'." };
    }
    if (job.status !== "waiting_approval") {
      return {
        ok: false,
        error: `Job '${jobId}' is in status '${job.status}' (not 'waiting_approval').`,
      };
    }

    if (decision === "reject") {
      job.status = "rejected";
      job.finished_at = new Date().toISOString();
      pushEvent(job, { type: "rejected", note: sanitizeOut(args.note || "").slice(0, 300) });
      saveJob(job);
      return {
        ok: true,
        job_id: job.job_id,
        status: job.status,
        message: "Job rejected; no changes were executed.",
      };
    }

    // decision === "approve"
    if (runningJobsCount() >= MAX_CONCURRENT_JOBS) {
      return {
        ok: false,
        error: `Concurrency limit reached (${MAX_CONCURRENT_JOBS} running jobs). Try again when a slot frees up.`,
      };
    }

    const confirmDanger = Boolean(args.confirm_danger);
    if (job.safety?.requires_danger_confirm && !confirmDanger) {
      return {
        ok: false,
        error: `Safety Gate: job '${jobId}' has flagged risks (${(job.safety.flags || []).map((f) => f.id).join(", ") || job.safety.denied_actions_note || "danger"}). Ask the user for explicit confirmation, then call ag_approve with confirm_danger: true.`,
        safety: job.safety,
      };
    }

    if (!job.conversation_id) {
      return {
        ok: false,
        error: `Job '${jobId}' has no conversation_id from the planning phase; cannot resume cleanly.`,
      };
    }

    const modelRes = args.model ? resolveModel(args.model) : { ok: true, model: job.model };
    if (!modelRes.ok) return { ok: false, error: modelRes.error };

    const note = String(args.note || "").trim();
    const execPrompt = note
      ? `Approved by user. Execute the agreed plan now with the following additional instruction:\n${note}\n\nVerify your changes (syntax/tests) and summarize files modified.`
      : "Approved by user. Execute the agreed plan now, run relevant syntax/unit checks to verify, and return a concise summary of changes.";

    const timeoutSec = Math.min(MAX_TIMEOUT_SEC, Math.max(30, Number(args.timeout_sec) || DEFAULT_TIMEOUT_SEC));
    pushEvent(job, {
      type: "approved",
      confirm_danger: confirmDanger,
      model: modelRes.model,
      note: sanitizeOut(note).slice(0, 200),
    });

    const spawned = spawnAgyRun(job, {
      effectiveMode: "auto",
      promptText: execPrompt,
      model: modelRes.model,
      resumeConversationId: job.conversation_id,
      confirmDanger,
      timeoutSec,
      phase: "execute",
    });

    if (!spawned.ok) return { ok: false, error: spawned.error, job_id: job.job_id };

    return {
      ok: true,
      job_id: job.job_id,
      status: job.status,
      phase: job.phase,
      model: job.model,
      conversation_id: job.conversation_id,
      confirm_danger: confirmDanger,
      next_step: nextStepHint(job),
    };
  }

  function handleCancel(args = {}) {
    const jobId = String(args.job_id || "").trim();
    const job = jobs.get(jobId);
    if (!job) {
      return { ok: false, error: `Job '${jobId}' not found.` };
    }
    const active = activeChildren.get(jobId);
    if (job.status !== "running" && !active) {
      return { ok: true, job_id: jobId, status: job.status, message: "Job is already not running." };
    }
    job.status = "cancelled";
    job.finished_at = new Date().toISOString();
    pushEvent(job, { type: "cancelled", detail: "Cancelled by user via ag_cancel." });

    const pid = active?.child?.pid || job.pid;
    if (active) {
      clearTimeout(active.timer);
      activeChildren.delete(jobId);
    }
    if (pid) {
      try { process.kill(-pid, "SIGTERM"); } catch {
        try { process.kill(pid, "SIGTERM"); } catch {}
      }
      setTimeout(() => {
        try { process.kill(-pid, "SIGKILL"); } catch {}
      }, 2500);
    }
    job.pid = null;
    saveJob(job);
    return { ok: true, job_id: jobId, status: "cancelled", killed_pid: pid || null };
  }

  function handleListJobs(args = {}) {
    const limit = Math.min(30, Math.max(1, Number(args.limit) || 10));
    const filter = args.status_filter ? String(args.status_filter).trim().toLowerCase() : null;
    const whitelist = loadWorkspaceWhitelist();

    let list = [...jobs.values()].sort((a, b) => (b.updated_at || "").localeCompare(a.updated_at || ""));
    if (filter) list = list.filter((j) => j.status === filter);

    return {
      ok: true,
      running_count: runningJobsCount(),
      max_concurrent: MAX_CONCURRENT_JOBS,
      allowed_workspaces: Object.fromEntries(whitelist.entries()),
      workspaces_config_path: workspacesConfigPath,
      jobs: list.slice(0, limit).map((j) => ({
        job_id: j.job_id,
        status: j.status,
        phase: j.phase,
        workspace_alias: j.workspace_alias,
        workspace: j.workspace,
        model: j.model,
        prompt_preview: truncateText(j.prompt, 120),
        updated_at: j.updated_at,
        duration_seconds: j.duration_seconds,
        risk_flagged: Boolean(j.safety?.flagged),
      })),
    };
  }

  const tools = [
    {
      name: "ag_dispatch_task",
      description:
        "Dispatch an asynchronous Antigravity coding/ops task on the user's Mac. Returns a job_id in <1s (never blocks). Default mode='plan' runs read-only analysis and pauses in waiting_approval until ag_approve is called; mode='read_only' runs read-only Q&A/audits directly to done; mode='auto' executes immediately inside the terminal sandbox unless Safety Gate flags dangerous ops and downgrades it to plan.",
      annotations: { title: "Antigravity Dispatch Task", readOnlyHint: false },
      inputSchema: {
        type: "object",
        properties: {
          prompt: { type: "string", description: "Clear high-level task or question for Antigravity." },
          workspace: {
            type: "string",
            description: "Workspace alias (e.g. 'station' or any alias configured via AG_WORKSPACES / ag_workspaces.json) or whitelisted absolute path. Defaults to 'station'.",
          },
          mode: {
            type: "string",
            enum: ["plan", "read_only", "auto"],
            description: "Execution mode: 'plan' (default, read-only plan -> wait for ag_approve), 'read_only' (pure investigation -> done), or 'auto' (direct sandboxed edits/tests).",
          },
          model: {
            type: "string",
            description: "Gemini 4 model or alias: 'hydrogen' (default fast builder), 'neon' (complex architecture/strategy), or 'carbon' (heavy audit).",
          },
          resume_job_id: {
            type: "string",
            description: "Optional prior job_id to continue in the same Antigravity conversation context.",
          },
          timeout_sec: {
            type: "number",
            description: "Optional timeout in seconds (30-1800, default 600).",
          },
        },
        required: ["prompt"],
      },
    },
    {
      name: "ag_status",
      description:
        "Check the live status of an Antigravity job (running, waiting_approval, done, error, cancelled, rejected), recent tool steps, elapsed time, and latest response preview.",
      annotations: { title: "Antigravity Job Status", readOnlyHint: true },
      inputSchema: {
        type: "object",
        properties: {
          job_id: { type: "string", description: "The job_id returned by ag_dispatch_task." },
          tail_events: { type: "number", description: "How many recent events to return (1-30, default 12)." },
        },
        required: ["job_id"],
      },
    },
    {
      name: "ag_get_diff",
      description:
        "Retrieve the full final response (and plan if any) of an Antigravity job along with deterministic git status, diff --stat, and truncated git diff preview from the workspace.",
      annotations: { title: "Antigravity Job Diff & Output", readOnlyHint: true },
      inputSchema: {
        type: "object",
        properties: {
          job_id: { type: "string", description: "The job_id to inspect." },
          include_patch: { type: "boolean", description: "Include truncated git diff patch (default true)." },
          max_chars: { type: "number", description: "Max characters for response and diff preview (default 6000)." },
        },
        required: ["job_id"],
      },
    },
    {
      name: "ag_approve",
      description:
        "Approve or reject an Antigravity job in waiting_approval state. On approve, resumes the exact conversation in sandboxed execution mode and returns immediately with status='running'. NEVER set confirm_danger=true without explicit user confirmation in chat.",
      annotations: { title: "Antigravity Approve/Reject Job", readOnlyHint: false },
      inputSchema: {
        type: "object",
        properties: {
          job_id: { type: "string", description: "The waiting_approval job_id." },
          decision: { type: "string", enum: ["approve", "reject"], description: "'approve' to execute the plan, or 'reject' to discard." },
          note: { type: "string", description: "Optional user edits or extra guidance to pass to execution." },
          confirm_danger: {
            type: "boolean",
            description: "Set true ONLY if Safety Gate flagged risks AND the user explicitly confirmed the risky action.",
          },
          model: {
            type: "string",
            description: "Optional model override for the execution phase (e.g. plan on 'neon', execute on 'hydrogen').",
          },
        },
        required: ["job_id", "decision"],
      },
    },
    {
      name: "ag_cancel",
      description: "Immediately stop a running Antigravity job (kills its process group).",
      annotations: { title: "Antigravity Cancel Job", readOnlyHint: false },
      inputSchema: {
        type: "object",
        properties: {
          job_id: { type: "string", description: "The running job_id to terminate." },
        },
        required: ["job_id"],
      },
    },
    {
      name: "ag_list_jobs",
      description: "List recent Antigravity jobs, active concurrency count, and whitelisted workspace aliases/paths on the Mac.",
      annotations: { title: "Antigravity List Jobs & Workspaces", readOnlyHint: true },
      inputSchema: {
        type: "object",
        properties: {
          limit: { type: "number", description: "Max jobs to return (1-30, default 10)." },
          status_filter: {
            type: "string",
            enum: ["running", "waiting_approval", "done", "error", "cancelled", "rejected"],
            description: "Optional filter by job status.",
          },
        },
      },
    },
  ];

  async function dispatch(name, args) {
    switch (name) {
      case "ag_dispatch_task":
        return handleDispatch(args);
      case "ag_status":
        return handleStatus(args);
      case "ag_get_diff":
        return handleGetDiff(args);
      case "ag_approve":
        return handleApprove(args);
      case "ag_cancel":
        return handleCancel(args);
      case "ag_list_jobs":
        return handleListJobs(args);
      default:
        return null;
    }
  }

  function getHealthSummary() {
    const whitelist = loadWorkspaceWhitelist();
    return {
      agy_bin: resolveAgyBinary(),
      agy_ready: fs.existsSync(resolveAgyBinary()),
      running_jobs: runningJobsCount(),
      waiting_approval: [...jobs.values()].filter((j) => j.status === "waiting_approval").length,
      total_jobs: jobs.size,
      workspaces: [...whitelist.keys()],
    };
  }

  return {
    tools,
    dispatch,
    getHealthSummary,
  };
}
