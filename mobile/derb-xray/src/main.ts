import "./style.css";
import {
  connectUsbPhone,
  isWebUsbSupported,
  probeRawUsbDevice,
  type ConnectedPhone,
} from "./adbClient";
import {
  buildDemoReport,
  runFullDiagnostics,
  triggerScreenTest,
  type DiagnosticReport,
  type ScanProgress,
} from "./diagnostics";

if ("serviceWorker" in navigator) {
  navigator.serviceWorker.register("/sw.js").catch(() => {});
}

interface AppState {
  phone: ConnectedPhone | null;
  busy: boolean;
  statusMsg: string;
  errorMsg: string;
  progress: ScanProgress | null;
  report: DiagnosticReport | null;
  actionToast: string;
}

const state: AppState = {
  phone: null,
  busy: false,
  statusMsg: "",
  errorMsg: "",
  progress: null,
  report: null,
  actionToast: "",
};

function esc(s: string): string {
  return s
    .replace(/&/g, "&amp;")
    .replace(/</g, "&lt;")
    .replace(/>/g, "&gt;")
    .replace(/"/g, "&quot;");
}

function formatPlainTextReport(r: DiagnosticReport): string {
  const lines = [
    `=== DERB X-RAY REPORT (${r.timestamp}) ===`,
    `Device: ${r.deviceTitle} | Serial: ${r.serial}`,
    `Specs: ${r.ramGb}GB RAM / ${r.storageGb}GB | SoC: ${r.socLabel} | Android ${r.androidVersion} (${r.securityPatch})`,
    `Score: ${r.score}/100 | Verdict: ${r.verdictTitle}`,
  ];
  if (r.criticalAlerts.length) {
    lines.push("CRITICAL:", ...r.criticalAlerts.map((a) => `  - ${a}`));
  }
  if (r.warnings.length) {
    lines.push("WARNINGS:", ...r.warnings.map((w) => `  - ${w}`));
  }
  for (const s of r.sections) {
    lines.push(`\n[${s.title}] (${s.severity.toUpperCase()}) ${s.summary}`);
    for (const f of s.findings) {
      lines.push(`  • ${f.label}: ${f.value}`);
    }
  }
  return lines.join("\n");
}

function render() {
  const root = document.getElementById("app");
  if (!root) return;

  const supported = isWebUsbSupported();
  const r = state.report;

  root.innerHTML = `
    <main class="shell">
      <header class="header">
        <div class="brand">
          <span class="brand-badge">USB-C X-RAY</span>
          <div>
            <h1>فاحص درب غلف</h1>
            <p class="sub">فحص هاردوير شامل بالـ USB قبل ما تخرج الفلوس</p>
          </div>
        </div>
      </header>

      <section class="card">
        ${
          !supported
            ? `<div class="status-banner error">⚠️ هاد المتصفح ما كيدعمش WebUSB. حلّ الرابط فـ <strong>Google Chrome</strong> على Android أو الحاسوب.</div>`
            : ""
        }

        ${
          !state.phone
            ? `
          <button id="btn-connect" class="btn btn-primary" ${state.busy || !supported ? "disabled" : ""}>
            🔌 ربط التيليفون الجديد وبدء الفحص الشامل (35 ثانية)
          </button>
          <ol class="steps-list">
            <li>فالتيليفون الجديد: <strong>Settings -> About phone</strong> واضغط 7 المرات على <strong>Build number</strong>.</li>
            <li>دخل لـ <strong>Developer options</strong> وشعل <strong>USB debugging</strong> (إلا تفرماطا التيليفون راه كيتطفا أوتوماتيكياً!).</li>
            <li>فـ <strong>تيليفونك نتا (Redmi)</strong>: هبط الإشعارات -> اضغط على إشعار <strong>USB</strong> -> اختار <strong>USB controlled by: This device</strong> (باش تيليفونك يكون هو الـ Host!).</li>
            <li>ضغط الزر فوق ووافق على <strong>Allow USB debugging</strong> فشاشة التيليفون الجديد.</li>
          </ol>
          <button id="btn-probe-usb" class="btn btn-secondary" style="margin-top:10px" ${state.busy || !supported ? "disabled" : ""}>
            🔍 ما بانش التيليفون؟ تيستي الكابل و OTG
          </button>
        `
            : `
          <div class="status-banner">
            ✅ متصل بـ: <strong dir="ltr">${esc(state.phone.name)}</strong> (<span dir="ltr">${esc(state.phone.serial)}</span>)
          </div>
          <div class="btn-row">
            <button id="btn-rescan" class="btn btn-primary" ${state.busy ? "disabled" : ""}>
              🔬 إعادة الفحص الكامل
            </button>
            <button id="btn-wifi5" class="btn btn-secondary" ${state.busy ? "disabled" : ""}>
              📡 تعذيب Wi-Fi (5 جولات)
            </button>
          </div>
          <div class="btn-row">
            <button id="btn-screen" class="btn btn-secondary" ${state.busy ? "disabled" : ""}>
              🖥️ فتح فحص الشاشة (*#0*#)
            </button>
            <button id="btn-disconnect" class="btn btn-secondary" ${state.busy ? "disabled" : ""}>
              ⏏️ قطع الاتصال
            </button>
          </div>
        `
        }

        ${
          state.statusMsg
            ? `<div class="status-banner" role="status" aria-live="polite">${esc(state.statusMsg)}</div>`
            : ""
        }
        ${
          state.progress
            ? `
          <div class="progress-wrap">
            <div class="progress-bar">
              <div class="progress-fill" style="width:${Math.round(
                (state.progress.step / state.progress.total) * 100
              )}%"></div>
            </div>
            <p class="sub">${esc(state.progress.label)}</p>
          </div>
        `
            : ""
        }
        ${
          state.errorMsg
            ? `<div class="status-banner error" role="alert">❌ ${esc(state.errorMsg)}</div>`
            : ""
        }
        ${
          state.actionToast
            ? `<div class="status-banner" role="status">💡 ${esc(state.actionToast)}</div>`
            : ""
        }

        ${
          !r && !state.busy
            ? `
          <div class="btn-row" style="margin-top:14px">
            <button id="btn-demo-bad" class="btn btn-secondary">👁️ مثال تيليفون مريض (S21 FE)</button>
            <button id="btn-demo-good" class="btn btn-secondary">👁️ مثال تيليفون سليم (S23)</button>
          </div>
        `
            : ""
        }
      </section>

      ${
        r
          ? `
        <section class="verdict ${r.verdict}" aria-label="النتيجة النهائية">
          <div class="verdict-top">
            <h2>${esc(r.verdictTitle)}</h2>
            <span class="score-pill">${r.score}/100</span>
          </div>
          <p>${esc(r.verdictSubtitle)}</p>
          <div class="device-meta">
            <span class="chip">${esc(r.deviceTitle)}</span>
            <span class="chip">${r.ramGb}GB RAM / ${r.storageGb}GB</span>
            <span class="chip">Android ${esc(r.androidVersion)}</span>
            <span class="chip">Patch ${esc(r.securityPatch)}</span>
          </div>
          ${
            r.criticalAlerts.length
              ? `
            <div class="alerts-box">
              <strong>🚨 أسباب الرفض القاطعة:</strong>
              <ul>${r.criticalAlerts.map((a) => `<li>${esc(a)}</li>`).join("")}</ul>
            </div>
          `
              : ""
          }
          ${
            r.warnings.length
              ? `
            <div class="alerts-box">
              <strong>⚠️ ملاحظات للنيغوسياسيون فالثمن:</strong>
              <ul>${r.warnings.map((w) => `<li>${esc(w)}</li>`).join("")}</ul>
            </div>
          `
              : ""
          }
        </section>

        <section class="accordion" aria-label="تفاصيل الفحص">
          ${r.sections
            .map(
              (sec) => `
            <details ${sec.severity !== "pass" ? "open" : ""}>
              <summary>
                <span>${sec.icon} ${esc(sec.title)}</span>
                <span class="sec-badge ${sec.severity}">${esc(sec.summary)}</span>
              </summary>
              <div class="sec-body">
                ${sec.findings
                  .map(
                    (f) => `
                  <div class="finding">
                    <div class="finding-head">
                      <span class="finding-label">${esc(f.label)}</span>
                      <span class="finding-val ${f.severity}">${esc(f.value)}</span>
                    </div>
                    ${f.note ? `<div class="finding-note">${esc(f.note)}</div>` : ""}
                  </div>
                `
                  )
                  .join("")}
                ${
                  sec.rawLog
                    ? `
                  <details style="margin-top:8px;border-width:1px">
                    <summary style="padding:8px 10px;font-size:12px">عرض اللوݣ التقني الخام (Raw ADB)</summary>
                    <pre class="raw-log">${esc(sec.rawLog)}</pre>
                  </details>
                `
                    : ""
                }
              </div>
            </details>
          `
            )
            .join("")}
        </section>

        <button id="btn-copy" class="btn btn-secondary">📋 نسخ التقرير كامل</button>
      `
          : ""
      }

      <p class="footer-note">
        كيخدم 100% محلياً على تيليفونك (حتى بلا أنترنيت من بعد أول فتح) • ما كينزل حتى ملف فتيليفون البائع
      </p>
    </main>
  `;

  document.getElementById("btn-connect")?.addEventListener("click", handleConnectAndScan);
  document.getElementById("btn-probe-usb")?.addEventListener("click", handleProbeUsb);
  document.getElementById("btn-rescan")?.addEventListener("click", () => handleScan(3));
  document.getElementById("btn-wifi5")?.addEventListener("click", () => handleScan(5));
  document.getElementById("btn-screen")?.addEventListener("click", handleScreenTest);
  document.getElementById("btn-disconnect")?.addEventListener("click", handleDisconnect);
  document.getElementById("btn-copy")?.addEventListener("click", handleCopy);
  document.getElementById("btn-demo-bad")?.addEventListener("click", () => {
    state.report = buildDemoReport("bad_s21fe");
    state.errorMsg = "";
    render();
  });
  document.getElementById("btn-demo-good")?.addEventListener("click", () => {
    state.report = buildDemoReport("good_s23");
    state.errorMsg = "";
    render();
  });
}

