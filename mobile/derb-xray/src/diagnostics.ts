import type { ConnectedPhone } from "./adbClient";

export type Severity = "pass" | "warn" | "fail";

export interface CheckFinding {
  label: string;
  value: string;
  severity: Severity;
  note?: string;
}

export interface DiagnosticSection {
  id: string;
  title: string;
  icon: string;
  severity: Severity;
  summary: string;
  findings: CheckFinding[];
  rawLog?: string;
}

export interface DiagnosticReport {
  timestamp: string;
  deviceTitle: string;
  brand: string;
  model: string;
  serial: string;
  socLabel: string;
  ramGb: number;
  storageGb: number;
  androidVersion: string;
  securityPatch: string;
  score: number;
  verdict: "BUY" | "NEGOTIATE" | "WALK_AWAY";
  verdictTitle: string;
  verdictSubtitle: string;
  criticalAlerts: string[];
  warnings: string[];
  sections: DiagnosticSection[];
}

export interface ScanProgress {
  step: number;
  total: number;
  label: string;
}

const SOC_MAP: Record<string, { name: string; risk: Severity; note?: string }> = {
  sm8350: {
    name: "Snapdragon 888 (SM8350)",
    risk: "warn",
    note: "معالج معروف بالسخونة — رد البال للويفي والباطري (نفس عائلة S21 FE).",
  },
  lahaina: {
    name: "Snapdragon 888 (lahaina)",
    risk: "warn",
    note: "معالج معروف بالسخونة — فحص الويفي والباطري ضروري جداً.",
  },
  sm8450: {
    name: "Snapdragon 8 Gen 1 (SM8450)",
    risk: "warn",
    note: "معالج كيسخن (Samsung 4nm) — تحقق مزيان من الحرارة والباطري والويفي.",
  },
  taro: {
    name: "Snapdragon 8 Gen 1 / 8+ Gen 1 (taro)",
    risk: "pass",
    note: "تحقق واش 8+ Gen 1 (ممتاز) ولا 8 Gen 1 العادي (كيسخن شوية).",
  },
  sm8475: {
    name: "Snapdragon 8+ Gen 1 (TSMC)",
    risk: "pass",
    note: "معالج TSMC بارد وممتاز.",
  },
  sm8550: {
    name: "Snapdragon 8 Gen 2 (TSMC)",
    risk: "pass",
    note: "من أبرد وأثبت المعالجات (فئة S23)!",
  },
  kalama: {
    name: "Snapdragon 8 Gen 2 (kalama)",
    risk: "pass",
    note: "معالج TSMC ممتاز وبارد جداً!",
  },
  sm8650: {
    name: "Snapdragon 8 Gen 3",
    risk: "pass",
    note: "فلاكشيب حديث وقوي جداً.",
  },
  sm8635: {
    name: "Snapdragon 8s Gen 3",
    risk: "pass",
    note: "قوي وبارد (فئة Poco F6).",
  },
  sm7475: {
    name: "Snapdragon 7+ Gen 2 (TSMC)",
    risk: "pass",
    note: "معالج خارق وبارد (Poco F5).",
  },
  sm7435: {
    name: "Snapdragon 7s Gen 2",
    risk: "pass",
    note: "مستقر وبارد (Redmi Note 13 Pro 5G).",
  },
  s5e9925: {
    name: "Exynos 2200",
    risk: "warn",
    note: "معالج S22/S23 FE الأوروبي — كيسخن واستهلاك باطري أعلى.",
  },
  s5e8835: {
    name: "Exynos 1380 (A54)",
    risk: "pass",
    note: "متوسط مستقر وبارد للاستعمال اليومي.",
  },
  s5e8845: {
    name: "Exynos 1480 (A55)",
    risk: "pass",
    note: "معالج A55 بارد وعملي جداً.",
  },
  gs201: {
    name: "Google Tensor G2 (Pixel 7 / 7a / 7 Pro)",
    risk: "pass",
    note: "ممتاز للـ AI والكاميرا وأندرويد خام.",
  },
  zuma: {
    name: "Google Tensor G3 (Pixel 8 / 8a / 8 Pro)",
    risk: "pass",
    note: "حديث مع تحديثات حتى 2030.",
  },
  mt6896: {
    name: "Dimensity 8200-Ultra (TSMC 4nm)",
    risk: "pass",
    note: "بارد وممتاز (Xiaomi 13T).",
  },
  mt6897: {
    name: "Dimensity 8300-Ultra",
    risk: "pass",
    note: "أداء خارق (Poco X6 Pro).",
  },
  mt6899: {
    name: "Dimensity 8400-Ultra",
    risk: "pass",
    note: "جيل 2025/2026 قوي جداً (Poco X7 Pro).",
  },
  mt6985: {
    name: "Dimensity 9200+ (Xiaomi 13T Pro)",
    risk: "pass",
    note: "معالج فلاكشيب قوي جداً.",
  },
  mt6789: {
    name: "MediaTek Helio G99 (4G فقط!)",
    risk: "warn",
    note: "⚠️ معالج 4G اقتصادي — تأكد ما كيبيعش ليك نسخة 4G بثمن 5G!",
  },
};

function roundRamGb(kb: number): number {
  const gb = kb / 1024 / 1024;
  for (const tier of [3, 4, 6, 8, 12, 16, 24]) {
    if (gb <= tier - 0.15) return tier;
  }
  return Math.ceil(gb);
}

