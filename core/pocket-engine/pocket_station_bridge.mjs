#!/usr/bin/env node
/**
 * Zero-dependency Pocket Station HTTP Bridge (Termux/Linux).
 *
 * Exposes on 127.0.0.1:19829:
 *   GET  /health   -> { ok, cookies_ready, cookies_path, api_key_ready, model, uptime_sec }
 *   POST /generate -> { prompt, system, max_tokens } -> { ok, text, provider, latency_ms }
 *
 * Primary free backend: reads Google/Gemini cookies strictly READ-ONLY from
 * POCKET_STATION_COOKIES_PATH (default ~/.station/pocket-station-cookies.json)
 * and calls Gemini Web StreamGenerate (Temporary Chat, 0 MB Chrome RAM).
 * Automatic fallback: if cookies are missing/expired and GEMINI_API_KEY is set,
 * calls Gemini REST API (GEMINI_MODEL or gemini-2.5-flash).
 */
import crypto from "node:crypto";
import fs from "node:fs";
import http from "node:http";
import os from "node:os";
import path from "node:path";

const HOST = process.env.POCKET_STATION_HOST || "127.0.0.1";
const PORT = Number(process.env.POCKET_STATION_PORT || 19829);
const DEFAULT_COOKIES_PATH = path.join(
  os.homedir(),
  ".station",
  "pocket-station-cookies.json"
);
const HYDROGEN_MODEL_ID = "fbb127bbb056c959";
const SESSION_TTL_MS = 35 * 60 * 1000;
const USER_AGENT =
  "Mozilla/5.0 (Linux; Android 14; Pixel 8) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/134.0.0.0 Mobile Safari/537.36";

const KEEP_COOKIE_NAMES = new Set([
  "__Secure-1PSID",
  "__Secure-1PSIDTS",
  "__Secure-1PSIDCC",
  "__Secure-3PSID",
  "__Secure-3PSIDTS",
  "__Secure-3PSIDCC",
  "__Secure-OSID",
  "OSID",
  "SID",
  "HSID",
  "SSID",
  "APISID",
  "SAPISID",
  "__Secure-1PAPISID",
  "__Secure-3PAPISID",
  "SIDCC",
  "NID",
  "AEC",
  "SEARCH_SAMESITE",
]);

const STARTED_AT = Date.now();
let cachedSession = null;

function getCookiesPath() {
  return (process.env.POCKET_STATION_COOKIES_PATH || DEFAULT_COOKIES_PATH).trim();
}

function getGeminiApiKey() {
  return (process.env.GEMINI_API_KEY || "").trim();
}

function getGeminiModel() {
  return (process.env.GEMINI_MODEL || "gemini-2.5-flash").trim();
}

/** Read-only cookie loader — NEVER mutates or writes POCKET_STATION_COOKIES_PATH. */
function loadCookiesReadOnly(cookiePath = getCookiesPath()) {
  try {
    if (!cookiePath || !fs.existsSync(cookiePath)) return null;
    const raw = fs.readFileSync(cookiePath, "utf8");
    const parsed = JSON.parse(raw);
    const jar = {};

    const acceptEntry = (name, value, domain = "") => {
      if (!name || !value || typeof value !== "string") return;
      if (!KEEP_COOKIE_NAMES.has(name)) return;
      if (!(name in jar) || domain === "gemini.google.com") {
        jar[name] = value;
      }
    };

    if (Array.isArray(parsed)) {
      for (const item of parsed) {
        if (item && typeof item === "object") {
          acceptEntry(item.name, item.value, String(item.domain || ""));
        }
      }
    } else if (parsed && typeof parsed === "object") {
      const list = Array.isArray(parsed.cookies)
        ? parsed.cookies
        : Array.isArray(parsed.jar)
        ? parsed.jar
        : null;
      if (list) {
        for (const item of list) {
          if (item && typeof item === "object") {
            acceptEntry(item.name, item.value, String(item.domain || ""));
          }
        }
      } else {
        const mapObj =
          parsed.cookies && typeof parsed.cookies === "object" && !Array.isArray(parsed.cookies)
            ? parsed.cookies
            : parsed;
        // Support compact Pocket Station format: {psid, psidts, psidcc, extra: {...}}
        const aliasMap = {
          psid: "__Secure-1PSID",
          psidts: "__Secure-1PSIDTS",
          psidcc: "__Secure-1PSIDCC",
        };
        for (const [k, v] of Object.entries(mapObj)) {
          if (typeof v === "string") {
            acceptEntry(aliasMap[k] || k, v, "");
          } else if (v && typeof v === "object" && typeof v.value === "string") {
            acceptEntry(aliasMap[k] || k, v.value, String(v.domain || ""));
          } else if (k === "extra" && v && typeof v === "object") {
            for (const [ek, ev] of Object.entries(v)) {
              if (typeof ev === "string") acceptEntry(ek, ev, "");
            }
          }
        }
      }
    }

    return jar["__Secure-1PSID"] ? jar : null;
  } catch {
    return null;
  }
}

