import crypto from 'node:crypto';
import fs from 'node:fs';
import https from 'node:https';
import path from 'node:path';
import zlib from 'node:zlib';

const USER_AGENT =
  (process.env.POCKET_USER_AGENT || '').trim() ||
  (process.platform === 'darwin'
    ? 'Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/158.0.0.0 Safari/537.36'
    : 'Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/158.0.0.0 Safari/537.36');
const DEFAULT_PUSH_ID = 'feeds/mcudyrk2a4khkz';
const SESSION_MAX_AGE_MS = 40 * 60 * 1000;
const COOKIE_ROTATE_INTERVAL_MS = 9 * 60 * 1000;

function getCookiesFile(): string {
  return (
    (process.env.POCKET_STATION_COOKIES_PATH || '').trim() ||
    path.join(process.cwd(), 'data', 'pocket-station-cookies.json')
  );
}

function isReadOnlyCookies(): boolean {
  return process.env.POCKET_STATION_READONLY_COOKIES === '1';
}

// NOTE: Do NOT use keepAlive:true against gemini.google.com StreamGenerate on Node 24/ARM64:
// Google GFE stalls/hangs reused HTTP/1.1 keep-alive sockets after chunked streaming (~18-25s timeouts),
// whereas fresh TLS sockets (`agent: false`) finish consistently in ~4-8s with zero hangs.

export type PocketStationModel =
  | 'hydrogen'
  | 'neon'
  | 'auto'
  | 'gemini-flash-lite'
  | 'gemini-flash'
  | 'gemini-pro';

interface StoredCookies {
  psid: string;
  psidts?: string;
  psidcc?: string;
  extra?: Record<string, string>;
  updatedAt: number;
}

interface ActiveSession {
  mode: 'authenticated' | 'guest';
  accessToken: string;
  buildLabel: string;
  sessionId: string;
  pushId: string;
  language: string;
  clientUuid: string;
  reqId: number;
  cookies: Map<string, string>;
  initializedAt: number;
  lastRotatedAt: number;
}

export interface PocketStationResult {
  text: string;
  provider: string;
  mode: 'authenticated' | 'guest';
  latencyMs: number;
  inputTokens: number;
  outputTokens: number;
  estimatedCostUsd: 0;
}

export interface PocketStationDiagnostics {
  enabled: boolean;
  ready: boolean;
  mode: 'authenticated' | 'guest' | 'uninitialized';
  hasSavedCookies: boolean;
  calls: number;
  errors: number;
  avgLatencyMs: number;
  lastLatencyMs: number | null;
  lastRotatedAt: number | null;
  lastError: string | null;
  inCooldown: boolean;
  cooldownReason: string | null;
}

let activeSession: ActiveSession | null = null;
let initPromise: Promise<ActiveSession> | null = null;
let rotateTimer: ReturnType<typeof setInterval> | null = null;
let totalCalls = 0;
let totalErrors = 0;
let totalLatencyMs = 0;
let lastLatencyMs: number | null = null;
let lastError: string | null = null;
let cooldownUntil = 0;
let cooldownReason: string | null = null;

// Google Gemini Web stalls parallel StreamGenerate calls on a single Google account!
// Strictly serialize to 1 in-flight generation per account; concurrency is handled
// by batching multiple prompts into a single call (or across separate worker accounts).
const MAX_CONCURRENT_POCKET_GEN = Math.min(Math.max(Number(process.env.POCKET_MAX_CONCURRENT || 1), 1), 4);
let activePocketGens = 0;
const pocketWaiters: Array<() => void> = [];

async function acquirePocketSlot(): Promise<() => void> {
  if (activePocketGens >= MAX_CONCURRENT_POCKET_GEN) {
    await new Promise<void>((resolve) => pocketWaiters.push(resolve));
  }
  activePocketGens++;
  let released = false;
  return () => {
    if (released) return;
    released = true;
    activePocketGens = Math.max(0, activePocketGens - 1);
    const next = pocketWaiters.shift();
    if (next) next();
  };
}

export function isPocketStationEnabled(): boolean {
  return process.env.POCKET_STATION_ENABLED === '1';
}

function loadSavedCookies(): StoredCookies | null {
  const envJson = (process.env.POCKET_STATION_COOKIES_JSON || '').trim();
  if (envJson) {
    try {
      const parsed = parsePocketCookieInput({ rawJson: envJson });
      if (parsed.psid.length > 10) {
        return {
          psid: parsed.psid,
          psidts: parsed.psidts,
          psidcc: parsed.psidcc,
          extra: parsed.extra,
          updatedAt: Date.now(),
        };
      }
    } catch {
      // ignore invalid inline cookie json
    }
  }
  const envPsid = (process.env.POCKET_STATION_1PSID || '').trim();
  const envPsidts = (process.env.POCKET_STATION_1PSIDTS || '').trim();
  if (envPsid.length > 10) {
    return { psid: envPsid, psidts: envPsidts || undefined, updatedAt: Date.now() };
  }
  try {
    const cookiesPath = getCookiesFile();
    if (!fs.existsSync(cookiesPath)) return null;
    const raw = JSON.parse(fs.readFileSync(cookiesPath, 'utf8')) as Partial<StoredCookies>;
    if (typeof raw.psid === 'string' && raw.psid.trim().length > 10) {
      return {
        psid: raw.psid.trim(),
        psidts: typeof raw.psidts === 'string' && raw.psidts.trim() ? raw.psidts.trim() : undefined,
        psidcc: typeof raw.psidcc === 'string' && raw.psidcc.trim() ? raw.psidcc.trim() : undefined,
        extra:
          raw.extra && typeof raw.extra === 'object' ? (raw.extra as Record<string, string>) : undefined,
        updatedAt: typeof raw.updatedAt === 'number' ? raw.updatedAt : Date.now(),
      };
    }
  } catch {
    // ignore corrupt cookie file
  }
  return null;
}

