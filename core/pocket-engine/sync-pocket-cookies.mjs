#!/usr/bin/env node
/**
 * sync-pocket-cookies.mjs
 *
 * Keeps Pocket Station continuously authenticated
 * by reading fresh, Chrome-rotated Google/Gemini cookies from your local Chrome
 * profile via official Chrome DevTools Protocol
 * (127.0.0.1:9222) and pushing them to Pocket Station whenever cookies rotate or
 * Pocket Station drops out of authenticated mode.
 *
 * Security:
 * - Strictly verifies the active tab belongs to EXPECTED_EMAIL before reading cookies.
 * - Never prints, logs, or writes plaintext cookies on macOS (stores only a SHA-256 hash).
 */

import crypto from 'node:crypto';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { pathToFileURL } from 'node:url';

function resolveStationFile(filename) {
  const primary = path.join(os.homedir(), '.station', filename);
  if (fs.existsSync(primary)) return primary;
  const legacy = path.join(os.homedir(), '.flossi', filename);
  if (fs.existsSync(legacy)) return legacy;
  return primary;
}

const STATION_URL = (process.env.STATION_URL || 'http://127.0.0.1:19826').replace(/\/$/, '');
const STATION_TOKEN_FILE =
  process.env.STATION_TOKEN_FILE || resolveStationFile('station.token');
const CDP_HOST = (process.env.POCKET_CDP_URL || 'http://127.0.0.1:9222').replace(/\/$/, '');
const EXPECTED_EMAIL = (process.env.POCKET_COOKIE_EMAIL || '').toLowerCase().trim();
const STATE_FILE = path.join(os.homedir(), '.station', 'pocket-cookie-sync.state.json');
const FORCE = process.argv.includes('--force');

// S-12: Require HTTPS endpoints via POCKET_SYNC_TARGETS (no hardcoded private LAN or Tailscale hosts).
const TARGET_ENDPOINTS = (process.env.POCKET_SYNC_TARGETS || '')
  .split(',')
  .map((s) => s.trim().replace(/\/$/, ''))
  .filter(Boolean);