function formatCookieHeader(jar) {
  return Object.entries(jar)
    .map(([k, v]) => `${k}=${v}`)
    .join("; ");
}

function parseGeminiStreamResponse(rawText) {
  const cleaned = String(rawText || "").replace(/^\)\]\}'\s*/, "");
  let bestText = "";
  let lastErrCode = null;
  for (const rawLine of cleaned.split(/\r?\n/)) {
    const line = rawLine.trim();
    if (!line.startsWith("[")) continue;
    let outer;
    try {
      outer = JSON.parse(line);
    } catch {
      continue;
    }
    if (!Array.isArray(outer)) continue;
    for (const part of outer) {
      if (!Array.isArray(part)) continue;
      try {
        const errNode = part?.[5]?.[2]?.[0]?.[1]?.[0];
        if (typeof errNode === "number") lastErrCode = errNode;
      } catch {
        // ignore
      }
      const innerStr = part.length > 2 ? part[2] : null;
      if (typeof innerStr !== "string" || !innerStr) continue;
      let innerObj;
      try {
        innerObj = JSON.parse(innerStr);
      } catch {
        continue;
      }
      const candidates = Array.isArray(innerObj) && innerObj.length > 4 ? innerObj[4] : null;
      if (!Array.isArray(candidates)) continue;
      for (const cand of candidates) {
        if (!Array.isArray(cand) || cand.length < 2) continue;
        const textArr = cand[1];
        if (Array.isArray(textArr) && textArr.length > 0 && typeof textArr[0] === "string") {
          const ct = textArr[0].trim();
          if (ct.length >= bestText.length) bestText = ct;
        }
      }
    }
  }
  if (!bestText && lastErrCode !== null) {
    throw new Error(`Gemini Web error code ${lastErrCode}`);
  }
  return bestText;
}

async function initGeminiWebSession(forceFresh = false) {
  if (!forceFresh && cachedSession && Date.now() - cachedSession.initializedAt < SESSION_TTL_MS) {
    return cachedSession;
  }
  const jar = loadCookiesReadOnly();
  if (!jar) {
    throw new Error("Pocket Station cookies missing or lacking __Secure-1PSID");
  }
  const resp = await fetch("https://gemini.google.com/app", {
    method: "GET",
    headers: {
      "User-Agent": USER_AGENT,
      Cookie: formatCookieHeader(jar),
      Accept: "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8",
      "Accept-Language": "en-US,en;q=0.9",
    },
    redirect: "follow",
  });
  if (!resp.ok) {
    throw new Error(`Gemini Web init HTTP ${resp.status}`);
  }
  const html = await resp.text();
  const at = html.match(/"SNlM0e":"([^"]+)"/)?.[1] || "";
  if (!at) {
    throw new Error("Gemini Web cookies expired (missing SNlM0e)");
  }
  cachedSession = {
    accessToken: at,
    buildLabel: html.match(/"cfb2h":"([^"]+)"/)?.[1] || "",
    sessionId: html.match(/"FdrFJe":"([^"]+)"/)?.[1] || "",
    language: html.match(/"TuX5cc":"([^"]+)"/)?.[1] || "en",
    reqId: 10000 + Math.floor(Math.random() * 89999),
    cookies: jar,
    initializedAt: Date.now(),
  };
  return cachedSession;
}

