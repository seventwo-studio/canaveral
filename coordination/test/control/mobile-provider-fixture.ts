import * as fs from "node:fs";
import * as os from "node:os";
import * as path from "node:path";
import { randomUUID } from "node:crypto";
import { AndroidProvider } from "../../src/providers/android.ts";
import { IosProvider } from "../../src/providers/ios.ts";
import type { MobileTransport, NativeChild, RecordValue, RunOptions } from "../../src/providers/mobile.ts";
import { encodePng } from "../../src/visual-sdk.ts";

export const displayFrame = encodePng(32, 24, Buffer.alloc(32 * 24 * 3, 0x42));

function fixture(t: { after(fn: () => void): void }, system = "android") {
  const root = fs.realpathSync(fs.mkdtempSync(path.join(os.tmpdir(), "mobile-provider-"))); t.after(() => fs.rmSync(root, { force: true, recursive: true }));
  const image: RecordValue = { id: system + "-phone", revision: "1", os: system, arch: "arm64", mode: "device", device: system === "android" ? { systemImage: "system-images;android-35;google_apis;arm64-v8a", profile: "pixel_8" } : { runtime: "com.apple.CoreSimulator.SimRuntime.iOS-27-0", deviceType: "com.apple.CoreSimulator.SimDeviceType.iPhone-17" } };
  const machine: RecordValue = { id: randomUUID(), template: image, desired: "running", resources: { cpu: 2, memoryMiB: 2048, diskGiB: 8 } };
  return { root, image, machine };
}
export function androidFixture(t: { after(fn: () => void): void }) {
  const f = fixture(t), calls: string[][] = []; let devices: Record<string, string> = {}, avdName = "cvm-" + f.machine.id, stopped = false, failedShutdown = false, spawned = 0;
  const child: NativeChild = { pid: 1234567, stopped: async () => stopped };
  const transport: MobileTransport = {
    run: async (argv, _options) => {
      calls.push([...argv]); let stdout = "";
      if (argv.includes("create") && argv.includes("avd")) { const dir = argv[argv.indexOf("--path") + 1]!; fs.mkdirSync(dir); fs.writeFileSync(path.join(dir, "config.ini"), "hw.device.name=pixel\n"); }
      else if (argv.at(-1) === "devices") stdout = "List of devices attached\n" + Object.entries(devices).map(([serial, state]) => serial + "\t" + state).join("\n");
      else if (argv.slice(-3).join(" ") === "emu avd name") stdout = avdName + "\nOK";
      else if (argv.at(-1) === "sys.boot_completed") stdout = "1";
      else if (argv.includes("screencap")) return { stdout: displayFrame, exitCode: 0 };
      else if (argv.slice(-2).join(" ") === "emu kill") { if (failedShutdown) throw new Error("lost shutdown"); devices = {}; }
      else stdout = "fixture";
      return { stdout, exitCode: 0 };
    },
    spawn: async argv => { calls.push([...argv]); spawned++; return child; }, portPairAvailable: async () => true, processAbsent: async () => stopped,
  };
  const provider = new AndroidProvider({ storage: path.join(f.root, "storage"), androidSDK: "/fixture/sdk", transport }, f.root);
  return { ...f, calls, provider, transport, get spawned() { return spawned; }, setDevices: (v: Record<string, string>) => { devices = v; }, setName: (v: string) => { avdName = v; }, setStopped: () => { stopped = true; }, failShutdown: () => { failedShutdown = true; } };
}

export function iosFixture(t: { after(fn: () => void): void }) {
  const f = fixture(t, "ios"), calls: { argv: string[]; options: RunOptions }[] = [], udid = randomUUID(); let inventory: RecordValue[] = [], loseCreate = false;
  const device = { udid: udid.toUpperCase(), name: "cvm-" + f.machine.id, state: "Shutdown", isAvailable: true, deviceTypeIdentifier: (f.image.device as RecordValue).deviceType };
  const transport: MobileTransport = { run: async (argv, options) => {
    calls.push({ argv: [...argv], options }); let stdout = "fixture";
    // The real idb client matches --udid case-sensitively against CoreSimulator's upper-case UDIDs.
    const target = argv[0] === "idb" ? argv[argv.indexOf("--udid") + 1] : undefined;
    if (target !== undefined && argv.includes("--udid") && target !== target.toUpperCase()) throw new Error(`Cannot spawn companion for ${target}, no matching target`);
    if (argv.includes("devices")) stdout = JSON.stringify({ devices: { [(f.image.device as RecordValue).runtime as string]: inventory } });
    else if (argv.includes("create")) { inventory = [device]; if (loseCreate) throw new Error("lost create"); stdout = udid.toUpperCase(); }
    else if (argv.includes("delete")) inventory = inventory.filter(entry => String(entry.udid).toLowerCase() !== argv.at(-1)!.toLowerCase());
    else if (argv.includes("boot")) device.state = "Booted";
    else if (argv.includes("shutdown")) device.state = "Shutdown";
    else if (argv.includes("get_app_container")) stdout = f.root;
    else if (argv.includes("screenshot")) fs.writeFileSync(argv.at(-1)!, displayFrame);
    else if (argv.includes("describe")) stdout = JSON.stringify({ screen_dimensions: { density: 2 } });
    return { stdout, exitCode: 0 };
  } };
  const provider = new IosProvider({ storage: path.join(f.root, "storage"), transport }, f.root);
  return { ...f, calls, udid, device, provider, transport, setInventory: (v: RecordValue[]) => { inventory = v; }, loseCreate: () => { loseCreate = true; } };
}
