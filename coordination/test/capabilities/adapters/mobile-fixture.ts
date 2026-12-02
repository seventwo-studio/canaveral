import assert from "node:assert/strict";
import { mkdirSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import { AndroidProvider } from "../../../src/providers/android.ts";
import { IosProvider } from "../../../src/providers/ios.ts";
import { digest, saveJson } from "../../../src/providers/mobile.ts";
import type { MobileTransport, RecordValue } from "../../../src/providers/mobile.ts";
import { identity } from "./queued-fixture.ts";

const iosDevice = {
  runtime: "com.apple.CoreSimulator.SimRuntime.iOS-18-0",
  deviceType: "com.apple.CoreSimulator.SimDeviceType.iPhone-16",
};
const iosId = "bbbbbbbb-bbbb-bbbb-bbbb-bbbbbbbbbbbb";

export function mobileRecords(os: "android" | "ios") {
  const image = { os, id: "fixture-device", revision: "1", mode: "device", arch: "arm64", device: os === "ios" ? iosDevice : {
    systemImage: "system-images;android-35;google_apis;arm64-v8a", profile: "pixel_8",
  } };
  const machine = { id: identity, ownerId: "owner", ready: true, desired: "running", resources: { cpu: 2, memoryMiB: 2048 }, template: image };
  return { image, machine };
}

export function mobileProvider<OS extends "android" | "ios">(os: OS, folder: string, machine: RecordValue, image: RecordValue,
  run: (argv: readonly string[]) => Uint8Array | string | Promise<Uint8Array | string>,
  options: Omit<MobileTransport, "run"> = {}, config: RecordValue = {}): OS extends "android" ? AndroidProvider : IosProvider {
  const container = join(folder, "container");
  mkdirSync(container, { recursive: true });
  const artifact = join(folder, os === "ios" ? "fixture.app" : "fixture.apk");
  if (os === "ios") mkdirSync(artifact); else writeFileSync(artifact, "");
  const settings = { androidSDK: "/fixture/sdk", xcrun: "/fixture/xcrun", idb: "/fixture/idb", storage: join(folder, "storage"),
    artifacts: { fixture: artifact, alternate: artifact }, ...config };
  const transport: MobileTransport = { ...options, async run(argv) {
    let stdout: string | Uint8Array;
    const tail = argv.at(-1);
    if (os === "android" && argv[1] === "devices") stdout = "List of devices attached\nemulator-5554\tdevice\n";
    else if (os === "android" && tail === "name") stdout = "cvm-" + identity;
    else if (os === "android" && tail === "sys.boot_completed") stdout = "1";
    else if (os === "ios" && tail === "--json" && argv[2] === "list") stdout = JSON.stringify({
      devices: { [iosDevice.runtime]: [{ udid: iosId, name: "cvm-" + identity, isAvailable: true, state: "Booted", deviceTypeIdentifier: iosDevice.deviceType }] },
    });
    else if (os === "ios" && argv[2] === "get_app_container") stdout = container;
    else stdout = await run(argv);
    return { stdout, exitCode: 0 };
  } };
  const provider = os === "android" ? new AndroidProvider({ ...settings, transport }, folder)
    : new IosProvider({ ...settings, transport }, folder, { platform: "darwin" });
  const storage = provider.storage(machine, image), fingerprint = digest(provider.binding(machine, image));
  if (provider instanceof AndroidProvider) {
    saveJson(join(storage, "launch.json"), { version: 2, machineId: identity, leaseId: null, fingerprint,
      argv: provider.launchArguments(machine, 5554), startedAt: provider.now() });
    saveJson(join(storage, "endpoint.json"), { port: 5554 });
  } else saveJson(join(storage, "simulator.json"), { udid: iosId, fingerprint });
  assert.equal(provider.kind, os);
  return provider as OS extends "android" ? AndroidProvider : IosProvider;
}