async function generateViaCookies(prompt, system = "") {
  const fullPrompt = system ? `${system}\n\n${prompt}` : prompt;
  let lastErr = null;
  for (let attempt = 0; attempt < 2; attempt += 1) {
    try {
      const sess = await initGeminiWebSession(attempt > 0);
      const reqId = sess.reqId;
      sess.reqId += 100000;
      const reqUuid = crypto.randomUUID().toUpperCase();

      const inner = new Array(81).fill(null);
      inner[0] = [fullPrompt, 0, null, null, null, null, 0];
      inner[1] = [sess.language || "en"];
      inner[2] = ["", "", "", null, null, null, null, null, null, ""];
      inner[6] = [1];
      inner[7] = 1;
      inner[10] = 1;
      inner[11] = 0;
      inner[17] = [[0]];
      inner[18] = 0;
      inner[27] = 1;
      inner[30] = [4];
      inner[41] = [1];
      inner[45] = 1; // Temporary chat
      inner[53] = 0;
      inner[59] = reqUuid;
      inner[61] = [];
      inner[68] = 1;
      inner[79] = 1; // Hydrogen fast mode
      inner[80] = 1;

      const q = new URLSearchParams({
        hl: sess.language || "en",
        _reqid: String(reqId),
        rt: "c",
      });
      if (sess.buildLabel) q.set("bl", sess.buildLabel);
      if (sess.sessionId) q.set("f.sid", sess.sessionId);

      const form = new URLSearchParams({
        at: sess.accessToken,
        "f.req": JSON.stringify([null, JSON.stringify(inner)]),
      });

      const url = `https://gemini.google.com/_/BardChatUi/data/assistant.lamda.BardFrontendService/StreamGenerate?${q.toString()}`;
      const resp = await fetch(url, {
        method: "POST",
        headers: {
          "User-Agent": USER_AGENT,
          Cookie: formatCookieHeader(sess.cookies),
          "Content-Type": "application/x-www-form-urlencoded;charset=utf-8",
          Origin: "https://gemini.google.com",
          Referer: "https://gemini.google.com/",
          "X-Same-Domain": "1",
          "x-goog-ext-525005358-jspb": JSON.stringify([reqUuid, 1]),
          "x-goog-ext-525001261-jspb": JSON.stringify([
            1,
            null,
            null,
            null,
            HYDROGEN_MODEL_ID,
            null,
            null,
            0,
            [4],
          ]),
        },
        body: form.toString(),
      });
      if (!resp.ok) {
        throw new Error(`StreamGenerate HTTP ${resp.status}`);
      }
      const raw = await resp.text();
      const text = parseGeminiStreamResponse(raw);
      if (!text) {
        throw new Error("Empty Gemini Web response");
      }
      return { text, provider: "pocket-station:cookies" };
    } catch (err) {
      lastErr = err;
      cachedSession = null;
    }
  }
  throw lastErr || new Error("Gemini Web cookie generation failed");
}

async function generateViaGeminiApi(prompt, system = "", maxTokens = 800) {
  const apiKey = getGeminiApiKey();
  if (!apiKey) {
    throw new Error("GEMINI_API_KEY not configured");
  }
  const model = getGeminiModel();
  const body = {
    contents: [{ role: "user", parts: [{ text: prompt }] }],
    generationConfig: {
      temperature: 0.7,
      maxOutputTokens: Math.max(64, Math.min(Number(maxTokens) || 800, 8192)),
    },
  };
  if (system) {
    body.systemInstruction = { parts: [{ text: system }] };
  }
  const url = `https://generativelanguage.googleapis.com/v1beta/models/${encodeURIComponent(
    model
  )}:generateContent?key=${encodeURIComponent(apiKey)}`;
  const resp = await fetch(url, {
    method: "POST",
    headers: { "Content-Type": "application/json" },
    body: JSON.stringify(body),
  });
  const data = await resp.json().catch(() => ({}));
  if (!resp.ok) {
    const msg = data?.error?.message || `Gemini API HTTP ${resp.status}`;
    throw new Error(msg);
  }
  const parts = data?.candidates?.[0]?.content?.parts || [];
  const text = parts
    .map((p) => (typeof p?.text === "string" ? p.text : ""))
    .join("")
    .trim();
  if (!text) {
    throw new Error("Empty Gemini API response");
  }
  return { text, provider: `pocket-station:gemini-api:${model}` };
}

