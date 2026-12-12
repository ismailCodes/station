/* Station v3 Mobile Content Script — Zero-Mutation WeakMap + Open Shadow DOM + Incremental Diff */
(() => {
  if (window.__stationV3ContentReady) return;
  window.__stationV3ContentReady = true;

  const S = {
    elToId: new WeakMap(),
    idToEl: new Map(),
    nextId: 1,
    seq: 0,
    lastLines: new Map(),
  };

  const clean = (s, max = 110) => (s || "").replace(/[\u200b\u200c\u200d\ufeff\u2060]+/g, "").replace(/\s+/g, " ").trim().slice(0, max);

  const SEL = [
    "a[href]", "button", 'input:not([type="hidden"])', "textarea", "select", "summary",
    '[contenteditable="true"]', '[role="textbox"]', '[role="button"]', '[role="link"]', '[role="tab"]',
    '[role="menuitem"]', '[role="checkbox"]', '[role="switch"]', '[role="combobox"]',
    '[role="searchbox"]', '[role="option"]',
  ].join(",");

  const collectFromRoot = (root, inShadow, out, visited) => {
    if (!root || visited.has(root)) return;
    visited.add(root);
    try {
      const m = root.querySelectorAll(SEL);
      for (let i = 0; i < m.length; i++) out.push([m[i], inShadow]);
      const all = root.querySelectorAll("*");
      for (let i = 0; i < all.length; i++) {
        if (all[i].shadowRoot) collectFromRoot(all[i].shadowRoot, true, out, visited);
      }
    } catch (_) {}
  };

  const getLabel = (el) => {
    const aria = el.getAttribute("aria-label");
    if (aria) return clean(aria);
    const ph = el.getAttribute("placeholder");
    if (ph) return clean(ph);
    const txt = clean(el.innerText || el.textContent || el.value || "");
    return txt || clean(el.getAttribute("title") || el.getAttribute("name") || "");
  };

  function runSnapshot(opts) {
    const maxEl = Math.min(Math.max(Number(opts.max_elements || 500), 10), 750);
    const wantDiff = Boolean(opts.diff_only);
    const wantRichDom = Boolean(opts.include_text);
    const vw = window.innerWidth || 412;
    const scaleX = vw > 0 ? (1080.0 / vw) : 1.0;

    const elements = [];
    const lines = [];
    const curLines = new Map();
    const liveIds = new Set();

    const assignId = (el) => {
      let id = S.elToId.get(el);
      if (!id) { id = S.nextId++; S.elToId.set(el, id); }
      S.idToEl.set(id, el);
      liveIds.add(id);
      return id;
    };

    const toScaledRect = (r) => ({
      x: Math.round(r.x * scaleX),
      y: Math.round(r.y * scaleX),
      w: Math.round(r.width * scaleX),
      h: Math.round(r.height * scaleX),
    });

    if (wantRichDom && document.body) {
      // True document-order TreeWalker: emits interactive controls, image anchors (Messenger/Facebook),
      // AND leaf visible text nodes with real scaled 1080px screen coordinates!
      // Collect up to 2500 candidates first so right-pane nodes (x >= 360) and interactive controls
      // are never truncated behind a long left-pane post list.
      const seenInteractive = new Set();
      const candidates = [];
      const emitItem = (targetEl, role, tag, label, rect, elType) => {
        if (elements.length >= maxEl) return;
        const id = assignId(targetEl);
        const ref = `e${id}`;
        const ariaChecked = targetEl && targetEl.getAttribute ? targetEl.getAttribute("aria-checked") : null;
        const propChecked = (targetEl && typeof targetEl.checked === "boolean") ? targetEl.checked : undefined;
        const ariaSelected = targetEl && targetEl.getAttribute ? targetEl.getAttribute("aria-selected") : null;
        const ariaDisabled = targetEl && targetEl.getAttribute ? targetEl.getAttribute("aria-disabled") : null;
        const item = {
          ref, tag, role, label,
          type: elType,
          rect,
          bounds: [rect.x, rect.y, rect.x + rect.w, rect.y + rect.h],
          x: rect.x,
          y: rect.y,
          top: rect.y,
        };
        if (ariaChecked !== null && ariaChecked !== "") item.aria_checked = ariaChecked;
        if (propChecked !== undefined) item.checked = propChecked;
        if (ariaSelected !== null && ariaSelected !== "") item.selected = ariaSelected;
        if (ariaDisabled !== null && ariaDisabled !== "") item.aria_disabled = ariaDisabled;
        elements.push(item);
        const line = `[@${ref}] ${role} "${label}"`;
        lines.push(line);
        curLines.set(id, line);
      };

      const isHiddenNode = (el) => {
        if (!el || !(el instanceof Element)) return true;
        if (el.closest && el.closest('[aria-hidden="true"],[hidden],template,script,style,noscript')) return true;
        const st = window.getComputedStyle(el);
        return st.display === "none" || st.visibility === "hidden" || st.opacity === "0";
      };

      const walker = document.createTreeWalker(
        document.body,
        NodeFilter.SHOW_ELEMENT | NodeFilter.SHOW_TEXT,
        null
      );
      const maxScan = Math.max(maxEl * 4, 2500);
      let node = walker.nextNode();
      while (node && candidates.length < maxScan) {
        if (node.nodeType === Node.ELEMENT_NODE) {
          const el = node;
          const tag = el.tagName.toLowerCase();
          if (tag === "script" || tag === "style" || tag === "noscript" || tag === "template") {
            node = walker.nextNode();
            continue;
          }
          const rawRole = (el.getAttribute("role") || "").toLowerCase();
          // 1. Image anchors (<img alt="Messenger|Facebook">, <svg aria-label=...>, [role="img"])
          if (tag === "img" || rawRole === "img" || (tag === "svg" && el.getAttribute("aria-label"))) {
            const imgLbl = clean(el.getAttribute("alt") || el.getAttribute("aria-label") || el.getAttribute("title") || "");
            if (imgLbl && !isHiddenNode(el)) {
              const r = el.getBoundingClientRect();
              if (r.width >= 4 && r.height >= 4) {
                candidates.push({ el, role: "image", tag, label: imgLbl, rect: toScaledRect(r), elType: undefined, idx: candidates.length });
              }
            }
          } else if (el.matches && el.matches(SEL) && !isHiddenNode(el)) {
            const r = el.getBoundingClientRect();
            if (r.width >= 2 && r.height >= 2) {
              const pInt = el.parentElement && el.parentElement.closest && el.parentElement.closest('button,a[href],[role="button"],[role="link"]');
              if (!pInt || !seenInteractive.has(pInt)) {
                const label = getLabel(el);
                if (label || tag === "input" || tag === "textarea" || tag === "select" || el.isContentEditable || rawRole === "textbox") {
                  seenInteractive.add(el);
                  const role = rawRole || (tag === "input" || tag === "textarea" || el.isContentEditable ? "input" : tag);
                  const elType = tag === "input" ? (el.getAttribute("type") || "text").toLowerCase() : undefined;
                  candidates.push({ el, role, tag, label, rect: toScaledRect(r), elType, idx: candidates.length });
                }
              }
            }
          }
        } else if (node.nodeType === Node.TEXT_NODE) {
          const txt = clean(node.nodeValue || "", 240);
          const parent = node.parentElement;
          if (txt && parent && !isHiddenNode(parent)) {
            // Skip text already emitted verbatim as its enclosing interactive control's label
            const encInt = parent.closest ? parent.closest('button,a[href],[role="button"],[role="link"],[role="tab"]') : null;
            const skipDup = encInt && seenInteractive.has(encInt) && clean(getLabel(encInt), 240) === txt;
            if (!skipDup) {
              try {
                const range = document.createRange();
                range.selectNodeContents(node);
                const r = range.getBoundingClientRect();
                if (r.width >= 2 && r.height >= 2) {
                  candidates.push({ el: parent, role: "text", tag: "text", label: txt, rect: toScaledRect(r), elType: undefined, idx: candidates.length });
                }
              } catch (_) {}
            }
          }
        }
        node = walker.nextNode();
      }

      let selected = candidates;
      if (candidates.length > maxEl) {
        const rightPane = [];
        const leftInteractive = [];
        const leftOther = [];
        for (const c of candidates) {
          if (c.rect.x >= 360) {
            rightPane.push(c);
          } else if (c.role !== "text" && c.role !== "image") {
            leftInteractive.push(c);
          } else {
            leftOther.push(c);
          }
        }
        const picked = [];
        // Reserve budget for interactive controls + right-pane nodes (x >= 360) first
        const rightInteractive = rightPane.filter((c) => c.role !== "text" && c.role !== "image");
        const rightText = rightPane.filter((c) => c.role === "text" || c.role === "image");
        for (const grp of [rightInteractive, leftInteractive, rightText, leftOther]) {
          for (const c of grp) {
            if (picked.length >= maxEl) break;
            picked.push(c);
          }
          if (picked.length >= maxEl) break;
        }
        picked.sort((a, b) => a.idx - b.idx);
        selected = picked;
      }

      for (const c of selected) {
        emitItem(c.el, c.role, c.tag, c.label, c.rect, c.elType);
      }
    } else {
      const raw = [];
      collectFromRoot(document, false, raw, new Set());
      const seen = new Set();

      for (let i = 0; i < raw.length && elements.length < maxEl; i++) {
        const [el, inShadow] = raw[i];
        if (!el || !(el instanceof Element)) continue;
        if (el.closest && el.closest('[aria-hidden="true"],[hidden],template,script,style,noscript')) continue;
        const r = el.getBoundingClientRect();
        if (r.width < 2 || r.height < 2) continue;
        const st = window.getComputedStyle(el);
        if (st.display === "none" || st.visibility === "hidden" || st.opacity === "0") continue;
        seen.add(el);
        const pInt = el.parentElement && el.parentElement.closest && el.parentElement.closest('button,a[href],[role="button"],[role="link"]');
        if (pInt && seen.has(pInt)) continue;
        const label = getLabel(el);
        const tag = el.tagName.toLowerCase();
        const rawRole = (el.getAttribute("role") || "").toLowerCase();
        if (!label && tag !== "input" && tag !== "textarea" && tag !== "select" && !el.isContentEditable && rawRole !== "textbox") continue;

        const id = assignId(el);
        const role = rawRole || (tag === "input" || tag === "textarea" || el.isContentEditable ? "input" : tag);
        const ref = `e${id}`;
        const elType = tag === "input" ? (el.getAttribute("type") || "text").toLowerCase() : undefined;
        const rect = toScaledRect(r);
        const ariaChecked = el.getAttribute ? el.getAttribute("aria-checked") : null;
        const propChecked = (typeof el.checked === "boolean") ? el.checked : undefined;
        const item = {
          ref, tag, role, label,
          type: elType,
          shadow: inShadow || undefined,
          rect,
          bounds: [rect.x, rect.y, rect.x + rect.w, rect.y + rect.h],
        };
        if (ariaChecked !== null && ariaChecked !== "") item.aria_checked = ariaChecked;
        if (propChecked !== undefined) item.checked = propChecked;
        elements.push(item);
        const line = `[@${ref}] ${role} "${label}"`;
        lines.push(line);
        curLines.set(id, line);
      }
    }

    for (const [id, el] of S.idToEl.entries()) {
      if (!liveIds.has(id) && !el.isConnected) S.idToEl.delete(id);
    }

    const added = [];
    const removed = [];
    for (const [id, line] of curLines.entries()) {
      if (S.lastLines.get(id) !== line) added.push(line);
    }
    for (const id of S.lastLines.keys()) {
      if (!curLines.has(id)) removed.push(`-@e${id}`);
    }
    const prevSeq = S.seq;
    S.seq += 1;
    S.lastLines = curLines;

    const diffLines = [...added, ...removed];
    const isInc = wantDiff && prevSeq > 0;
    const body = isInc
      ? (diffLines.length ? `[DIFF seq=${prevSeq}->${S.seq}]\n` + diffLines.join("\n") : `[NO_DOM_CHANGES seq=${S.seq}]`)
      : lines.join("\n");

    const bodyText = opts.include_text
      ? String(document.body?.innerText || "").slice(0, Number(opts.max_text_chars || 24000))
      : undefined;

    return {
      ok: true,
      title: document.title,
      url: location.href,
      seq: S.seq,
      dom_ordered: wantRichDom,
      viewport_width: vw,
      incremental: isInc,
      element_count: elements.length,
      elements,
      body_text: bodyText,
      diff_text: diffLines.join("\n"),
      snapshot_text: `Page: ${clean(document.title, 120)}\nURL: ${location.href}\n---\n${body}`,
    };
  }

  function resolveEl(rawTarget) {
    const t = String(rawTarget || "").trim();
    if (!t) return document.activeElement || document.body;
    const m = t.match(/^@?e(\d+)$/i);
    if (m) {
      const el = S.idToEl.get(Number(m[1]));
      if (el && el.isConnected) return el;
      return null;
    }
    try { return document.querySelector(t); } catch (_) { return null; }
  }

  function dispatchTapEvents(target) {
    const r = target.getBoundingClientRect ? target.getBoundingClientRect() : { x: 0, y: 0, width: 10, height: 10 };
    const cx = Math.round(r.x + (r.width || 10) / 2);
    const cy = Math.round(r.y + (r.height || 10) / 2);
    const evInit = { bubbles: true, cancelable: true, composed: true, view: window, clientX: cx, clientY: cy, button: 0, buttons: 1 };
    target.focus && target.focus();
    try { target.dispatchEvent(new PointerEvent("pointerdown", Object.assign({ pointerId: 1, pointerType: "touch", isPrimary: true }, evInit))); } catch (_) {}
    try { target.dispatchEvent(new MouseEvent("mousedown", evInit)); } catch (_) {}
    try { target.dispatchEvent(new PointerEvent("pointerup", Object.assign({ pointerId: 1, pointerType: "touch", isPrimary: true, buttons: 0 }, evInit))); } catch (_) {}
    try { target.dispatchEvent(new MouseEvent("mouseup", Object.assign({}, evInit, { buttons: 0 }))); } catch (_) {}
    target.click();
  }

  function promoteClickTarget(el) {
    if (!el || !el.closest) return el;
    const semantic = el.closest('button,a[href],[role="button"],[role="link"],[role="option"],[role="listitem"],[role="row"],[role="tab"],[role="gridcell"],div[tabindex="0"]');
    if (semantic) return semantic;
    let p = el;
    for (let i = 0; i < 4 && p && p !== document.body; i++) {
      try {
        if (window.getComputedStyle(p).cursor === "pointer") return p;
      } catch (_) {}
      p = p.parentElement;
    }
    return el.closest('[role="none"]') || el;
  }

  async function runAct(msg) {
    const action = String(msg.action || "click").toLowerCase();
    const val = String(msg.value || "");
    if (action === "scroll" && !msg.target) {
      const step = Math.round((window.innerHeight || 700) * 0.75);
      window.scrollBy({ top: val === "up" ? -step : step, behavior: "instant" });
      return { ok: true, action: "scroll", scroll_y: Math.round(window.scrollY) };
    }
    if (action === "locate" || action === "locate_file_trigger") {
      let targetEl = msg.target ? resolveEl(msg.target) : null;
      let isFileInput = false;
      if (!targetEl && action === "locate_file_trigger") {
        const fi = document.querySelector('input[type="file"]');
        if (fi) {
          const fr = fi.getBoundingClientRect ? fi.getBoundingClientRect() : null;
          if (fr && fr.width >= 4 && fr.height >= 4) {
            targetEl = fi;
            isFileInput = true;
          }
        }
        if (!targetEl) {
          const triggerRe = /^(add video|agregar video|upload video|subir video|upload media|subir archivo)$/i;
          const broadRe = /add video|agregar video|upload video|subir video|upload media|add photo|add media/i;
          const cands = document.querySelectorAll('button,[role="button"],a[href],div[tabindex="0"],span[role="button"]');
          let fallbackCand = null;
          for (let i = 0; i < cands.length; i++) {
            const cand = cands[i];
            const lbl = getLabel(cand);
            if (!lbl) continue;
            const r = cand.getBoundingClientRect ? cand.getBoundingClientRect() : null;
            if (!r || r.width < 2 || r.height < 2) continue;
            const st = window.getComputedStyle(cand);
            if (st.display === "none" || st.visibility === "hidden" || st.opacity === "0") continue;
            if (triggerRe.test(lbl)) { targetEl = cand; break; }
            if (!fallbackCand && broadRe.test(lbl)) fallbackCand = cand;
          }
          if (!targetEl) targetEl = fallbackCand;
        }
      }
      if (!targetEl) {
        return { ok: false, error: action === "locate_file_trigger" ? "No file upload trigger found on page" : `Target not found: ${msg.target}` };
      }
      if (targetEl.scrollIntoView) targetEl.scrollIntoView({ block: "center", inline: "center", behavior: "instant" });
      await new Promise((res) => requestAnimationFrame(() => requestAnimationFrame(res)));
      const r = targetEl.getBoundingClientRect();
      const vw = window.innerWidth || 412;
      const vh = window.innerHeight || 824;
      const cx = r.left + r.width / 2;
      const cy = r.top + r.height / 2;
      const nx = Math.min(0.99, Math.max(0.01, cx / vw));
      const ny = Math.min(0.99, Math.max(0.01, cy / vh));
      return {
        ok: true,
        action,
        nx,
        ny,
        css_x: Math.round(cx),
        css_y: Math.round(cy),
        vw: Math.round(vw),
        vh: Math.round(vh),
        tag: targetEl.tagName.toLowerCase(),
        label: getLabel(targetEl),
        is_file_input: isFileInput,
      };
    }
    if (action === "click_file_input") {
      let fi = msg.target ? resolveEl(msg.target) : null;
      if (!fi || fi.tagName.toLowerCase() !== "input" || (fi.type || "").toLowerCase() !== "file") {
        fi = document.querySelector('input[type="file"]');
      }
      if (!fi) {
        const triggerRe = /add video|agregar video|upload video|subir video|add photo|add media/i;
        const cands = document.querySelectorAll('button,[role="button"],a[href],div[tabindex="0"],span[role="button"]');
        for (let i = 0; i < cands.length; i++) {
          const cand = cands[i];
          const lbl = getLabel(cand);
          if (!lbl || !triggerRe.test(lbl)) continue;
          const r = cand.getBoundingClientRect ? cand.getBoundingClientRect() : null;
          if (!r || r.width < 2 || r.height < 2) continue;
          const st = window.getComputedStyle(cand);
          if (st.display === "none" || st.visibility === "hidden" || st.opacity === "0") continue;
          dispatchTapEvents(cand);
          break;
        }
        const deadline = Date.now() + 2500;
        while (!fi && Date.now() < deadline) {
          await new Promise((res) => setTimeout(res, 150));
          fi = document.querySelector('input[type="file"]');
        }
      }
      if (!fi) return { ok: false, error: "No <input type=file> found on page" };
      fi.click();
      return { ok: true, action: "click_file_input", tag: "input", url: location.href };
    }
    let el = resolveEl(msg.target);
    if (!el) return { ok: false, error: `Target not found: ${msg.target}` };
    if (el.scrollIntoView) el.scrollIntoView({ block: "center", behavior: "instant" });
    if (action === "click" || action === "tap") {
      // Promote text-span/image clicks to their enclosing React row/button/listitem/cursor-pointer container
      const clickTarget = promoteClickTarget(el);
      dispatchTapEvents(clickTarget);
      return { ok: true, action: "click", tag: clickTarget.tagName.toLowerCase(), url: location.href };
    }
    if (action === "fill" || action === "type") {
      // Promote Meta/Lexical placeholder text overlays ("Let viewers know...", "Reply in Messenger...")
      // to their enclosing or sibling [contenteditable="true"] / [role="textbox"] / input / textarea!
      const isEditableEl = (n) => !!n && (
        n instanceof HTMLInputElement ||
        n instanceof HTMLTextAreaElement ||
        n.isContentEditable ||
        (n.getAttribute && (n.getAttribute("contenteditable") === "true" || n.getAttribute("role") === "textbox"))
      );
      if (!isEditableEl(el)) {
        const editableSel = '[contenteditable="true"],[role="textbox"],textarea,input:not([type="hidden"]):not([type="file"])';
        let found = el.closest ? el.closest(editableSel) : null;
        let cur = el.parentElement;
        for (let depth = 0; !found && cur && depth < 4; depth++) {
          found = cur.querySelector(editableSel);
          cur = cur.parentElement;
        }
        if (found) el = found;
      }
      el.focus && el.focus();
      if (el instanceof HTMLInputElement || el instanceof HTMLTextAreaElement) {
        const proto = el instanceof HTMLTextAreaElement ? HTMLTextAreaElement.prototype : HTMLInputElement.prototype;
        const setter = Object.getOwnPropertyDescriptor(proto, "value")?.set;
        if (setter) setter.call(el, val); else el.value = val;
        el.dispatchEvent(new InputEvent("input", { bubbles: true, inputType: "insertText", data: val }));
        el.dispatchEvent(new Event("change", { bubbles: true }));
        if (msg.submit) {
          el.dispatchEvent(new KeyboardEvent("keydown", { key: "Enter", code: "Enter", keyCode: 13, bubbles: true }));
          el.dispatchEvent(new KeyboardEvent("keyup", { key: "Enter", code: "Enter", keyCode: 13, bubbles: true }));
          if (el.form && el.form.requestSubmit) { try { el.form.requestSubmit(); } catch (_) {} }
        }
        return { ok: true, action: "fill", chars: val.length };
      }
      const isRichEditable = el.isContentEditable ||
        el.getAttribute("contenteditable") === "true" ||
        el.getAttribute("role") === "textbox";
      if (isRichEditable) {
        const selectAllInEl = () => {
          el.focus && el.focus();
          try {
            const sel = window.getSelection();
            if (sel) {
              const range = document.createRange();
              range.selectNodeContents(el);
              sel.removeAllRanges();
              sel.addRange(range);
            }
          } catch (_) {}
        };
        const readActual = () => (el.innerText || el.textContent || "").trim();
        const needle = val.trim().slice(0, 20);
        const matchesTyped = () => {
          const cur = readActual();
          return needle.length === 0 ? cur.length === 0 : cur.includes(needle);
        };

        // 1-4: Focus, select-all, beforeinput/delete, and execCommand('insertText') for Lexical EditorState
        selectAllInEl();
        try {
          el.dispatchEvent(new InputEvent("beforeinput", { bubbles: true, cancelable: true, inputType: "deleteContentBackward" }));
        } catch (_) {}
        if (readActual().length > 0) {
          try {
            document.execCommand("selectAll", false, null);
            document.execCommand("delete", false, null);
          } catch (_) {}
          selectAllInEl();
        }
        let method = "execCommand_insertText";
        try {
          document.execCommand("insertText", false, val);
        } catch (_) {}

        // 5: Verify Lexical EditorState accepted text; fallback to DataTransfer paste + insertFromPaste
        if (!matchesTyped()) {
          method = "clipboard_paste";
          selectAllInEl();
          try {
            const dt = new DataTransfer();
            dt.setData("text/plain", val);
            el.dispatchEvent(new ClipboardEvent("paste", { bubbles: true, cancelable: true, clipboardData: dt }));
            if (!matchesTyped()) {
              el.dispatchEvent(new InputEvent("beforeinput", { bubbles: true, cancelable: true, inputType: "insertFromPaste", data: val, dataTransfer: dt }));
            }
          } catch (_) {}
        }

        // 6: Only fall back to raw textContent mutation if BOTH insertText and paste failed
        if (!matchesTyped()) {
          method = "raw_textContent_fallback";
          el.textContent = val;
          el.dispatchEvent(new InputEvent("input", { bubbles: true, inputType: "insertText", data: val }));
        }

        if (msg.submit) {
          el.dispatchEvent(new KeyboardEvent("keydown", { key: "Enter", code: "Enter", keyCode: 13, bubbles: true }));
          el.dispatchEvent(new KeyboardEvent("keyup", { key: "Enter", code: "Enter", keyCode: 13, bubbles: true }));
        }
        const finalText = readActual();
        return {
          ok: true,
          action: "fill",
          tag: "contenteditable",
          typed: finalText,
          actual_len: finalText.length,
          chars: val.length,
          method,
        };
      }
      return { ok: false, error: `Element <${el.tagName.toLowerCase()}> is not fillable` };
    }
    return { ok: false, error: `Unsupported mobile browser action: ${action}` };
  }

  function handleStationCmd(msg) {
    const cmd = String((msg && msg.cmd) || "").toLowerCase();
    if (cmd === "ping") {
      return { ok: true, pong: true, url: location.href, readyState: document.readyState };
    }
    if (cmd === "snapshot") return runSnapshot(msg);
    if (cmd === "act") return runAct(msg);
    if (cmd === "read") {
      return {
        ok: true,
        title: document.title,
        url: location.href,
        text: (document.body?.innerText || "").slice(0, Number(msg.max_chars || 30000)),
      };
    }
    return { ok: false, error: `Unknown extension cmd: ${cmd}` };
  }

  browser.runtime.onMessage.addListener((msg) => Promise.resolve(handleStationCmd(msg)));

  // Direct per-GeckoSession native port with exponential backoff reconnect (immune to Activity pause/headless!)
  let directPort = null;
  let directBackoffMs = 1000;
  let directReconnectTimer = null;

  function scheduleDirectReconnect() {
    if (directReconnectTimer !== null) return;
    const delay = directBackoffMs;
    directBackoffMs = Math.min(directBackoffMs * 2, 15000);
    directReconnectTimer = setTimeout(() => {
      directReconnectTimer = null;
      connectDirectPort();
    }, delay);
  }

  function connectDirectPort() {
    if (directReconnectTimer !== null) {
      clearTimeout(directReconnectTimer);
      directReconnectTimer = null;
    }
    try {
      const nextPort = browser.runtime.connectNative("station_v3");
      directPort = nextPort;
      const connectedAt = Date.now();
      nextPort.onMessage.addListener(async (msg) => {
        directBackoffMs = 1000;
        const reqId = msg && msg.req_id;
        try {
          const res = await Promise.resolve(handleStationCmd(msg));
          nextPort.postMessage(Object.assign({ req_id: reqId }, res));
        } catch (err) {
          try {
            nextPort.postMessage({ req_id: reqId, ok: false, error: String(err && err.message ? err.message : err) });
          } catch (_) {}
        }
      });
      nextPort.onDisconnect.addListener(() => {
        if (directPort === nextPort) directPort = null;
        if (Date.now() - connectedAt > 5000) directBackoffMs = 1000;
        scheduleDirectReconnect();
      });
    } catch (_) {
      directPort = null;
      scheduleDirectReconnect();
    }
  }

  connectDirectPort();
})();