const ALLOWLIST_EXTRA_COOKIES = new Set([
  '__Secure-1PSIDCC',
  '__Secure-3PSID',
  '__Secure-3PSIDTS',
  '__Secure-3PSIDCC',
  '__Secure-OSID',
  'OSID',
  'SID',
  'HSID',
  'SSID',
  'APISID',
  'SAPISID',
  '__Secure-1PAPISID',
  '__Secure-3PAPISID',
  'SIDCC',
  'NID',
  'AEC',
  'SEARCH_SAMESITE',
]);

/**
 * Parses either:
 * 1. A browser Cookie-Editor JSON export array: `[{"name":"__Secure-1PSID","value":"..."}, ...]`
 * 2. A raw `Cookie:` header string: `__Secure-1PSID=...; __Secure-1PSIDTS=...`
 * 3. Direct `{ psid, psidts }` values.
 */
export function parsePocketCookieInput(params: {
  rawJson?: string;
  psid?: string;
  psidts?: string;
}): { psid: string; psidts?: string; psidcc?: string; extra?: Record<string, string> } {
  const raw = (params.rawJson || '').trim();
  const extra: Record<string, string> = {};
  let psid = (params.psid || '').trim();
  let psidts = (params.psidts || '').trim();
  let psidcc = '';

  if (raw) {
    if (raw.startsWith('[') || raw.startsWith('{')) {
      const parsed = JSON.parse(raw) as
        | Array<{ name?: string; value?: string }>
        | Record<string, string>;
      if (Array.isArray(parsed)) {
        for (const item of parsed) {
          const k = (item?.name || '').trim();
          const v = (item?.value || '').trim();
          if (!k || !v) continue;
          if (k === '__Secure-1PSID') psid = v;
          else if (k === '__Secure-1PSIDTS') psidts = v;
          else if (k === '__Secure-1PSIDCC') psidcc = v;
          else if (ALLOWLIST_EXTRA_COOKIES.has(k)) extra[k] = v;
        }
      } else if (parsed && typeof parsed === 'object') {
        for (const [k, v] of Object.entries(parsed)) {
          if (typeof v !== 'string' || !v.trim()) continue;
          if (k === '__Secure-1PSID' || k === 'psid') psid = v.trim();
          else if (k === '__Secure-1PSIDTS' || k === 'psidts') psidts = v.trim();
          else if (k === '__Secure-1PSIDCC' || k === 'psidcc') psidcc = v.trim();
          else if (ALLOWLIST_EXTRA_COOKIES.has(k)) extra[k] = v.trim();
        }
      }
    } else if (raw.includes('=')) {
      for (const seg of raw.split(';')) {
        const eq = seg.indexOf('=');
        if (eq <= 0) continue;
        const k = seg.slice(0, eq).trim();
        const v = seg.slice(eq + 1).trim();
        if (!k || !v) continue;
        if (k === '__Secure-1PSID') psid = v;
        else if (k === '__Secure-1PSIDTS') psidts = v;
        else if (k === '__Secure-1PSIDCC') psidcc = v;
        else if (ALLOWLIST_EXTRA_COOKIES.has(k)) extra[k] = v;
      }
    }
  }

  return {
    psid,
    psidts: psidts || undefined,
    psidcc: psidcc || undefined,
    extra: Object.keys(extra).length > 0 ? extra : undefined,
  };
}

export function savePocketStationCookies(params: {
  rawJson?: string;
  psid?: string;
  psidts?: string;
}): void {
  const parsed = parsePocketCookieInput(params);
  const cleanPsid = parsed.psid.trim();
  const cleanPsidts = (parsed.psidts || '').trim();
  const cookiesPath = getCookiesFile();
  fs.mkdirSync(path.dirname(cookiesPath), { recursive: true });
  if (!cleanPsid) {
    if (fs.existsSync(cookiesPath)) fs.rmSync(cookiesPath, { force: true });
    activeSession = null;
    cooldownUntil = 0;
    cooldownReason = null;
    return;
  }
  const payload: StoredCookies = {
    psid: cleanPsid,
    psidts: cleanPsidts || undefined,
    psidcc: parsed.psidcc || undefined,
    extra: parsed.extra,
    updatedAt: Date.now(),
  };
  fs.writeFileSync(cookiesPath, JSON.stringify(payload, null, 2), { mode: 0o600 });
  try {
    fs.chmodSync(cookiesPath, 0o600);
  } catch {
    // ignore on platforms without posix chmod
  }
  // Reset live session so next call immediately uses the new cookies
  activeSession = null;
  cooldownUntil = 0;
  cooldownReason = null;
  lastError = null;
}