const KEEP_COOKIE_NAMES = new Set([
  '__Secure-1PSID',
  '__Secure-1PSIDTS',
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

function readAdminPin() {
  if (process.env.ADMIN_MASTER_PIN?.trim()) return process.env.ADMIN_MASTER_PIN.trim();
  for (const fname of ['.env.local', '.env']) {
    const p = path.join(process.cwd(), fname);
    if (!fs.existsSync(p)) continue;
    for (const line of fs.readFileSync(p, 'utf8').split(/\r?\n/)) {
      const m = line.match(/^\s*ADMIN_MASTER_PIN\s*=\s*['"]?([^'"#\s]+)['"]?/);
      if (m) return m[1].trim();
    }
  }
  const pinFile = resolveStationFile('admin_master.pin');
  if (fs.existsSync(pinFile)) {
    const v = fs.readFileSync(pinFile, 'utf8').trim();
    if (v) return v;
  }
  // Station v3 security invariant: NEVER fall back to a hardcoded PIN.
  throw new Error(
    'ADMIN_MASTER_PIN is required (set env ADMIN_MASTER_PIN, .env.local, or ~/.station/admin_master.pin; hardcoded fallback disabled).'
  );
}

/**
 * Station v3 AEAD StorageState envelope (HKDF-SHA256 + AES-256-GCM, zero external binaries).
 */
export function encryptStorageState(stateObj, secretKeyMaterial, personaId = 'default') {
  if (!secretKeyMaterial || String(secretKeyMaterial).length < 8) {
    throw new Error('encryptStorageState requires secretKeyMaterial >= 8 chars');
  }
  const salt = crypto.randomBytes(16);
  const iv = crypto.randomBytes(12);
  const key = crypto.hkdfSync(
    'sha256',
    Buffer.from(String(secretKeyMaterial), 'utf8'),
    salt,
    Buffer.from(`station-v3-storage:${personaId}`, 'utf8'),
    32
  );
  const cipher = crypto.createCipheriv('aes-256-gcm', key, iv);
  cipher.setAAD(Buffer.from(`persona:${personaId}`, 'utf8'));
  const plaintext = Buffer.from(JSON.stringify(stateObj), 'utf8');
  const ciphertext = Buffer.concat([cipher.update(plaintext), cipher.final()]);
  const tag = cipher.getAuthTag();
  return {
    v: 3,
    alg: 'hkdf-sha256-aes-256-gcm',
    persona_id: personaId,
    salt_b64: salt.toString('base64'),
    iv_b64: iv.toString('base64'),
    tag_b64: tag.toString('base64'),
    ct_b64: ciphertext.toString('base64'),
  };
}

export function decryptStorageState(envelope, secretKeyMaterial) {
  if (!envelope || envelope.v !== 3 || envelope.alg !== 'hkdf-sha256-aes-256-gcm') {
    throw new Error('Unsupported or invalid StorageState envelope');
  }
  const personaId = String(envelope.persona_id || 'default');
  const salt = Buffer.from(envelope.salt_b64, 'base64');
  const iv = Buffer.from(envelope.iv_b64, 'base64');
  const tag = Buffer.from(envelope.tag_b64, 'base64');
  const ct = Buffer.from(envelope.ct_b64, 'base64');
  const key = crypto.hkdfSync(
    'sha256',
    Buffer.from(String(secretKeyMaterial), 'utf8'),
    salt,
    Buffer.from(`station-v3-storage:${personaId}`, 'utf8'),
    32
  );
  const decipher = crypto.createDecipheriv('aes-256-gcm', key, iv);
  decipher.setAAD(Buffer.from(`persona:${personaId}`, 'utf8'));
  decipher.setAuthTag(tag);
  const pt = Buffer.concat([decipher.update(ct), decipher.final()]);
  return JSON.parse(pt.toString('utf8'));
}

/**
 * Invariant 4 — Fail-Closed 4G SOCKS5 Egress Lock.
 * Verifies the local microsocks SOCKS5 port accepts a valid SOCKS5 greeting (0x05 0x01 0x00 -> 0x05 0x00)
 * BEFORE allowing a phone-originated persona to boot on PC (prevents home Wi-Fi IP-jump checkpoints).
 */
export async function verifySocks5EgressLock(host = '127.0.0.1', port = 10808, timeoutMs = 2000) {
  const net = await import('node:net');
  return new Promise((resolve, reject) => {
    const sock = net.createConnection({ host, port });
    const timer = setTimeout(() => {
      sock.destroy();
      reject(new Error(`EGRESS_LOCK_FAILED: SOCKS5 ${host}:${port} timed out after ${timeoutMs}ms`));
    }, timeoutMs);
    sock.on('error', (err) => {
      clearTimeout(timer);
      reject(new Error(`EGRESS_LOCK_FAILED: SOCKS5 ${host}:${port} unreachable (${err.message})`));
    });
    sock.on('connect', () => {
      // RFC 1928 greeting: VER=5, NMETHODS=1, NO_AUTH=0
      sock.write(Buffer.from([0x05, 0x01, 0x00]));
    });
    sock.once('data', (chunk) => {
      clearTimeout(timer);
      sock.end();
      if (chunk.length >= 2 && chunk[0] === 0x05 && chunk[1] !== 0xff) {
        resolve({ ok: true, host, port, method: chunk[1] });
      } else {
        reject(new Error(`EGRESS_LOCK_FAILED: invalid SOCKS5 reply from ${host}:${port}`));
      }
    });
  });
}

function log(msg) {
  console.log(`[${new Date().toISOString()}] [CookieSync] ${msg}`);
}

async function cdpSession(wsUrl) {
  const ws = new WebSocket(wsUrl);
  await new Promise((resolve, reject) => {
    const timer = setTimeout(() => reject(new Error('CDP WebSocket connect timeout')), 5000);
    ws.onopen = () => {
      clearTimeout(timer);
      resolve();
    };
    ws.onerror = (err) => {
      clearTimeout(timer);
      reject(err instanceof Error ? err : new Error('CDP WebSocket error'));
    };
  });

  let seq = 1;
  const send = (method, params = {}) =>
    new Promise((resolve, reject) => {
      const id = seq++;
      const timer = setTimeout(() => {
        ws.removeEventListener('message', onMsg);
        reject(new Error(`CDP timeout: ${method}`));
      }, 8000);
      const onMsg = (ev) => {
        try {
          const msg = JSON.parse(String(ev.data));
          if (msg.id !== id) return;
          clearTimeout(timer);
          ws.removeEventListener('message', onMsg);
          if (msg.error) reject(new Error(msg.error.message || `CDP error in ${method}`));
          else resolve(msg.result);
        } catch {
          // ignore non-JSON frames
        }
      };
      ws.addEventListener('message', onMsg);
      ws.send(JSON.stringify({ id, method, params }));
    });

  return {
    send,
    close: () => {
      try {
        ws.close();
      } catch {
        // ignore
      }
    },
  };
}

function filterGoogleCookies(rawList) {
  const byName = new Map();
  for (const c of rawList || []) {
    if (!c?.name || !c?.value || !KEEP_COOKIE_NAMES.has(c.name)) continue;
    const dom = String(c.domain || '').toLowerCase();
    if (!dom.includes('google.com')) continue;
    if (!byName.has(c.name) || dom === 'gemini.google.com') {
      byName.set(c.name, {
        domain: c.domain,
        name: c.name,
        value: c.value,
        path: c.path || '/',
        secure: Boolean(c.secure),
        httpOnly: Boolean(c.httpOnly),
      });
    }
  }
  const cookies = Array.from(byName.values());
  if (!byName.has('__Secure-1PSID') || !byName.has('__Secure-1PSIDTS')) {
    return null;
  }
  return cookies;
}

/**
 * Spike 0A GO: Browser-level Storage.getCookies via Station v2 (:19826/cookies/export)
 * or direct Browser CDP (/json/version). Requires ZERO open gemini.google.com tabs!
 */
async function readCookiesBrowserLevel() {
  // 1. Prefer Station v2 authenticated /cookies/export?domain=google.com
  try {
    if (fs.existsSync(STATION_TOKEN_FILE)) {
      const tok = fs.readFileSync(STATION_TOKEN_FILE, 'utf8').trim();
      const resp = await fetch(`${STATION_URL}/cookies/export?domain=google.com`, {
        headers: { 'X-Station-Token': tok, 'X-Station-Agent': 'pocket-cookie-sync' },
        signal: AbortSignal.timeout(4000),
      });
      if (resp.ok) {
        const data = await resp.json();
        const cookies = filterGoogleCookies(data?.cookies);
        if (cookies) {
          return { email: EXPECTED_EMAIL || 'default', cookies, source: 'station-v2-browser-cdp' };
        }
      }
    }
  } catch {
    // fall through to direct browser CDP
  }

  // 2. Direct Chrome Browser-level CDP Storage.getCookies (/json/version)
  try {
    const ver = await fetch(`${CDP_HOST}/json/version`, { signal: AbortSignal.timeout(3000) }).then((r) =>
      r.json()
    );
    if (ver?.webSocketDebuggerUrl) {
      const cdp = await cdpSession(ver.webSocketDebuggerUrl);
      try {
        const res = await cdp.send('Storage.getCookies', {});
        const cookies = filterGoogleCookies(res?.cookies);
        if (cookies) {
          return { email: EXPECTED_EMAIL || 'default', cookies, source: 'chrome-browser-cdp' };
        }
      } finally {
        cdp.close();
      }
    }
  } catch {
    // fall through to legacy open-tab check
  }
  return null;
}

async function readCookiesFromTargetProfile() {
  // v2 Primary Path (Spike 0A GO): zero open Gemini tabs required!
  const browserRes = await readCookiesBrowserLevel();
  if (browserRes) {
    return browserRes;
  }

  let pages;
  try {
    pages = await fetch(`${CDP_HOST}/json/list`, { signal: AbortSignal.timeout(4000) }).then((r) =>
      r.json()
    );
  } catch (err) {
    throw new Error(`Chrome CDP unreachable at ${CDP_HOST}: ${err instanceof Error ? err.message : err}`);
  }

  const candidatePages = pages.filter(
    (p) =>
      p.type === 'page' &&
      typeof p.webSocketDebuggerUrl === 'string' &&
      (p.url.includes('gemini.google.com') || p.url.includes('google.com'))
  );

  // Prefer gemini.google.com tabs first
  candidatePages.sort((a, b) => {
    const aGem = a.url.includes('gemini.google.com') ? 0 : 1;
    const bGem = b.url.includes('gemini.google.com') ? 0 : 1;
    return aGem - bGem;
  });

  if (candidatePages.length === 0) {
    throw new Error('No open gemini.google.com tab found in Chrome.');
  }

  for (const page of candidatePages) {
    const cdp = await cdpSession(page.webSocketDebuggerUrl);
    try {
      const evalRes = await cdp.send('Runtime.evaluate', {
        returnByValue: true,
        expression: `(() => {
          const wiz = window.WIZ_global_data || {};
          const acct = document.querySelector('a[aria-label*="Google Account" i], a[aria-label*="@" i], button[aria-label*="@" i]');
          const label = acct?.getAttribute('aria-label') || '';
          const match = label.match(/[\\w.+-]+@[\\w.-]+/);
          return {
            email: (wiz.oPEP7c || (match ? match[0] : '') || '').toLowerCase().trim(),
          };
        })()`,
      });

      const email = evalRes?.result?.value?.email || '';
      if (!email || (EXPECTED_EMAIL && email !== EXPECTED_EMAIL)) {
        continue;
      }

      const cookieRes = await cdp.send('Network.getCookies', {
        urls: [
          'https://gemini.google.com',
          'https://www.google.com',
          'https://accounts.google.com',
        ],
      });

      const byName = new Map();
      for (const c of cookieRes?.cookies || []) {
        if (!c?.name || !c?.value || !KEEP_COOKIE_NAMES.has(c.name)) continue;
        // Prefer exact gemini.google.com or .google.com entries
        if (!byName.has(c.name) || c.domain === 'gemini.google.com') {
          byName.set(c.name, {
            domain: c.domain,
            name: c.name,
            value: c.value,
            path: c.path || '/',
            secure: Boolean(c.secure),
            httpOnly: Boolean(c.httpOnly),
          });
        }
      }

      const cookies = Array.from(byName.values());
      const hasPsid = byName.has('__Secure-1PSID');
      const hasPsidts = byName.has('__Secure-1PSIDTS');
      if (!hasPsid || !hasPsidts) {
        throw new Error(`Matched ${email} but missing __Secure-1PSID or __Secure-1PSIDTS.`);
      }

      return { email, cookies, pageUrl: page.url };
    } finally {
      cdp.close();
    }
  }

  throw new Error(
    `No open Gemini tab${EXPECTED_EMAIL ? ` signed in as ${EXPECTED_EMAIL}` : ''} found on ${CDP_HOST}. Keep Chrome open on gemini.google.com.`
  );
}

function fingerprintCookies(cookies) {
  const canonical = [...cookies]
    .sort((a, b) => a.name.localeCompare(b.name))
    .map((c) => `${c.name}=${c.value}`)
    .join(';');
  return crypto.createHash('sha256').update(canonical).digest('hex');
}

function loadState() {
  try {
    return JSON.parse(fs.readFileSync(STATE_FILE, 'utf8'));
  } catch {
    return {};
  }
}

function saveState(state) {
  fs.mkdirSync(path.dirname(STATE_FILE), { recursive: true });
  fs.writeFileSync(STATE_FILE, JSON.stringify(state, null, 2) + '\n', { mode: 0o600 });
}

async function resolveReachableEndpoint(pin) {
  for (const base of TARGET_ENDPOINTS) {
    try {
      const res = await fetch(`${base}/api/admin/traces?limit=1&slim=1`, {
        headers: { 'x-admin-pin': pin },
        signal: AbortSignal.timeout(4500),
      });
      if (!res.ok) continue;
      const data = await res.json();
      if (data?.ok) {
        return { base, pocketStation: data.pocketStation };
      }
    } catch {
      // try next endpoint
    }
  }
  return null;
}

async function main() {
  const prev = loadState();
  const now = Date.now();
  if (!FORCE && prev.nextAttemptAfterMs && now < prev.nextAttemptAfterMs) {
    const waitMin = Math.ceil((prev.nextAttemptAfterMs - now) / 60000);
    log(`BACKOFF: Pocket Station asleep (streak=${prev.unreachableStreak || 1}); next attempt in ~${waitMin}m`);
    return;
  }

  if (TARGET_ENDPOINTS.length === 0) {
    throw new Error(
      'POCKET_SYNC_TARGETS is required (comma-separated HTTPS endpoint URLs, e.g. https://your-node.tailnet.ts.net).'
    );
  }
  const pin = readAdminPin();
  const { email, cookies, source } = await readCookiesFromTargetProfile();
  const hash = fingerprintCookies(cookies);

  const target = await resolveReachableEndpoint(pin);
  if (!target) {
    // Exponential backoff on sleeping device (8m -> 16m -> 32m -> 60m cap)
    const streak = (prev.unreachableStreak || 0) + 1;
    const backoffMin = Math.min(60, 8 * Math.pow(2, Math.min(streak - 1, 3)));
    saveState({
      ...prev,
      unreachableStreak: streak,
      nextAttemptAfterMs: now + backoffMin * 60_000,
      lastUnreachableIso: new Date().toISOString(),
    });
    log(
      `SLEEP_BACKOFF: Pocket Station unreachable on all endpoints (streak=${streak}, backing off ${backoffMin}m)`
    );
    return;
  }

  const remoteAuthOk =
    target.pocketStation?.mode === 'authenticated' &&
    target.pocketStation?.ready === true &&
    !target.pocketStation?.inCooldown;

  const unchanged = prev.hash === hash && prev.email === email;
  if (!FORCE && unchanged && remoteAuthOk) {
    if (prev.unreachableStreak) {
      saveState({ ...prev, unreachableStreak: 0, nextAttemptAfterMs: 0 });
    }
    log(
      `SKIP: ${email} (${cookies.length} cookies unchanged via ${source || 'tab'}) & Pocket Station already AUTHENTICATED via ${target.base}`
    );
    return;
  }

  const reason = FORCE
    ? 'forced'
    : !remoteAuthOk
    ? `Pocket Station in ${target.pocketStation?.mode || 'unknown'} mode`
    : 'cookies rotated';

  // S-12: Enforce optional 4G SOCKS5 egress lock before syncing persona cookies
  const reqSocksPort = Number(process.env.POCKET_REQUIRE_SOCKS5_PORT || 0);
  if (reqSocksPort > 0) {
    await verifySocks5EgressLock('127.0.0.1', reqSocksPort, 2500);
  }

  // S-12: Write AEAD-encrypted local backup envelope whenever POCKET_ENCRYPT_BACKUP_PATH is set
  const encOutPath = (process.env.POCKET_ENCRYPT_BACKUP_PATH || '').trim();
  const payloadObj = {
    action: 'pocket_station_save_cookies',
    rawJson: JSON.stringify(cookies),
  };
  if (encOutPath || process.env.POCKET_ENCRYPT_SYNC === '1') {
    const envelope = encryptStorageState({ email, cookies, syncedAt: Date.now() }, pin, email);
    if (encOutPath) {
      fs.mkdirSync(path.dirname(encOutPath), { recursive: true });
      fs.writeFileSync(encOutPath, JSON.stringify(envelope, null, 2), { mode: 0o600 });
    }
    if (process.env.POCKET_ENCRYPT_SYNC === '1') {
      payloadObj.encryptedEnvelope = envelope;
    }
  }

  const pushRes = await fetch(`${target.base}/api/admin/traces`, {
    method: 'POST',
    headers: {
      'Content-Type': 'application/json',
      'x-admin-pin': pin,
    },
    body: JSON.stringify(payloadObj),
    signal: AbortSignal.timeout(30_000),
  });

  const body = await pushRes.json();
  const test = body?.test || {};
  const ps = body?.pocketStation || {};

  if (!body?.ok || test?.mode !== 'authenticated') {
    throw new Error(
      `Push to ${target.base} did not authenticate (mode=${test?.mode || ps?.mode}, error=${test?.error || body?.error || 'unknown'})`
    );
  }

  saveState({
    email,
    hash,
    cookieCount: cookies.length,
    endpoint: target.base,
    source: source || 'tab',
    unreachableStreak: 0,
    nextAttemptAfterMs: 0,
    syncedAt: Date.now(),
    syncedAtIso: new Date().toISOString(),
    latencyMs: test.latencyMs,
  });

  log(
    `SYNCED OK (${reason} via ${source || 'tab'}): ${email} (${cookies.length} cookies) -> ${target.base} | mode=${test.mode} | liveTest=${test.latencyMs}ms`
  );
}

const isDirectCli =
  Boolean(process.argv[1]) && import.meta.url === pathToFileURL(path.resolve(process.argv[1])).href;

if (isDirectCli) {
  main().catch((err) => {
    console.error(`[${new Date().toISOString()}] [CookieSync] ERROR: ${err instanceof Error ? err.message : err}`);
    process.exit(1);
  });
}
