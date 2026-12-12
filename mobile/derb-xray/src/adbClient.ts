import { Adb, AdbDaemonTransport } from "@yume-chan/adb";
import AdbWebCredentialStore from "@yume-chan/adb-credential-web";
import {
  AdbDaemonWebUsbDevice,
  AdbDaemonWebUsbDeviceManager,
} from "@yume-chan/adb-daemon-webusb";

export interface ConnectedPhone {
  adb: Adb;
  serial: string;
  name: string;
  shell: (cmd: string, timeoutMs?: number) => Promise<string>;
  disconnect: () => Promise<void>;
}

const credentialStore = new AdbWebCredentialStore("DerbXRay");

export function isWebUsbSupported(): boolean {
  return Boolean(AdbDaemonWebUsbDeviceManager.BROWSER);
}

export async function probeRawUsbDevice(): Promise<string> {
  if (!("usb" in navigator)) {
    return "❌ المتصفح ما كيدعمش WebUSB — استعمل Google Chrome.";
  }
  const usb = (navigator as Navigator & { usb: USB }).usb;
  const dev = await usb.requestDevice({ filters: [] });
  const ifaces: string[] = [];
  let hasAdb = false;
  for (const cfg of dev.configurations) {
    for (const iface of cfg.interfaces) {
      for (const alt of iface.alternates) {
        ifaces.push(
          `${alt.interfaceClass.toString(16)}/${alt.interfaceSubclass.toString(16)}/${alt.interfaceProtocol.toString(16)}`
        );
        if (
          alt.interfaceClass === 0xff &&
          alt.interfaceSubclass === 0x42 &&
          alt.interfaceProtocol === 0x01
        ) {
          hasAdb = true;
        }
      }
    }
  }
  if (hasAdb) {
    return `✅ الكابل و OTG و USB Debugging خدامين 100%! (${dev.manufacturerName || ""} ${dev.productName || ""}) — ضغط دابا على زر الربط الفوقاني!`;
  }
  return `⚠️ الكابل و OTG خدامين وتيليفونك شاف (${dev.manufacturerName || ""} ${dev.productName || ""})، ولكن USB Debugging ما مفعّلش فالتيليفون الآخر! (واجهات USB: ${ifaces.slice(0, 6).join(", ")})`;
}

export async function connectUsbPhone(
  onStatus?: (msg: string) => void
): Promise<ConnectedPhone> {
  const manager = AdbDaemonWebUsbDeviceManager.BROWSER;
  if (!manager) {
    throw new Error(
      "هاد المتصفح ما كيدعمش WebUSB — حلّ الرابط فـ Google Chrome على Android أو PC."
    );
  }

  onStatus?.("اختار التيليفون من نافذة USB...");
  const device = await manager.requestDevice();
  if (!device) {
    throw new Error("ما ختاريتيش حتى تيليفون. عاود ضغط واختار التيليفون.");
  }

  let connection;
  try {
    onStatus?.("كنفتح اتصال USB-C...");
    connection = await device.connect();
  } catch (err) {
    if (err instanceof AdbDaemonWebUsbDevice.DeviceBusyError) {
      throw new Error(
        "واجهة USB مشغولة بتطبيق آخر (أو adb على البيسي). سدّو أو حيد الكابل وعاود ركّبو."
      );
    }
    throw new Error(
      `فشل اتصال USB: ${err instanceof Error ? err.message : String(err)}`
    );
  }

  onStatus?.(
    "👀 وافق على رسالة «Allow USB debugging» اللي طلعات فشاشة التيليفون الجديد..."
  );

  let transport: AdbDaemonTransport;
  try {
    transport = await AdbDaemonTransport.authenticate({
      serial: device.serial,
      connection,
      credentialStore,
    });
  } catch (err) {
    try {
      await connection.writable.close();
    } catch {
      // ignore cleanup error
    }
    throw new Error(
      `فشل التوثيق (تأكد وافقتي على Allow USB debugging): ${
        err instanceof Error ? err.message : String(err)
      }`
    );
  }

  const adb = new Adb(transport);

  const shell = async (cmd: string, timeoutMs = 15000): Promise<string> => {
    const run = adb.subprocess.noneProtocol.spawnWaitText(cmd);
    let timer: ReturnType<typeof setTimeout> | undefined;
    try {
      const result = await Promise.race([
        run,
        new Promise<string>((_, reject) => {
          timer = setTimeout(
            () => reject(new Error(`Timeout (${timeoutMs}ms): ${cmd.slice(0, 40)}`)),
            timeoutMs
          );
        }),
      ]);
      return result.replace(/\r\n/g, "\n").trim();
    } finally {
      if (timer) clearTimeout(timer);
    }
  };

  const disconnect = async () => {
    try {
      await adb.close();
    } catch {
      // ignore
    }
  };

  return {
    adb,
    serial: device.serial,
    name: device.name || device.serial,
    shell,
    disconnect,
  };
}