function captureSetCookies(headers: Record<string, string | string[] | undefined>, jar: Map<string, string>) {
  const raw = headers['set-cookie'];
  if (!raw) return;
  const list = Array.isArray(raw) ? raw : [raw];
  for (const item of list) {
    const first = item.split(';')[0] || '';
    const eq = first.indexOf('=');
    if (eq > 0) {
      const k = first.slice(0, eq).trim();
      const v = first.slice(eq + 1).trim();
      if (k && v) jar.set(k, v);
    }
  }
}

function formatCookieHeader(jar: Map<string, string>): string {
  return [...jar.entries()].map(([k, v]) => `${k}=${v}`).join('; ');
}

function httpsRequest(
  urlStr: string,
  jar: Map<string, string>,
  opts: {
    method?: string;
    headers?: Record<string, string>;
    body?: Buffer | string;
    timeoutMs?: number;
  } = {},
  redirects = 4
): Promise<{ status: number; headers: Record<string, string | string[] | undefined>; text: string }> {
  return new Promise((resolve, reject) => {
    const u = new URL(urlStr);
    const bodyBuf =
      opts.body !== undefined
        ? Buffer.isBuffer(opts.body)
          ? opts.body
          : Buffer.from(opts.body, 'utf8')
        : undefined;

    const headers: Record<string, string> = {
      'User-Agent': USER_AGENT,
      'Accept-Encoding': 'gzip, deflate',
      ...(jar.size > 0 ? { Cookie: formatCookieHeader(jar) } : {}),
      ...(bodyBuf ? { 'Content-Length': String(bodyBuf.length) } : {}),
      ...(opts.headers || {}),
    };

    let settled = false;
    const totalTimeoutMs = opts.timeoutMs ?? 20_000;
    const finishResolve = (val: {
      status: number;
      headers: Record<string, string | string[] | undefined>;
      text: string;
    }) => {
      if (settled) return;
      settled = true;
      clearTimeout(hardTimer);
      resolve(val);
    };
    const finishReject = (err: unknown) => {
      if (settled) return;
      settled = true;
      clearTimeout(hardTimer);
      reject(err);
    };

    const req = https.request(
      {
        hostname: u.hostname,
        port: u.port || 443,
        path: u.pathname + u.search,
        method: opts.method || 'GET',
        headers,
        agent: false,
        maxHeaderSize: 131_072, // Google Gemini sends >16 KB CSP/cookie headers
      },
      (res) => {
        captureSetCookies(res.headers, jar);
        const status = res.statusCode || 0;
        if ([301, 302, 303, 307, 308].includes(status) && res.headers.location && redirects > 0) {
          res.resume();
          const nextUrl = new URL(res.headers.location, urlStr).toString();
          clearTimeout(hardTimer);
          settled = true;
          resolve(httpsRequest(nextUrl, jar, { method: 'GET', timeoutMs: opts.timeoutMs }, redirects - 1));
          return;
        }
        const chunks: Buffer[] = [];
        let stream: NodeJS.ReadableStream = res;
        const enc = (res.headers['content-encoding'] || '').toString().toLowerCase();
        if (enc === 'gzip') stream = res.pipe(zlib.createGunzip());
        else if (enc === 'deflate') stream = res.pipe(zlib.createInflate());
        else if (enc === 'br') stream = res.pipe(zlib.createBrotliDecompress());

        stream.on('data', (c: Buffer) => chunks.push(Buffer.isBuffer(c) ? c : Buffer.from(c)));
        stream.on('end', () => {
          finishResolve({ status, headers: res.headers, text: Buffer.concat(chunks).toString('utf8') });
        });
        stream.on('error', finishReject);
      }
    );
    // Hard wall-clock deadline guarantees streaming thinking chunks can NEVER stall a customer for 40+ seconds!
    const hardTimer = setTimeout(() => {
      req.destroy(new Error(`Pocket Station total timeout (${totalTimeoutMs}ms)`));
    }, totalTimeoutMs);
    req.on('error', finishReject);
    req.setTimeout(totalTimeoutMs, () => {
      req.destroy(new Error(`Pocket Station HTTP timeout (${totalTimeoutMs}ms)`));
    });
    if (bodyBuf) req.write(bodyBuf);
    req.end();
  });
}

async function rotateCookiesIfNeeded(session: ActiveSession): Promise<void> {
  if (session.mode !== 'authenticated' || isReadOnlyCookies()) return;
  if (Date.now() - session.lastRotatedAt < COOKIE_ROTATE_INTERVAL_MS) return;
  try {
    const res = await httpsRequest(
      'https://accounts.google.com/RotateCookies',
      session.cookies,
      {
        method: 'POST',
        headers: {
          'Content-Type': 'application/json',
          Origin: 'https://accounts.google.com',
        },
        body: '[000,"-0000000000000000000"]',
        timeoutMs: 10_000,
      },
      0
    );
    if (res.status === 200) {
      session.lastRotatedAt = Date.now();
      const prev = loadSavedCookies();
      const psid = session.cookies.get('__Secure-1PSID') || prev?.psid;
      const psidts = session.cookies.get('__Secure-1PSIDTS') || prev?.psidts;
      const psidcc = session.cookies.get('__Secure-1PSIDCC') || prev?.psidcc;
      const mergedExtra: Record<string, string> = { ...(prev?.extra || {}) };
      for (const k of ALLOWLIST_EXTRA_COOKIES) {
        const val = session.cookies.get(k);
        if (val) mergedExtra[k] = val;
      }
      if (psid && psidts && !isReadOnlyCookies()) {
        try {
          const cookiesPath = getCookiesFile();
          fs.mkdirSync(path.dirname(cookiesPath), { recursive: true });
          fs.writeFileSync(
            cookiesPath,
            JSON.stringify(
              {
                psid,
                psidts,
                ...(psidcc ? { psidcc } : {}),
                ...(Object.keys(mergedExtra).length > 0 ? { extra: mergedExtra } : {}),
                updatedAt: Date.now(),
              },
              null,
              2
            ),
            { mode: 0o600 }
          );
        } catch {
          // non-fatal
        }
      }
    }
  } catch {
    // non-fatal; next request will re-init if needed
  }
}

