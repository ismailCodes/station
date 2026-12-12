/* Station v3 GeckoView Built-In WebExtension Background Router (Multi-Tab Safe + Auto-Reconnect) */
let port = null;
let backoffMs = 1000;
let reconnectTimer = null;

function scheduleReconnect() {
  if (reconnectTimer !== null) return;
  const delay = backoffMs;
  backoffMs = Math.min(backoffMs * 2, 15000);
  reconnectTimer = setTimeout(() => {
    reconnectTimer = null;
    connectNativePort();
  }, delay);
}

function connectNativePort() {
  if (reconnectTimer !== null) {
    clearTimeout(reconnectTimer);
    reconnectTimer = null;
  }
  try {
    const nextPort = browser.runtime.connectNative("station_v3");
    port = nextPort;
    const connectedAt = Date.now();

    nextPort.onMessage.addListener(async (msg) => {
      backoffMs = 1000;
      const reqId = msg && msg.req_id;
      try {
        if (msg && String(msg.cmd || "").toLowerCase() === "ping") {
          nextPort.postMessage({
            req_id: reqId,
            ok: true,
            pong: true,
            ext: "background",
            ts: Date.now(),
          });
          return;
        }
        const picked = await pickTargetTab(msg);
        if (!picked.tab || !picked.tab.id) {
          nextPort.postMessage({ req_id: reqId, ok: false, error: picked.error || "No GeckoView tab available" });
          return;
        }
        const resp = await sendWithRetry(picked.tab.id, msg);
        nextPort.postMessage(Object.assign({ req_id: reqId }, resp || { ok: false, error: "Empty content response" }));
      } catch (err) {
        try {
          nextPort.postMessage({ req_id: reqId, ok: false, error: String(err && err.message ? err.message : err) });
        } catch (_) {}
      }
    });

    nextPort.onDisconnect.addListener(() => {
      if (port === nextPort) {
        port = null;
      }
      if (Date.now() - connectedAt > 5000) {
        backoffMs = 1000;
      }
      scheduleReconnect();
    });
  } catch (_) {
    port = null;
    scheduleReconnect();
  }
}

connectNativePort();

function normalizeUrl(raw) {
  try {
    const u = new URL(String(raw || ""));
    return { href: u.href, originPath: (u.origin + u.pathname).replace(/\/+$/, ""), host: u.host.toLowerCase() };
  } catch (_) {
    return { href: String(raw || ""), originPath: "", host: "" };
  }
}

async function pickTargetTab(msg) {
  let tabs = [];
  try {
    // Always query ALL open tabs first so background tabs (e.g., Facebook while Flow is active) are addressable!
    tabs = await browser.tabs.query({});
  } catch (_) {}
  if (!tabs || !tabs.length) {
    try {
      tabs = await browser.tabs.query({ active: true, currentWindow: true });
    } catch (_) {}
  }
  if (!tabs || !tabs.length) return { tab: null, error: "No GeckoView tab available" };

  if (msg && msg.target_url) {
    const want = normalizeUrl(msg.target_url);
    const exact = tabs.find((t) => t.url && t.url === want.href);
    if (exact) return { tab: exact, error: null };
    const byPath = want.originPath
      ? tabs.find((t) => t.url && normalizeUrl(t.url).originPath === want.originPath)
      : null;
    if (byPath) return { tab: byPath, error: null };
    const byHost = want.host
      ? tabs.find((t) => t.url && normalizeUrl(t.url).host === want.host)
      : null;
    if (byHost) return { tab: byHost, error: null };
    const bySub = tabs.find((t) => t.url && t.url.includes(String(msg.target_url)));
    if (bySub) return { tab: bySub, error: null };
    if (msg.require_target_match) {
      return { tab: null, error: `TARGET_TAB_NOT_FOUND: no GeckoView tab matched ${want.href}` };
    }
  }
  return { tab: tabs.find((t) => t.active) || tabs[tabs.length - 1], error: null };
}

async function sendWithRetry(tabId, msg) {
  let lastErr = null;
  for (let attempt = 0; attempt < 3; attempt++) {
    try {
      return await browser.tabs.sendMessage(tabId, msg);
    } catch (err) {
      lastErr = err;
      const em = String(err && err.message ? err.message : err);
      if (em.includes("Receiving end does not exist") || em.includes("Could not establish connection")) {
        try {
          await browser.tabs.executeScript(tabId, { file: "content.js" });
        } catch (_) {}
        await new Promise((r) => setTimeout(r, 350));
        continue;
      }
      throw err;
    }
  }
  throw lastErr || new Error("sendMessage failed after retries");
}