function sendJson(res, status, obj) {
  const payload = Buffer.from(JSON.stringify(obj), "utf8");
  res.writeHead(status, {
    "Content-Type": "application/json; charset=utf-8",
    "Cache-Control": "no-store",
    "Content-Length": String(payload.length),
  });
  res.end(payload);
}

function readJsonBody(req, limitBytes = 2 * 1024 * 1024) {
  return new Promise((resolve, reject) => {
    const chunks = [];
    let total = 0;
    req.on("data", (chunk) => {
      total += chunk.length;
      if (total > limitBytes) {
        reject(new Error("Request body too large"));
        req.destroy();
        return;
      }
      chunks.push(chunk);
    });
    req.on("end", () => {
      try {
        const raw = Buffer.concat(chunks).toString("utf8");
        resolve(raw ? JSON.parse(raw) : {});
      } catch {
        reject(new Error("Invalid JSON body"));
      }
    });
    req.on("error", reject);
  });
}

const server = http.createServer(async (req, res) => {
  const reqUrl = new URL(req.url || "/", `http://${HOST}:${PORT}`);
  if (req.method === "GET" && reqUrl.pathname === "/health") {
    const cookiesPath = getCookiesPath();
    const cookiesReady = Boolean(loadCookiesReadOnly(cookiesPath));
    const apiKeyReady = Boolean(getGeminiApiKey());
    sendJson(res, 200, {
      ok: cookiesReady || apiKeyReady,
      cookies_ready: cookiesReady,
      cookies_path: cookiesPath,
      api_key_ready: apiKeyReady,
      model: getGeminiModel(),
      uptime_sec: Math.round((Date.now() - STARTED_AT) / 1000),
    });
    return;
  }

  if (req.method === "POST" && reqUrl.pathname === "/generate") {
    const t0 = Date.now();
    let body;
    try {
      body = await readJsonBody(req);
    } catch (err) {
      sendJson(res, 400, {
        ok: false,
        text: "",
        provider: "pocket-station",
        latency_ms: Date.now() - t0,
        error: String(err?.message || err),
      });
      return;
    }
    const prompt = String(body?.prompt || "").trim();
    const system = String(body?.system || "").trim();
    const maxTokens = Number(body?.max_tokens || 800);
    if (!prompt) {
      sendJson(res, 400, {
        ok: false,
        text: "",
        provider: "pocket-station",
        latency_ms: Date.now() - t0,
        error: "prompt is required",
      });
      return;
    }

    let cookieErr = null;
    if (loadCookiesReadOnly()) {
      try {
        const out = await generateViaCookies(prompt, system);
        sendJson(res, 200, {
          ok: true,
          text: out.text,
          provider: out.provider,
          latency_ms: Date.now() - t0,
        });
        return;
      } catch (err) {
        cookieErr = err;
      }
    }

    if (getGeminiApiKey()) {
      try {
        const out = await generateViaGeminiApi(prompt, system, maxTokens);
        sendJson(res, 200, {
          ok: true,
          text: out.text,
          provider: out.provider,
          latency_ms: Date.now() - t0,
        });
        return;
      } catch (apiErr) {
        const combined = cookieErr
          ? `cookies: ${cookieErr.message}; api: ${apiErr.message}`
          : apiErr.message;
        sendJson(res, 502, {
          ok: false,
          text: "",
          provider: "pocket-station",
          latency_ms: Date.now() - t0,
          error: combined,
        });
        return;
      }
    }

    sendJson(res, 502, {
      ok: false,
      text: "",
      provider: "pocket-station",
      latency_ms: Date.now() - t0,
      error: cookieErr
        ? cookieErr.message
        : "Neither pocket-station cookies nor GEMINI_API_KEY available",
    });
    return;
  }

  sendJson(res, 404, { ok: false, error: "Not found" });
});

server.listen(PORT, HOST, () => {
  console.log(`Pocket Station Bridge listening on http://${HOST}:${PORT}`);
});

for (const sig of ["SIGINT", "SIGTERM"]) {
  process.on(sig, () => {
    server.close(() => process.exit(0));
  });
}