function ensureCookieRotationTimer() {
  if (
    rotateTimer ||
    isReadOnlyCookies() ||
    process.env.VITEST ||
    process.env.NODE_ENV === 'test'
  ) {
    return;
  }
  rotateTimer = setInterval(() => {
    if (activeSession && activeSession.mode === 'authenticated') {
      void rotateCookiesIfNeeded(activeSession);
    }
  }, COOKIE_ROTATE_INTERVAL_MS);
  rotateTimer.unref?.();
}

async function initSession(forceFresh = false): Promise<ActiveSession> {
  if (
    !forceFresh &&
    activeSession &&
    Date.now() - activeSession.initializedAt < SESSION_MAX_AGE_MS
  ) {
    return activeSession;
  }
  if (initPromise) return initPromise;

  initPromise = (async () => {
    const saved = loadSavedCookies();
    const jar = new Map<string, string>();

    // Always preflight google.com to pick up fresh consent/NID cookies
    try {
      await httpsRequest('https://www.google.com/', jar, { timeoutMs: 12_000 });
    } catch {
      // non-fatal
    }

    if (saved) {
      if (saved.extra) {
        for (const [k, v] of Object.entries(saved.extra)) {
          if (k && v) jar.set(k, v);
        }
      }
      jar.set('__Secure-1PSID', saved.psid);
      if (saved.psidts) jar.set('__Secure-1PSIDTS', saved.psidts);
      if (saved.psidcc) jar.set('__Secure-1PSIDCC', saved.psidcc);
    }

    let r1 = await httpsRequest('https://gemini.google.com/app', jar, { timeoutMs: 18_000 });
    if (r1.status !== 200) {
      throw new Error(`Gemini Web init HTTP ${r1.status}`);
    }

    let html = r1.text;
    let accessToken = (html.match(/"SNlM0e":"([^"]+)"/) || [])[1] || '';

    // CRITICAL RESILIENCE: If saved cookies existed but Google returned NO SNlM0e, those cookies expired!
    // Sending dead auth cookies on Guest StreamGenerate makes Google hang/400 — strip them and start a clean Guest jar!
    let activeJar = jar;
    if (saved && !accessToken) {
      const cleanJar = new Map<string, string>();
      try {
        await httpsRequest('https://www.google.com/', cleanJar, { timeoutMs: 12_000 });
      } catch {
        // non-fatal
      }
      const rGuest = await httpsRequest('https://gemini.google.com/app', cleanJar, { timeoutMs: 18_000 });
      if (rGuest.status === 200) {
        r1 = rGuest;
        html = rGuest.text;
        activeJar = cleanJar;
        accessToken = (html.match(/"SNlM0e":"([^"]+)"/) || [])[1] || '';
        lastError = 'Saved cookies expired — running in clean free Guest mode (re-paste cookies in /admin to re-auth)';
      }
    }

    const buildLabel = (html.match(/"cfb2h":"([^"]+)"/) || [])[1] || '';
    const sessionId = (html.match(/"FdrFJe":"([^"]+)"/) || [])[1] || '';
    const language = (html.match(/"TuX5cc":"([^"]+)"/) || [])[1] || 'en';
    const pushId = (html.match(/"qKIAYe":"([^"]+)"/) || [])[1] || DEFAULT_PUSH_ID;

    if (!buildLabel && !sessionId && !accessToken) {
      throw new Error('Gemini Web init returned no session tokens');
    }

    const mode: 'authenticated' | 'guest' = accessToken ? 'authenticated' : 'guest';
    const session: ActiveSession = {
      mode,
      accessToken,
      buildLabel,
      sessionId,
      pushId,
      language,
      clientUuid: crypto.randomUUID().toUpperCase(),
      reqId: Math.floor(10_000 + Math.random() * 89_999),
      cookies: activeJar,
      initializedAt: Date.now(),
      lastRotatedAt: Date.now(),
    };
    activeSession = session;
    ensureCookieRotationTimer();
    return session;
  })().finally(() => {
    initPromise = null;
  });

  return initPromise;
}

function normalizeMediaMime(raw: string | undefined, fallback: string): string {
  const clean = (raw || '').split(';')[0].trim().toLowerCase();
  return clean || fallback;
}

function getHeaderValue(
  headers: Record<string, string | string[] | undefined>,
  name: string
): string {
  const val = headers[name.toLowerCase()] ?? headers[name];
  if (Array.isArray(val)) return String(val[0] || '').trim();
  return typeof val === 'string' ? val.trim() : '';
}