function roundStorageGb(kb: number): number {
  const gb = kb / 1024 / 1024;
  if (gb < 40) return 32;
  if (gb < 80) return 64;
  if (gb < 160) return 128;
  if (gb < 320) return 256;
  if (gb < 650) return 512;
  return 1024;
}

function sleep(ms: number): Promise<void> {
  return new Promise((r) => setTimeout(r, ms));
}

function worstSeverity(list: Severity[]): Severity {
  if (list.includes("fail")) return "fail";
  if (list.includes("warn")) return "warn";
  return "pass";
}

function parseKv(text: string): Record<string, string> {
  const map: Record<string, string> = {};
  for (const line of text.split("\n")) {
    const idx = line.indexOf("=");
    if (idx > 0) {
      map[line.slice(0, idx).trim()] = line.slice(idx + 1).trim();
    }
  }
  return map;
}

export async function runFullDiagnostics(
  phone: ConnectedPhone,
  onProgress?: (p: ScanProgress) => void,
  wifiRounds = 3
): Promise<DiagnosticReport> {
  const TOTAL = 6;
  const criticalAlerts: string[] = [];
  const warnings: string[] = [];
  let score = 100;

  const penalize = (pts: number, msg: string, critical = false) => {
    score = Math.max(0, score - pts);
    if (critical) criticalAlerts.push(msg);
    else warnings.push(msg);
  };

  // ==================== 1. IDENTITY & HARDWARE SPECS ====================
  onProgress?.({ step: 1, total: TOTAL, label: "1/6 — قراءة الهوية، المعالج، الرام، والمساحة..." });
  const idRaw = await phone.shell(`
echo "brand=$(getprop ro.product.brand)"
echo "model=$(getprop ro.product.model)"
echo "market=$(getprop ro.product.marketname)"
echo "vmarket=$(getprop ro.product.vendor.marketname)"
echo "device=$(getprop ro.product.device)"
echo "android=$(getprop ro.build.version.release)"
echo "sdk=$(getprop ro.build.version.sdk)"
echo "patch=$(getprop ro.build.version.security_patch)"
echo "build=$(getprop ro.build.display.id)"
echo "platform=$(getprop ro.board.platform)"
echo "soc=$(getprop ro.soc.model)"
echo "chip=$(getprop ro.hardware.chipname)"
echo "csc=$(getprop ro.csc.sales_code)"
echo "country=$(getprop ro.csc.country_code)"
echo "sku=$(getprop ro.boot.hardware.sku)"
echo "carrier=$(getprop ro.carrier)"
echo "memkb=$(awk '/MemTotal/{print $2}' /proc/meminfo 2>/dev/null)"
echo "datakb=$(df -k /data 2>/dev/null | tail -n 1 | awk '{print $2}')"
echo "availkb=$(df -k /data 2>/dev/null | tail -n 1 | awk '{print $4}')"
echo "uptime=$(uptime 2>/dev/null)"
`);
  const id = parseKv(idRaw);
  const brand = id.brand || "Android";
  const model = id.model || phone.name;
  const market = id.market || id.vmarket || model;
  const deviceTitle = market.toLowerCase().includes(brand.toLowerCase())
    ? `${market} (${model})`
    : `${brand} ${market} (${model})`;

  const ramKb = parseInt(id.memkb || "0", 10) || 0;
  const ramGb = ramKb ? roundRamGb(ramKb) : 0;
  const dataKb = parseInt(id.datakb || "0", 10) || 0;
  const storageGb = dataKb ? roundStorageGb(dataKb) : 0;

  const socKeys = [id.soc, id.chip, id.platform]
    .map((x) => (x || "").toLowerCase().trim())
    .filter(Boolean);
  let socInfo = {
    name: [id.soc, id.chip, id.platform].filter(Boolean).join(" / ") || "غير معروف",
    risk: "pass" as Severity,
    note: undefined as string | undefined,
  };
  for (const k of socKeys) {
    if (SOC_MAP[k]) {
      socInfo = { ...SOC_MAP[k], note: SOC_MAP[k].note };
      break;
    }
  }

  const idFindings: CheckFinding[] = [
    { label: "الموديل الحقيقي", value: deviceTitle, severity: "pass" },
    {
      label: "المعالج (SoC)",
      value: socInfo.name,
      severity: socInfo.risk,
      note: socInfo.note,
    },
    {
      label: "الرام الحقيقية (RAM)",
      value: ramGb ? `${ramGb} GB (${(ramKb / 1048576).toFixed(1)} GB متاحة)` : "غير متاح",
      severity: ramGb > 0 && ramGb < 8 ? "warn" : "pass",
      note: ramGb > 0 && ramGb < 8 ? "أقل من 8 GB RAM — قليل شوية للخدمة الثقيلة و 130+ تطبيق." : undefined,
    },
    {
      label: "المساحة الحقيقية",
      value: storageGb ? `${storageGb} GB (${(dataKb / 1048576).toFixed(0)} GB usable)` : "غير متاح",
      severity: storageGb > 0 && storageGb < 128 ? "warn" : "pass",
    },
    {
      label: "السيستيم والباتش",
      value: `Android ${id.android || "?"} | Patch ${id.patch || "?"}`,
      severity: id.patch && id.patch < "2024-06-01" ? "warn" : "pass",
      note: id.patch && id.patch < "2024-06-01" ? "تحديث قديم بزاف — تحقق واش كيقبل Mise à jour." : undefined,
    },
    {
      label: "المنطقة / النسخة (CSC/SKU)",
      value: [id.csc, id.country, id.sku, id.carrier].filter(Boolean).join(" • ") || "Global",
      severity: "pass",
    },
  ];
  if (socInfo.risk === "warn") penalize(8, `المعالج ${socInfo.name}: ${socInfo.note || "معروف بالسخونة"}`);
  if (ramGb > 0 && ramGb < 8) penalize(5, `الرام غير ${ramGb} GB (أقل من 8 GB)`);

  const secIdentity: DiagnosticSection = {
    id: "identity",
    title: "الهوية والمواصفات الحقيقية",
    icon: "📱",
    severity: worstSeverity(idFindings.map((f) => f.severity)),
    summary: `${ramGb}GB RAM / ${storageGb}GB • ${socInfo.name}`,
    findings: idFindings,
    rawLog: idRaw,
  };

  // ==================== 2. TAMPER, KNOX & PIXEL BYPASS ====================
  onProgress?.({ step: 2, total: TOTAL, label: "2/6 — فحص Bootloader و Knox وكشف Pixel Bypass..." });
  const secRaw = await phone.shell(`
echo "vboot=$(getprop ro.boot.verifiedbootstate)"
echo "flashlock=$(getprop ro.boot.flash.locked)"
echo "knox=$(getprop ro.boot.warranty_bit)"
echo "oem_sys=$(getprop sys.oem_unlock_allowed)"
echo "oem_pers=$(getprop persist.sys.oem_unlock_allowed)"
echo "bootreason=$(getprop ro.boot.bootreason)"
echo "sim_state=$(getprop gsm.sim.state)"
echo "sim_op=$(getprop gsm.operator.alpha)"
echo "bypass_pkgs=$(pm list packages 2>/dev/null | grep -iE 'netguard|shizuku|vzw|verizon|att\.|tmobile\.pr\.adapt|kgclient' | tr '\n' ',')"
echo "disabled_pkgs=$(pm list packages -d 2>/dev/null | grep -iE 'oobconfig|setup|carrier|phone|telephony|kgclient|mdm' | tr '\n' ',')"
`);
  const sec = parseKv(secRaw);
  const secFindings: CheckFinding[] = [];

  const vboot = (sec.vboot || "").toLowerCase();
  const flashUnlocked = sec.flashlock === "0" || (vboot !== "" && vboot !== "green");
  secFindings.push({
    label: "Bootloader / Verified Boot",
    value: `state=${sec.vboot || "?"} | locked=${sec.flashlock || "?"}`,
    severity: flashUnlocked ? "fail" : "pass",
    note: flashUnlocked
      ? "❌ البوتلودر مفتوح أو السيستيم معدل — يقدر يحبس تطبيقات البنوك (CIH/Attijari/Google Wallet)!"
      : "مقفول وأصلي (Green).",
  });
  if (flashUnlocked) penalize(25, "البوتلودر مفتوح (VerifiedBoot غير أخضر)", true);

  if (brand.toLowerCase().includes("samsung") || sec.knox !== "") {
    const knoxTripped = sec.knox === "1";
    secFindings.push({
      label: "Samsung Knox Warranty Bit",
      value: knoxTripped ? "1 (مضروب / Tripped ❌)" : `${sec.knox || "0"} (أصلي ✅)`,
      severity: knoxTripped ? "fail" : "pass",
      note: knoxTripped ? "تيليفون تروتّا قبل — Knox مضروب للأبد." : undefined,
    });
    if (knoxTripped) penalize(25, "Samsung Knox مضروب (warranty_bit=1)", true);
  }

  const bypassPkgs = (sec.bypass_pkgs || "").toLowerCase();
  const disabledPkgs = (sec.disabled_pkgs || "").toLowerCase();
  const hasNetguard = bypassPkgs.includes("netguard") || bypassPkgs.includes("shizuku");
  const hasDisabledOob =
    disabledPkgs.includes("oobconfig") ||
    disabledPkgs.includes("kgclient") ||
    disabledPkgs.includes("carrier");
  const isPixel = brand.toLowerCase().includes("google") || model.toLowerCase().includes("pixel");
  const carrierSuspect = hasNetguard || hasDisabledOob;

  secFindings.push({
    label: "كشف Carrier-Lock / Pixel Bypass / MDM",
    value: carrierSuspect ? "⚠️ شبهة Bypass / حزم معطلة!" : "نقي — ما كاين لا NetGuard لا Bypass ✅",
    severity: carrierSuspect ? "fail" : "pass",
    note: carrierSuspect
      ? `تم رصد: ${sec.bypass_pkgs || ""} ${sec.disabled_pkgs || ""} — غالباً تيليفون مبلوكي ريزو (Verizon/AT&T) ولا KG Bypass!`
      : isPixel
      ? "باش تتيقن 100% فـ Pixel: شوف OEM Unlocking فـ Developer Options واش ماشي رمادي + جرّب SIM IAM."
      : undefined,
  });
  if (carrierSuspect) {
    penalize(35, "شبهة قوية ديال Bypass / Carrier Lock (NetGuard/Shizuku أو حزم معطلة)", true);
  }

  secFindings.push({
    label: "الشبكة ولاكارط SIM",
    value: `${sec.sim_op || "بلا SIM"} (${sec.sim_state || "?"})`,
    severity: "pass",
  });

  const secSecurity: DiagnosticSection = {
    id: "security",
    title: "الأمان، التعديل، و Pixel Bypass",
    icon: "🛡️",
    severity: worstSeverity(secFindings.map((f) => f.severity)),
    summary: carrierSuspect
      ? "خطر Bypass / Lock!"
      : flashUnlocked
      ? "Bootloader مفتوح!"
      : "سيستيم أصلي ونقي ✅",
    findings: secFindings,
    rawLog: secRaw,
  };

  // ==================== 3. BATTERY & HEAT-GUN DETECTOR ====================
  onProgress?.({ step: 3, total: TOTAL, label: "3/6 — فحص صحة الباطري، دورات الشحن، وأقصى حرارة..." });
  const batRaw = await phone.shell(`
dumpsys battery 2>/dev/null | head -n 45
echo "SYS_CYCLES=$(cat /sys/class/power_supply/battery/cycle_count 2>/dev/null || echo '')"
`);
  const getBat = (re: RegExp) => {
    const m = batRaw.match(re);
    return m ? m[1].trim() : null;
  };
  const level = getBat(/level:\s*(\d+)/i);
  const tempRaw = getBat(/temperature:\s*(\d+)/i);
  const tempC = tempRaw ? parseInt(tempRaw, 10) / 10 : null;
  const asocRaw = getBat(/mSavedBatteryAsoc:\s*(\d+)/i);
  const asoc = asocRaw ? parseInt(asocRaw, 10) : null;
  const usageRaw = getBat(/mSavedBatteryUsage:\s*(\d+)/i);
  const sysCyclesRaw = getBat(/SYS_CYCLES=(\d+)/i) || getBat(/cycle count:\s*(\d+)/i);
  const cycles = usageRaw
    ? Math.round(parseInt(usageRaw, 10) / 100)
    : sysCyclesRaw
    ? parseInt(sysCyclesRaw, 10)
    : null;
  const maxTempRaw = getBat(/mSavedBatteryMaxTemp:\s*(\d+)/i);
  const maxTempC = maxTempRaw ? parseInt(maxTempRaw, 10) / 10 : null;
  const chargeCounter = getBat(/charge counter:\s*(\d+)/i);
  const healthCode = getBat(/health:\s*(\d+)/i);

  const batFindings: CheckFinding[] = [];
  batFindings.push({
    label: "مستوى الشحن والحرارة الآن",
    value: `${level ?? "?"}% | ${tempC !== null ? `${tempC.toFixed(1)}°C` : "?"}`,
    severity: tempC !== null && tempC >= 42 ? "warn" : "pass",
    note: tempC !== null && tempC >= 42 ? "التيليفون سخون دابا فوق العادة." : undefined,
  });

  if (asoc !== null) {
    const sev: Severity = asoc < 80 ? "fail" : asoc < 87 ? "warn" : "pass";
    batFindings.push({
      label: "صحة الباطري الحقيقية (ASOC)",
      value: `${asoc}%`,
      severity: sev,
      note:
        sev === "fail"
          ? "باطري مهلوكة بزاف (<80%) — خاصها تبدال."
          : sev === "warn"
          ? "باطري متوسطة — شطر فالثمن."
          : "صحة ممتازة!",
    });
    if (sev === "fail") penalize(20, `صحة الباطري طايحة بزاف (${asoc}%)`, true);
    else if (sev === "warn") penalize(8, `صحة الباطري متوسطة (${asoc}%)`);
  }

  if (cycles !== null) {
    const sev: Severity = cycles > 1100 ? "warn" : cycles > 800 ? "warn" : "pass";
    batFindings.push({
      label: "عدد دورات الشحن (Cycles)",
      value: `~${cycles} دورة`,
      severity: sev,
      note:
        cycles > 1100
          ? "مستعمل مزيان (فوق 1100 دورة ≈ 3–4 سنين خدمة)."
          : cycles > 800
          ? "استعمال متوسط-عالي (2–3 سنين)."
          : "استعمال خفيف/مزيان!",
    });
    if (cycles > 1100) penalize(10, `باطري ضاربة ${cycles} دورة شحن`);
    else if (cycles > 800) penalize(4, `باطري ضاربة ${cycles} دورة شحن`);
  }

  if (maxTempC !== null) {
    const sev: Severity = maxTempC >= 58 ? "fail" : maxTempC >= 49 ? "warn" : "pass";
    batFindings.push({
      label: "أقصى حرارة مسجلة فحياة الباطري",
      value: `${maxTempC.toFixed(1)}°C`,
      severity: sev,
      note:
        sev === "fail"
          ? "❌ رقم خطير (>58°C)! غالباً تعرض لسخونة مفرطة أو تسخين بالـ Heat Gun فإصلاح سابق!"
          : sev === "warn"
          ? "سخن شوية قبل (49–57°C)."
          : "طبيعية وسليمة.",
    });
    if (sev === "fail") {
      penalize(25, `أقصى حرارة للباطري ${maxTempC.toFixed(1)}°C (احتمال تسخين/إصلاح سابق!)`, true);
    } else if (sev === "warn") {
      penalize(6, `أقصى حرارة مسجلة للباطري ${maxTempC.toFixed(1)}°C`);
    }
  }

  if (chargeCounter) {
    batFindings.push({
      label: "السعة المقاسة حالياً (Charge Counter)",
      value: `${Math.round(parseInt(chargeCounter, 10) / 1000)} mAh (عند ${level ?? "?"}%)`,
      severity: "pass",
    });
  }

  if (healthCode && healthCode !== "2") {
    batFindings.push({
      label: "حالة الباطري (Android Health)",
      value: `Code ${healthCode} (غير طبيعي ❌)`,
      severity: "fail",
    });
    penalize(20, `Android أبلغ على عطب فالباطري (health=${healthCode})`, true);
  }

  const secBattery: DiagnosticSection = {
    id: "battery",
    title: "الباطري وكاشف السخونة / Heat Gun",
    icon: "🔋",
    severity: worstSeverity(batFindings.map((f) => f.severity)),
    summary: [
      asoc !== null ? `صحة ${asoc}%` : `${level ?? "?"}%`,
      cycles !== null ? `${cycles} دورة` : null,
      maxTempC !== null ? `أقصى حرارة ${maxTempC.toFixed(1)}°C` : null,
    ]
      .filter(Boolean)
      .join(" • "),
    findings: batFindings,
    rawLog: batRaw,
  };

  // ==================== 4. WI-FI IC TORTURE TEST ====================
  onProgress?.({
    step: 4,
    total: TOTAL,
    label: `4/6 — اختبار تعذيب شريحة الويفي (${wifiRounds} جولات طفي/شعل + كشف Dongle_Trap)...`,
  });

  // 4A. Check historical Wi-Fi crashes BEFORE clearing logcat
  const histWifi = await phone.shell(
    `dumpsys wifi 2>/dev/null | grep -iE "CMD_STA_START_FAILURE|Dongle_Trap|EXT_TRAP|WifiNative Failure|Already restarted wifi|SingleScanListener onFailure|Recovery has been throttled" | tail -n 15`
  );
  const histLogcat = await phone.shell(
    `logcat -d 2>/dev/null | grep -iE "Dongle_Trap|EXT_TRAP|DHD_DUMP|Could not set interface flags for wlan0|Could not set interface MAC address|Failed to set WiFi interface up|WifiSelfRecovery|Vendor HAL died" | tail -n 15`
  );

  // 4B. Live N-round OFF/ON torture test
  await phone.shell("logcat -c 2>/dev/null || true");
  const roundResults: { round: number; enabled: boolean; count24: number; count5: number; bestRssi: number | null }[] = [];
  for (let r = 1; r <= wifiRounds; r++) {
    onProgress?.({
      step: 4,
      total: TOTAL,
      label: `4/6 — اختبار الويفي: الجولة ${r} من ${wifiRounds} (طفي -> شعل -> Scan)...`,
    });
    await phone.shell("cmd wifi set-wifi-enabled disabled 2>/dev/null || svc wifi disable 2>/dev/null || true");
    await sleep(2200);
    await phone.shell("cmd wifi set-wifi-enabled enabled 2>/dev/null || svc wifi enable 2>/dev/null || true");
    await sleep(5000);
    const statusOut = await phone.shell("cmd wifi status 2>/dev/null | head -n 3");
    const enabled = /wifi is enabled/i.test(statusOut);
    await phone.shell("cmd wifi start-scan 2>/dev/null || true");
    await sleep(2500);
    const scanOut = await phone.shell("cmd wifi list-scan-results 2>/dev/null | head -n 35");
    let count24 = 0;
    let count5 = 0;
    let bestRssi: number | null = null;
    for (const line of scanOut.split("\n")) {
      const m = line.match(/\s(\d{4})\s+(-\d+)\s+/);
      if (m) {
        const freq = parseInt(m[1], 10);
        const rssi = parseInt(m[2], 10);
        if (freq >= 2400 && freq < 2500) count24++;
        else if (freq >= 5000) count5++;
        if (bestRssi === null || rssi > bestRssi) bestRssi = rssi;
      }
    }
    roundResults.push({ round: r, enabled, count24, count5, bestRssi });
  }

  const liveTraps = await phone.shell(
    `logcat -d 2>/dev/null | grep -iE "Dongle_Trap|EXT_TRAP|DHD_DUMP|Could not set interface flags for wlan0|Could not set interface MAC address|Failed to set WiFi interface up|WifiSelfRecovery|Vendor HAL died|CMD_STA_START_FAILURE|Failed to start legacy HAL" | tail -n 20`
  );

  const histTrapCount = [histWifi, histLogcat]
    .join("\n")
    .split("\n")
    .filter((l) => l.trim().length > 0).length;
  const liveTrapCount = liveTraps
    .split("\n")
    .filter((l) => l.trim().length > 0).length;
  const failedRounds = roundResults.filter((r) => !r.enabled).length;
  const max24 = Math.max(0, ...roundResults.map((r) => r.count24));
  const max5 = Math.max(0, ...roundResults.map((r) => r.count5));
  const bestSignal = roundResults
    .map((r) => r.bestRssi)
    .filter((x): x is number => x !== null)
    .sort((a, b) => b - a)[0] ?? null;

  const wifiFindings: CheckFinding[] = [
    {
      label: `نتيجة ${wifiRounds} جولات طفي/شعل الويفي`,
      value: roundResults
        .map((r) => `جولة ${r.round}: ${r.enabled ? `✅ (${r.count24}×2.4G / ${r.count5}×5G)` : "❌ طاح!"}`)
        .join(" | "),
      severity: failedRounds > 0 ? "fail" : max24 + max5 === 0 ? "warn" : "pass",
    },
    {
      label: "كراشات شريحة الويفي أثناء الفحص (Dongle_Trap / HAL)",
      value: liveTrapCount > 0 ? `❌ تم رصد ${liveTrapCount} كراش فوري!` : "0 أخطاء — شريحة ثابتة ✅",
      severity: liveTrapCount > 0 ? "fail" : "pass",
      note:
        liveTrapCount > 0
          ? "❌ نفس عيب الـ S21 FE بالضبط (Wi-Fi IC مريض/كراش هاردوير) — هرب من هاد التيليفون!"
          : undefined,
    },
    {
      label: "سجل الكراشات السابقة فـ السيستيم",
      value: histTrapCount > 0 ? `⚠️ ${histTrapCount} أخطاء سابقة مسجلة` : "نقي (0 كراش سابق) ✅",
      severity: histTrapCount >= 3 ? "fail" : histTrapCount > 0 ? "warn" : "pass",
    },
    {
      label: "الأونطين والتقاط 2.4GHz و 5GHz",
      value: `2.4GHz: ${max24} شبكة | 5GHz: ${max5} شبكة | أقوى إشارة: ${bestSignal !== null ? `${bestSignal} dBm` : "—"}`,
      severity:
        max24 === 0 && max5 === 0
          ? "fail"
          : bestSignal !== null && bestSignal < -82
          ? "warn"
          : max5 === 0
          ? "warn"
          : "pass",
      note:
        max24 === 0 && max5 === 0
          ? "ما لقط حتى شبكة ويفي!"
          : max5 === 0
          ? "ما لقطش شبكات 5GHz (ممكن المكان ما فيهش 5GHz أو ضعف فالأونطين)."
          : bestSignal !== null && bestSignal < -82
          ? "إشارة ضعيفة بزاف — احتمال الأونطين الداخلية مفكوكة."
          : "الأونطين ممتازة وكتلقط 2.4GHz و 5GHz.",
    },
  ];

  if (failedRounds > 0 || liveTrapCount > 0) {
    penalize(55, "❌ فشل اختبار شريحة الويفي (Dongle_Trap / فشل تشغيل wlan0) — عيب هاردوير!", true);
  } else if (histTrapCount >= 3) {
    penalize(35, `سجل السيستيم فيه ${histTrapCount} كراشات ويفي سابقة!`, true);
  } else if (max24 === 0 && max5 === 0) {
    penalize(30, "الويفي ما لقط حتى شبكة!", true);
  }

  const secWifi: DiagnosticSection = {
    id: "wifi",
    title: "اختبار تعذيب الويفي والأونطين (Wi-Fi IC)",
    icon: "📡",
    severity: worstSeverity(wifiFindings.map((f) => f.severity)),
    summary:
      failedRounds > 0 || liveTrapCount > 0
        ? "❌ عيب هاردوير فالويفي!"
        : `داز ${wifiRounds}/${wifiRounds} بنجاح • 0 كراش ✅`,
    findings: wifiFindings,
    rawLog: [
      "=== LIVE TRAPS ===",
      liveTraps || "(none)",
      "=== HISTORICAL WIFI ERRORS ===",
      histWifi || "(none)",
      histLogcat || "(none)",
    ].join("\n"),
  };

  // ==================== 5. BLUETOOTH & NFC ====================
  onProgress?.({ step: 5, total: TOTAL, label: "5/6 — فحص Bluetooth و NFC (Google Wallet)..." });
  const radioRaw = await phone.shell(`
echo "=== BT ==="
dumpsys bluetooth_manager 2>/dev/null | grep -iE "enabled:|state:|address:" | head -n 8
echo "=== NFC ==="
pm has-feature android.hardware.nfc 2>/dev/null || echo "nfc_feat=unknown"
dumpsys nfc 2>/dev/null | grep -iE "mState=|State:" | head -n 3
`);
  const btMacMatch = radioRaw.match(/address:\s*([0-9A-Fa-f:]{17})/i);
  const btMac = btMacMatch ? btMacMatch[1] : null;
  const btInvalidMac = btMac === "00:00:00:00:00:00" || btMac === "02:00:00:00:00:00";
  const btStateOn = /state:\s*ON/i.test(radioRaw);
  const hasNfc =
    /true/i.test(radioRaw.split("=== NFC ===")[1] || "") || /mState=/i.test(radioRaw);

  const radioFindings: CheckFinding[] = [
    {
      label: "Bluetooth & MAC Address",
      value: btMac
        ? `${btStateOn ? "ON ✅" : "OFF"} | MAC: ${btMac}`
        : btStateOn
        ? "ON ✅"
        : "OFF (شعلو فالتيليفون باش تتأكد)",
      severity: btInvalidMac ? "fail" : "pass",
      note: btInvalidMac
        ? "❌ عنوان MAC ديال Bluetooth فاسد — عيب فشريحة BT/Wi-Fi!"
        : undefined,
    },
    {
      label: "NFC (Google Wallet / الأداء بالتيليفون)",
      value: hasNfc ? "موجود ومدعوم ✅" : "غير موجود ⚠️",
      severity: hasNfc ? "pass" : "warn",
    },
  ];
  if (btInvalidMac) penalize(35, "عيب في شريحة Bluetooth (MAC غير صالح)", true);
  if (!hasNfc) penalize(5, "ما فيهش NFC (ما غيخدمش Google Wallet)");

  const secRadios: DiagnosticSection = {
    id: "radios",
    title: "Bluetooth و NFC",
    icon: "📶",
    severity: worstSeverity(radioFindings.map((f) => f.severity)),
    summary: btInvalidMac
      ? "❌ مشكل Bluetooth!"
      : `BT ${btStateOn ? "ON ✅" : "OFF"} • NFC ${hasNfc ? "✅" : "⚠️"}`,
    findings: radioFindings,
    rawLog: radioRaw,
  };

  // ==================== 6. CAMERAS & FINGERPRINT (FAKE OLED CHECK) ====================
  onProgress?.({ step: 6, total: TOTAL, label: "6/6 — فحص الكاميرات وحساس البصمة (كشف الأفيشور المبدل)..." });
  const hwRaw = await phone.shell(`
echo "=== CAMERAS ==="
dumpsys media.camera 2>/dev/null | grep -iE "Number of camera devices|Camera [0-9]+:|Facing|DISCONNECTED|ERROR" | head -n 15
echo "=== FINGERPRINT ==="
dumpsys fingerprint 2>/dev/null | head -n 25
echo "=== DISPLAY ==="
wm size 2>/dev/null
dumpsys display 2>/dev/null | grep -iE "mRefreshRate|ActiveMode|DisplayModeRecord" | head -n 6
`);

  const camCountMatch = hwRaw.match(/Number of camera devices:\s*(\d+)/i);
  const camCount = camCountMatch ? parseInt(camCountMatch[1], 10) : null;
  const camError = /DISCONNECTED|CAMERA_ERROR/i.test(hwRaw);

  const fpSection = hwRaw.split("=== FINGERPRINT ===")[1]?.split("=== DISPLAY ===")[0] || "";
  const fpHasSensor = /sensorId|Fingerprint|UDFPS|udfps|product id/i.test(fpSection);
  const fpError = /calibration\s*:\s*[1-9]|sensor.*fail|hal.*null|error/i.test(fpSection) &&
    !/latest sensor status\s*:\s*0/i.test(fpSection);

  const wmSize = hwRaw.match(/Physical size:\s*([^\n]+)/i)?.[1]?.trim() || "?";
  const maxHzMatch = [...hwRaw.matchAll(/fps=(\d+(?:\.\d+)?)/gi)].map((m) => Math.round(parseFloat(m[1])));
  const maxHz = maxHzMatch.length ? Math.max(...maxHzMatch) : null;

  const hwFindings: CheckFinding[] = [
    {
      label: "وحدات الكاميرا (Camera HAL)",
      value: camCount !== null ? `${camCount} كاميرات مفعّلة ${camError ? "⚠️ خطأ!" : "✅"}` : "تم الفحص",
      severity: camError || (camCount !== null && camCount < 2) ? "fail" : "pass",
      note: camError ? "كاينة كاميرا مفصولة أو معطوبة!" : undefined,
    },
    {
      label: "حساس البصمة (Fingerprint HAL)",
      value: !fpHasSensor
        ? "⚠️ ما بانش حساس بصمة!"
        : fpError
        ? "❌ خطأ فحساس البصمة (احتمال أفيشور مبدل!)"
        : "الحساس متصل وسليم ✅",
      severity: fpError ? "fail" : !fpHasSensor ? "warn" : "pass",
      note: "سجّل بصمتك بيدك 3 المرات فالشاشة باش تتأكد 100% من الأفيشور الأصلي.",
    },
    {
      label: "دقة الشاشة والتردد (Refresh Rate)",
      value: `${wmSize}${maxHz ? ` • حتى ${maxHz}Hz` : ""}`,
      severity: "pass",
    },
  ];
  if (camError) penalize(25, "عطب أو فصل في إحدى الكاميرات!", true);
  if (fpError) penalize(25, "خطأ في حساس البصمة (شبهة أفيشور تجاري مبدل!)", true);

  const secHardware: DiagnosticSection = {
    id: "hardware",
    title: "الكاميرات، البصمة، والشاشة",
    icon: "📷",
    severity: worstSeverity(hwFindings.map((f) => f.severity)),
    summary: `${camCount ?? "?"} كاميرات • البصمة ${fpError ? "❌" : "✅"} • ${wmSize}`,
    findings: hwFindings,
    rawLog: hwRaw,
  };

  // ==================== FINAL VERDICT ====================
  let verdict: DiagnosticReport["verdict"] = "BUY";
  let verdictTitle = "✅ تيليفون نقي — شري وأنت مرتاح!";
  let verdictSubtitle = "داز فحص الويفي والباطري والأمان والهاردوير بلا حتى عيب خطير.";

  if (criticalAlerts.length > 0 || score < 60) {
    verdict = "WALK_AWAY";
    verdictTitle = "❌ خطر — هرب من هاد التيليفون!";
    verdictSubtitle =
      criticalAlerts[0] || "فيه عيوب هاردوير أو تعديلات خطيرة — ما تشريهش واخا ينقص الثمن.";
  } else if (score < 85 || warnings.length > 0) {
    verdict = "NEGOTIATE";
    verdictTitle = "⚠️ خدام مزيان — ولكن فيه ملاحظات (شطّر فالثمن!)";
    verdictSubtitle = warnings[0] || "داز الهاردوير الأساسي ولكن استعمل الملاحظات باش تنقص الثمن.";
  }

  return {
    timestamp: new Date().toLocaleTimeString("fr-MA", { hour: "2-digit", minute: "2-digit" }),
    deviceTitle,
    brand,
    model,
    serial: phone.serial,
    socLabel: socInfo.name,
    ramGb,
    storageGb,
    androidVersion: id.android || "?",
    securityPatch: id.patch || "?",
    score,
    verdict,
    verdictTitle,
    verdictSubtitle,
    criticalAlerts,
    warnings,
    sections: [secWifi, secBattery, secSecurity, secIdentity, secHardware, secRadios],
  };
}