async function handleProbeUsb() {
  state.errorMsg = "";
  state.actionToast = "";
  try {
    state.actionToast = await probeRawUsbDevice();
  } catch (err) {
    state.errorMsg =
      "ما بان حتى جهاز فـ USB! يا إما تيليفونك ماشي Host (بدّل USB controlled by -> This device فـ Redmi) يا إما الكابل ديال الشارج فقط (ماشي Data). " +
      (err instanceof Error ? `(${err.message})` : "");
  }
  render();
}

async function handleConnectAndScan() {
  state.busy = true;
  state.errorMsg = "";
  state.actionToast = "";
  state.report = null;
  render();

  try {
    const phone = await connectUsbPhone((msg) => {
      state.statusMsg = msg;
      render();
    });
    state.phone = phone;
    state.statusMsg = "تم الاتصال! جاري الفحص الشامل...";
    render();
    await handleScan(3);
  } catch (err) {
    state.errorMsg = err instanceof Error ? err.message : String(err);
    state.statusMsg = "";
    state.busy = false;
    state.progress = null;
    render();
  }
}

async function handleScan(wifiRounds: number) {
  if (!state.phone) return;
  state.busy = true;
  state.errorMsg = "";
  state.actionToast = "";
  render();

  try {
    const report = await runFullDiagnostics(
      state.phone,
      (p) => {
        state.progress = p;
        state.statusMsg = p.label;
        render();
      },
      wifiRounds
    );
    state.report = report;
    state.statusMsg = `✅ سالا الفحص (${report.timestamp})`;
  } catch (err) {
    state.errorMsg = `توقف الفحص: ${err instanceof Error ? err.message : String(err)}`;
  } finally {
    state.busy = false;
    state.progress = null;
    render();
  }
}

async function handleScreenTest() {
  if (!state.phone) return;
  try {
    state.actionToast = await triggerScreenTest(
      state.phone,
      state.report?.brand || ""
    );
  } catch (err) {
    state.errorMsg = err instanceof Error ? err.message : String(err);
  }
  render();
}

async function handleDisconnect() {
  if (state.phone) {
    await state.phone.disconnect();
  }
  state.phone = null;
  state.statusMsg = "تم قطع اتصال USB بنجاح. تقدر تحيد الكابل وتطفي USB Debugging.";
  state.actionToast = "";
  render();
}

async function handleCopy() {
  if (!state.report) return;
  try {
    await navigator.clipboard.writeText(formatPlainTextReport(state.report));
    state.actionToast = "تم نسخ التقرير الكامل بنجاح!";
  } catch {
    state.actionToast = "ما قدرش ينسخ أوتوماتيكياً.";
  }
  render();
}

render();