function isAudioUnreadableResponse(text: string): boolean {
  if (/"items"\s*:\s*\[\s*\{/.test(text) || /"updates"\s*:\s*\[\s*\{/.test(text)) {
    return false;
  }
  return (
    /\b(audio file unreadable|cannot_open|cannot open|can't open|cannot access|can't access|unable to listen|unable to access|unable to open|cannot hear|can't hear|audio is unreadable|corrupted audio|fichier audio illisible|impossible d['’]écouter|impossible de lire l['’]audio|ne peux pas écouter)\b/i.test(
      text
    ) || /لا أستطيع (سماع|فتح|قراءة)|الملف الصوتي غير قابل/.test(text)
  );
}

async function uploadMediaBuffer(
  session: ActiveSession,
  buf: Buffer,
  filename: string,
  mimeType: string
): Promise<string> {
  const boundary = `----StationPocket${crypto.randomBytes(8).toString('hex')}`;
  const headerPart = Buffer.from(
    `--${boundary}\r\nContent-Disposition: form-data; name="file"; filename="${filename}"\r\nContent-Type: ${mimeType}\r\n\r\n`,
    'utf8'
  );
  const footerPart = Buffer.from(`\r\n--${boundary}--\r\n`, 'utf8');
  const body = Buffer.concat([headerPart, buf, footerPart]);

  const res = await httpsRequest(
    'https://content-push.googleapis.com/upload',
    session.cookies,
    {
      method: 'POST',
      headers: {
        Origin: 'https://gemini.google.com',
        Referer: 'https://gemini.google.com/',
        'X-Tenant-Id': 'bard-storage',
        'Push-ID': session.pushId || DEFAULT_PUSH_ID,
        'Content-Type': `multipart/form-data; boundary=${boundary}`,
      },
      body,
      timeoutMs: 20_000,
    },
    2
  );
  if (res.status < 200 || res.status >= 300 || !res.text.trim()) {
    throw new Error(`Pocket Station media upload HTTP ${res.status}`);
  }
  return res.text.trim();
}

/**
 * 2-step Google Resumable Upload (`push.clients6.google.com/upload/`) + `ProcessFile` RPC.
 * Required by Gemini Web (Nov 2026+) for audio attachments; legacy `content-push` returns
 * `Audio file unreadable` / `CANNOT_OPEN` for voice notes.
 */
async function uploadAndProcessAudioBuffer(
  session: ActiveSession,
  buf: Buffer,
  filename: string,
  mimeType: string
): Promise<{ uploadId: string; fileUuid: string }> {
  const pushId = session.pushId || DEFAULT_PUSH_ID;

  // Step 1: Start resumable upload session
  const startRes = await httpsRequest(
    'https://push.clients6.google.com/upload/',
    session.cookies,
    {
      method: 'POST',
      headers: {
        Origin: 'https://gemini.google.com',
        Referer: 'https://gemini.google.com/',
        'Push-ID': pushId,
        'X-Tenant-Id': 'bard-storage',
        'X-Goog-Upload-Protocol': 'resumable',
        'X-Goog-Upload-Command': 'start',
        'X-Goog-Upload-Header-Content-Length': String(buf.length),
        'Content-Type': 'application/x-www-form-urlencoded;charset=UTF-8',
      },
      body: `File name: ${filename}`,
      timeoutMs: 15_000,
    },
    2
  );
  const uploadUrl = getHeaderValue(startRes.headers, 'x-goog-upload-url');
  if (startRes.status < 200 || startRes.status >= 300 || !uploadUrl) {
    throw new Error(`Pocket Station audio resumable start HTTP ${startRes.status}`);
  }

  // Step 2: Upload raw bytes and finalize -> returns `/contrib_service/ttl_1d/...`
  const finRes = await httpsRequest(
    uploadUrl,
    session.cookies,
    {
      method: 'POST',
      headers: {
        Origin: 'https://gemini.google.com',
        Referer: 'https://gemini.google.com/',
        'Push-ID': pushId,
        'X-Tenant-Id': 'bard-storage',
        'X-Goog-Upload-Command': 'upload, finalize',
        'X-Goog-Upload-Offset': '0',
        'Content-Type': 'application/x-www-form-urlencoded;charset=utf-8',
      },
      body: buf,
      timeoutMs: 25_000,
    },
    2
  );
  const uploadId = finRes.text.trim();
  if (finRes.status < 200 || finRes.status >= 300 || !uploadId) {
    throw new Error(`Pocket Station audio finalize HTTP ${finRes.status}`);
  }

  // Step 3: Trigger server-side audio indexing via BardFrontendService/ProcessFile
  const pfReqId = session.reqId;
  session.reqId += 100_000;
  const pfQuery = new URLSearchParams({
    hl: session.language || 'en',
    _reqid: String(pfReqId),
    rt: 'c',
  });
  if (session.buildLabel) pfQuery.set('bl', session.buildLabel);
  if (session.sessionId) pfQuery.set('f.sid', session.sessionId);

  const pfPayload = [
    [[uploadId, null, 1, mimeType], filename, null, null, null, null, null, null, [0]],
    null,
    1,
    [session.language || 'en'],
  ];
  const pfForm = new URLSearchParams();
  pfForm.set('at', session.accessToken || '');
  pfForm.set('f.req', JSON.stringify([null, JSON.stringify(pfPayload)]));

  const pfRes = await httpsRequest(
    `https://gemini.google.com/_/BardChatUi/data/assistant.lamda.BardFrontendService/ProcessFile?${pfQuery.toString()}`,
    session.cookies,
    {
      method: 'POST',
      headers: {
        Origin: 'https://gemini.google.com',
        Referer: 'https://gemini.google.com/',
        'X-Same-Domain': '1',
        'Content-Type': 'application/x-www-form-urlencoded;charset=utf-8',
      },
      body: pfForm.toString(),
      timeoutMs: 15_000,
    },
    0
  );
  if (pfRes.status !== 200) {
    throw new Error(`Pocket Station ProcessFile HTTP ${pfRes.status}`);
  }

  const uuidMatch = pfRes.text.match(
    /[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}/i
  );
  return { uploadId, fileUuid: uuidMatch ? uuidMatch[0] : '' };
}

function normalizePocketModel(model: PocketStationModel): 'hydrogen' | 'neon' | 'auto' {
  if (model === 'neon' || model === 'gemini-pro') return 'neon';
  if (model === 'auto') return 'auto';
  return 'hydrogen';
}

function buildModelHeaders(
  session: ActiveSession,
  model: PocketStationModel
): Record<string, string> {
  const norm = normalizePocketModel(model);
  // Auto & Guest sessions send no forced model override header (lets Google pick dynamically)
  if (session.mode !== 'authenticated' || norm === 'auto') {
    return {};
  }
  const isNeon = norm === 'neon';
  // Live Gemini Web model IDs (flag 45744962 / 45737518):
  // - Hydrogen (Fast, ~4-8s text, voice & 10-client batches): fbb127bbb056c959
  // - Neon (Deep Thinking / Pro, photos & complex): 9d8ca3786ebdfbea
  // IMPORTANT: Use the clean 9-element header [1,null,null,null,modelId,null,null,0,[4]] ONLY!
  // Sending the bloated 17-element array + x-goog-ext-73010989/73010990 headers stalls Google GFE for 20-30s!
  const modelId = isNeon ? '9d8ca3786ebdfbea' : 'fbb127bbb056c959';
  return {
    'x-goog-ext-525001261-jspb': JSON.stringify([
      1,
      null,
      null,
      null,
      modelId,
      null,
      null,
      0,
      [4],
    ]),
  };
}

function parseGeminiStreamResponse(rawText: string): string {
  const cleaned = rawText.replace(/^\)\]\}'\s*/, '');
  const lines = cleaned.split('\n');
  let bestText = '';
  let lastErrorCode: number | null = null;

  for (const rawLine of lines) {
    const line = rawLine.trim();
    if (!line.startsWith('[')) continue;
    try {
      const outer = JSON.parse(line) as unknown[];
      if (!Array.isArray(outer)) continue;
      for (const part of outer) {
        if (!Array.isArray(part)) continue;
        // Check fatal error code at part[5][2][0][1][0]
        const errCode = (part[5] as unknown[] | undefined)?.[2];
        if (Array.isArray(errCode)) {
          const code = (errCode[0] as unknown[] | undefined)?.[1];
          if (Array.isArray(code) && typeof code[0] === 'number') {
            lastErrorCode = code[0];
          }
        }
        const innerStr = part[2];
        if (typeof innerStr !== 'string' || !innerStr) continue;
        try {
          const innerObj = JSON.parse(innerStr) as unknown[];
          const candidates = innerObj?.[4];
          if (!Array.isArray(candidates)) continue;
          for (const cand of candidates) {
            if (!Array.isArray(cand)) continue;
            const textArr = cand[1];
            if (Array.isArray(textArr) && typeof textArr[0] === 'string') {
              const candidateText = textArr[0].trim();
              if (candidateText.length >= bestText.length) {
                bestText = candidateText;
              }
            }
          }
        } catch {
          // ignore non-JSON frame
        }
      }
    } catch {
      // ignore length-prefix lines
    }
  }

  if (!bestText && lastErrorCode) {
    throw new Error(`Gemini Web error code ${lastErrorCode}`);
  }
  return bestText;
}

async function runSingleGeneration(params: {
  session: ActiveSession;
  prompt: string;
  model: PocketStationModel;
  imageBase64?: string;
  imageMimeType?: string;
  audioBase64?: string;
  audioMimeType?: string;
  timeoutMs?: number;
}): Promise<string> {
  const { session } = params;
  const uploadedFiles: unknown[] = [];
  let hasProcessedAudio = false;

  if (params.imageBase64) {
    const cleanB64 = params.imageBase64.replace(/^data:[^;]+;base64,/, '');
    const mime = normalizeMediaMime(params.imageMimeType, 'image/jpeg');
    const ext = mime.includes('png') ? 'png' : mime.includes('webp') ? 'webp' : 'jpg';
    const fname = `photo_${Date.now()}.${ext}`;
    const uploadId = await uploadMediaBuffer(session, Buffer.from(cleanB64, 'base64'), fname, mime);
    uploadedFiles.push([[uploadId], fname]);
  }
  if (params.audioBase64) {
    const cleanB64 = params.audioBase64.replace(/^data:[^;]+;base64,/, '');
    const mime = normalizeMediaMime(params.audioMimeType, 'audio/ogg');
    const ext = mime.includes('mp3') || mime.includes('mpeg')
      ? 'mp3'
      : mime.includes('wav')
      ? 'wav'
      : mime.includes('webm')
      ? 'webm'
      : mime.includes('m4a') || mime.includes('mp4')
      ? 'm4a'
      : 'ogg';
    const fname = `voice_${Date.now()}.${ext}`;
    const audioBuf = Buffer.from(cleanB64, 'base64');
    const { uploadId, fileUuid } = await uploadAndProcessAudioBuffer(
      session,
      audioBuf,
      fname,
      mime
    );
    if (fileUuid) {
      // ProcessFile indexes audio asynchronously on Google servers; brief settle avoids t=0 races.
      const settleMs = Math.min(2800, Math.max(1500, Math.round(audioBuf.length / 25)));
      await new Promise((r) => setTimeout(r, settleMs));
      uploadedFiles.push([
        [uploadId, 4, null, mime, fileUuid],
        fname,
        null,
        null,
        null,
        null,
        null,
        null,
        [0],
      ]);
      hasProcessedAudio = true;
    } else {
      uploadedFiles.push([[uploadId], fname]);
    }
  }

  const normModel = normalizePocketModel(params.model);

  const sendStreamGenerate = async (): Promise<string> => {
    const reqId = session.reqId;
    session.reqId += 100_000;
    const uuidVal = crypto.randomUUID().toUpperCase();

    const inner: unknown[] = new Array(81).fill(null);
    inner[0] = [
      params.prompt,
      0,
      null,
      uploadedFiles.length > 0 ? uploadedFiles : null,
      null,
      null,
      0,
    ];
    inner[1] = [session.language || 'en'];
    inner[2] = ['', '', '', null, null, null, null, null, null, ''];
    inner[6] = [1];
    inner[7] = 1;
    inner[10] = 1;
    inner[11] = 0;
    inner[17] = [[0]];
    inner[18] = 0;
    inner[27] = 1;
    inner[30] = [4];
    inner[41] = [1];
    inner[45] = 1; // Temporary chat (keeps user's Gemini history clean!)
    inner[53] = 0;
    inner[59] = uuidVal;
    inner[61] = [];
    inner[68] = 1;
    inner[79] = session.mode === 'authenticated' && normModel === 'neon' ? 3 : 1;
    inner[80] = 1;

    const query = new URLSearchParams({
      hl: session.language || 'en',
      _reqid: String(reqId),
      rt: 'c',
    });
    if (session.buildLabel) query.set('bl', session.buildLabel);
    if (session.sessionId) query.set('f.sid', session.sessionId);

    const form = new URLSearchParams();
    form.set('at', session.accessToken || '');
    form.set('f.req', JSON.stringify([null, JSON.stringify(inner)]));

    const res = await httpsRequest(
      `https://gemini.google.com/_/BardChatUi/data/assistant.lamda.BardFrontendService/StreamGenerate?${query.toString()}`,
      session.cookies,
      {
        method: 'POST',
        headers: {
          'Content-Type': 'application/x-www-form-urlencoded;charset=utf-8',
          Origin: 'https://gemini.google.com',
          Referer: 'https://gemini.google.com/',
          'X-Same-Domain': '1',
          'x-goog-ext-525005358-jspb': `["${uuidVal}",1]`,
          ...buildModelHeaders(session, normModel),
        },
        body: form.toString(),
        timeoutMs: params.timeoutMs ?? (normModel === 'neon' ? 18_000 : 24_000),
      },
      0
    );

    if (res.status !== 200) {
      throw new Error(`StreamGenerate HTTP ${res.status}`);
    }

    const text = parseGeminiStreamResponse(res.text);
    if (!text) {
      throw new Error('Pocket Station returned empty response');
    }
    return text;
  };

  let text = await sendStreamGenerate();
  // If a longer voice note was still finishing ProcessFile indexing, wait 2s and retry StreamGenerate ONCE
  // reusing the exact same uploaded handle + fileUuid (zero extra upload).
  if (hasProcessedAudio && isAudioUnreadableResponse(text)) {
    await new Promise((r) => setTimeout(r, 2000));
    text = await sendStreamGenerate();
  }
  return text;
}

/**
 * Pure Node.js native Pocket Station — Zero Chrome, Zero Python, Zero Gemini API key ($0.00).
 * Runs directly in Node.js / Termux with automatic session healing
 * and 9-minute cookie rotation.
 */
export async function completeWithPocketStation(params: {
  prompt: string;
  model?: PocketStationModel;
  imageBase64?: string;
  imageMimeType?: string;
  audioBase64?: string;
  audioMimeType?: string;
  timeoutMs?: number;
  singleAttempt?: boolean;
}): Promise<PocketStationResult | null> {
  if (!isPocketStationEnabled()) return null;
  if (cooldownUntil > Date.now()) return null;

  const releaseSlot = await acquirePocketSlot();
  try {
    if (cooldownUntil > Date.now()) return null;

    const started = Date.now();
    const requestedModel = normalizePocketModel(params.model || 'hydrogen');
    // Fast, predictable failover:
    // - singleAttempt (used by 10-client micro-batcher): 1 crisp shot so failed batches never double-wait!
    // - hydrogen -> auto
    // - auto -> hydrogen
    // - neon -> hydrogen (if Neon thinks >24s, instant fallback to fast Hydrogen!)
    const modelPlan: Array<'hydrogen' | 'neon' | 'auto'> = params.singleAttempt
      ? [requestedModel]
      : requestedModel === 'neon'
      ? ['neon', 'hydrogen']
      : requestedModel === 'auto'
      ? ['auto', 'hydrogen']
      : ['hydrogen', 'auto'];
    totalCalls++;

    for (let attempt = 1; attempt <= modelPlan.length; attempt++) {
      const targetModel = modelPlan[attempt - 1] || 'hydrogen';
      try {
        const session = await initSession(attempt === modelPlan.length && attempt > 1);
        await rotateCookiesIfNeeded(session);

        const text = await runSingleGeneration({
          session,
          prompt: params.prompt,
          model: targetModel,
          imageBase64: params.imageBase64,
          imageMimeType: params.imageMimeType,
          audioBase64: params.audioBase64,
          audioMimeType: params.audioMimeType,
          timeoutMs: params.timeoutMs,
        });

        const latencyMs = Date.now() - started;
        lastLatencyMs = latencyMs;
        totalLatencyMs += latencyMs;
        lastError = null;
        cooldownUntil = 0;
        cooldownReason = null;

        return {
          text,
          provider:
            session.mode === 'authenticated'
              ? `pocket-station:${targetModel}`
              : 'pocket-station:gemini-web-free',
          mode: session.mode,
          latencyMs,
          inputTokens: Math.ceil(params.prompt.length / 4),
          outputTokens: Math.ceil(text.length / 4),
          estimatedCostUsd: 0,
        };
      } catch (err) {
        const msg = err instanceof Error ? err.message : 'pocket_station_error';
        lastError = msg.slice(0, 140);
        if (attempt < modelPlan.length) {
          if (!/timeout/i.test(msg)) {
            activeSession = null;
          }
          continue;
        }
        activeSession = null;
        totalErrors++;
        if (/429|blocked/i.test(msg)) {
          cooldownUntil = Date.now() + 45_000;
          cooldownReason = lastError;
        }
        return null;
      }
    }
    return null;
  } finally {
    releaseSlot();
  }
}

/**
 * Pre-warms the Pocket Station TLS + Gemini Web session at server boot so the very first
 * incoming message pays 0ms session init overhead!
 */
export async function prewarmPocketStation(): Promise<boolean> {
  if (!isPocketStationEnabled()) return false;
  try {
    await initSession(false);
    return true;
  } catch {
    return false;
  }
}

export async function resetPocketStationSession(): Promise<{
  ok: boolean;
  mode: 'authenticated' | 'guest' | 'uninitialized';
  error?: string;
}> {
  activeSession = null;
  initPromise = null;
  cooldownUntil = 0;
  cooldownReason = null;
  lastError = null;
  if (!isPocketStationEnabled()) {
    return { ok: false, mode: 'uninitialized', error: 'Pocket Station disabled' };
  }
  try {
    const sess = await initSession(true);
    return { ok: true, mode: sess.mode };
  } catch (err) {
    const msg = err instanceof Error ? err.message : 'reset_failed';
    lastError = msg.slice(0, 140);
    return { ok: false, mode: 'uninitialized', error: lastError };
  }
}

export async function testPocketStationLive(): Promise<{
  ok: boolean;
  mode: 'authenticated' | 'guest' | 'uninitialized';
  latencyMs: number;
  reply?: string;
  error?: string;
}> {
  const started = Date.now();
  try {
    activeSession = null;
    cooldownUntil = 0;
    const session = await initSession(true);
    const text = await runSingleGeneration({
      session,
      prompt: 'Reply ONLY with JSON: {"ok":true,"greeting":"Pocket Station ready"}',
      model: 'hydrogen',
      timeoutMs: 18_000,
    });
    return {
      ok: true,
      mode: session.mode,
      latencyMs: Date.now() - started,
      reply: text.slice(0, 220),
    };
  } catch (err) {
    const msg = err instanceof Error ? err.message : 'pocket_station_test_failed';
    lastError = msg.slice(0, 140);
    return {
      ok: false,
      mode: activeSession?.mode || 'uninitialized',
      latencyMs: Date.now() - started,
      error: lastError,
    };
  }
}

export function getPocketStationDiagnostics(): PocketStationDiagnostics {
  const saved = loadSavedCookies();
  const inCooldown = cooldownUntil > Date.now();
  if (!inCooldown) {
    cooldownUntil = 0;
    cooldownReason = null;
  }
  const okCalls = Math.max(0, totalCalls - totalErrors);
  return {
    enabled: isPocketStationEnabled(),
    ready: Boolean(activeSession),
    mode: activeSession?.mode || (saved ? 'authenticated' : 'guest'),
    hasSavedCookies: Boolean(saved),
    calls: totalCalls,
    errors: totalErrors,
    avgLatencyMs: okCalls > 0 ? Math.round(totalLatencyMs / okCalls) : 0,
    lastLatencyMs,
    lastRotatedAt: activeSession?.lastRotatedAt || saved?.updatedAt || null,
    lastError,
    inCooldown,
    cooldownReason,
  };
}