export async function triggerScreenTest(phone: ConnectedPhone, brand: string): Promise<string> {
  if (brand.toLowerCase().includes("samsung")) {
    await phone.shell(
      `am start -a android.intent.action.DIAL -d "tel:*%230*%23" 2>/dev/null || true`
    );
    return "تفتح لوحة الاتصال — غير ضغط # فالأخير (إلا ما تفتحش أوتوماتيكياً) باش يطلع فحص سامسونج السري *#0*#.";
  }
  await phone.shell(
    `am start -a android.settings.DISPLAY_SETTINGS 2>/dev/null || true`
  );
  return "تفتحات إعدادات الشاشة — فعّل 120Hz وحيد الوضع الداكن باش تبان أي تطبّعات (Burn-in) على خلفية بيضاء.";
}

export function buildDemoReport(kind: "bad_s21fe" | "good_s23"): DiagnosticReport {
  if (kind === "bad_s21fe") {
    return {
      timestamp: "مثال حقيقي (S21 FE اللي رجّعنا)",
      deviceTitle: "Samsung Galaxy S21 FE 5G (SM-G990B)",
      brand: "samsung",
      model: "SM-G990B",
      serial: "DEMO-S21FE-FAIL",
      socLabel: "Snapdragon 888 (SM8350)",
      ramGb: 6,
      storageGb: 128,
      androidVersion: "14",
      securityPatch: "2023-11-01",
      score: 12,
      verdict: "WALK_AWAY",
      verdictTitle: "❌ خطر — هرب من هاد التيليفون!",
      verdictSubtitle: "فشل اختبار شريحة الويفي (Dongle_Trap / EXT_TRAP) + أقصى حرارة للباطري 74.2°C!",
      criticalAlerts: [
        "❌ فشل اختبار شريحة الويفي (Dongle_Trap / wlan0 No such device) — عيب هاردوير!",
        "أقصى حرارة للباطري 74.2°C (احتمال تسخين/إصلاح سابق!)",
      ],
      warnings: ["باطري ضاربة 1,326 دورة شحن", "الرام غير 6 GB"],
      sections: [
        {
          id: "wifi",
          title: "اختبار تعذيب الويفي والأونطين (Wi-Fi IC)",
          icon: "📡",
          severity: "fail",
          summary: "❌ عيب هاردوير فالويفي!",
          findings: [
            {
              label: "نتيجة 3 جولات طفي/شعل الويفي",
              value: "جولة 1: ✅ | جولة 2: ✅ | جولة 3: ❌ طاح!",
              severity: "fail",
            },
            {
              label: "كراشات شريحة الويفي (Dongle_Trap / HAL)",
              value: "❌ تم رصد 4 كراشات (EXT_TRAP + wlan0 No such device)!",
              severity: "fail",
            },
          ],
          rawLog: "WifiHAL: Trigger get dump for buf attr = DUMP_BUF_ATTR_EXT_TRAP\nwlan0: No such device\nWifiSelfRecovery: Already restarted wifi 2 times in last 1 hour. Disabling wifi",
        },
        {
          id: "battery",
          title: "الباطري وكاشف السخونة / Heat Gun",
          icon: "🔋",
          severity: "fail",
          summary: "صحة 91% • 1,326 دورة • أقصى حرارة 74.2°C",
          findings: [
            { label: "عدد دورات الشحن", value: "~1,326 دورة", severity: "warn" },
            {
              label: "أقصى حرارة مسجلة فحياة الباطري",
              value: "74.2°C",
              severity: "fail",
              note: "❌ رقم خطير (>58°C) — احتمال تسخين بالـ Heat Gun فإصلاح سابق!",
            },
          ],
        },
      ],
    };
  }
  return {
    timestamp: "مثال لصفقة نقية (Galaxy S23)",
    deviceTitle: "Samsung Galaxy S23 (SM-S911B)",
    brand: "samsung",
    model: "SM-S911B",
    serial: "DEMO-S23-CLEAN",
    socLabel: "Snapdragon 8 Gen 2 (TSMC)",
    ramGb: 8,
    storageGb: 256,
    androidVersion: "15",
    securityPatch: "2026-09-01",
    score: 98,
    verdict: "BUY",
    verdictTitle: "✅ تيليفون نقي — شري وأنت مرتاح!",
    verdictSubtitle: "داز 3/3 جولات ويفي بـ 0 كراش، الباطري 95% (310 دورة)، أقصى حرارة 41°C، Knox 0.",
    criticalAlerts: [],
    warnings: [],
    sections: [
      {
        id: "wifi",
        title: "اختبار تعذيب الويفي والأونطين (Wi-Fi IC)",
        icon: "📡",
        severity: "pass",
        summary: "داز 3/3 بنجاح • 0 كراش ✅",
        findings: [
          {
            label: "نتيجة 3 جولات طفي/شعل الويفي",
            value: "جولة 1: ✅ | جولة 2: ✅ | جولة 3: ✅",
            severity: "pass",
          },
          { label: "الأونطين 2.4GHz و 5GHz", value: "2.4GHz: 12 شبكة | 5GHz: 7 شبكات | -62 dBm", severity: "pass" },
        ],
      },
      {
        id: "battery",
        title: "الباطري وكاشف السخونة / Heat Gun",
        icon: "🔋",
        severity: "pass",
        summary: "صحة 95% • 310 دورة • أقصى حرارة 41.2°C",
        findings: [
          { label: "صحة الباطري (ASOC)", value: "95%", severity: "pass" },
          { label: "دورات الشحن", value: "~310 دورة", severity: "pass" },
          { label: "أقصى حرارة مسجلة", value: "41.2°C (طبيعية ✅)", severity: "pass" },
        ],
      },
    ],
  };
}
