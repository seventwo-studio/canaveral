import assert from "node:assert/strict";
import { test } from "node:test";
import { runtimeCapabilities } from "../../src/control/target-descriptors.ts";
import { GuestAccess } from "../../src/guest/access.ts";
import { GuestHelperAccess } from "../../src/guest/helper-access.ts";
import { RuntimeModule, type CapabilityBindings } from "../../src/host/modules/legacy-providers.ts";
import type { TargetDescriptor } from "../../src/protocol/capabilities/descriptor.ts";
import { AndroidProvider } from "../../src/providers/android.ts";
import { AppleProvider } from "../../src/providers/apple.ts";
import { HypervProvider } from "../../src/providers/hyperv.ts";
import { IosProvider } from "../../src/providers/ios.ts";
import { LibvirtProvider } from "../../src/providers/libvirt.ts";

const folder = "/fixture";
const fail = () => assert.fail("Descriptors must not perform guest work");
const linuxGuest = new GuestAccess(fail), macGuest = new GuestHelperAccess(fail);
const android = (shells: boolean) => new AndroidProvider({ leaseTunnelProtocol: 1, transport: { ...(shells ? { shells: {} } : {}) } }, folder);
const pinned = android(true);
pinned.hasPinnedList = () => true;
pinned.hasPinnedUpload = () => true;
const ios = (files: boolean) => new IosProvider({ transport: files ? { files: {} } : {} }, folder, { platform: "darwin" });
const apple = new AppleProvider({}, folder), libvirt = new LibvirtProvider({}, folder), hyperv = new HypervProvider({}, folder);

type Scenario = {
  label: string;
  provider: AppleProvider | LibvirtProvider | HypervProvider | AndroidProvider | IosProvider;
  os: string;
  mode: string;
  guest?: CapabilityBindings["guest"];
  lease?: boolean;
  terminal?: boolean;
  view?: boolean;
  live?: boolean;
  record?: boolean;
  drops?: string[];
  adds?: string[];
};

const scenarios: Scenario[] = [
  { label: "Apple macOS desktop", provider: apple, os: "macos", mode: "desktop", guest: macGuest, terminal: true, view: true },
  { label: "Apple macOS desktop without guest access", provider: apple, os: "macos", mode: "desktop", drops: ["display/view"] },
  { label: "Apple Linux desktop", provider: apple, os: "linux", mode: "desktop", guest: linuxGuest, terminal: true, view: true },
  { label: "Apple Linux headless", provider: apple, os: "linux", mode: "headless", guest: linuxGuest, terminal: true },
  { label: "Apple Linux desktop without guest access", provider: apple, os: "linux", mode: "desktop", drops: ["display/view"] },
  { label: "libvirt Linux desktop", provider: libvirt, os: "linux", mode: "desktop", guest: linuxGuest, view: true },
  { label: "libvirt Linux headless", provider: libvirt, os: "linux", mode: "headless", guest: linuxGuest },
  { label: "libvirt Linux desktop without guest access", provider: libvirt, os: "linux", mode: "desktop", drops: ["display/view"] },
  { label: "libvirt Linux headless without guest access", provider: libvirt, os: "linux", mode: "headless" },
  { label: "libvirt Windows", provider: libvirt, os: "windows", mode: "desktop" },
  { label: "Hyper-V Windows", provider: hyperv, os: "windows", mode: "desktop" },
  { label: "Android machine with capture and pinned files", provider: pinned, os: "android", mode: "device", view: true, terminal: true,
    live: true, record: true, adds: ["files/list", "files/write"] },
  { label: "Android machine without pinned helper or capture", provider: android(true), os: "android", mode: "device", view: true, terminal: true,
    drops: ["display/live", "display/record"] },
  { label: "Android lease with capture and tunnels", provider: pinned, os: "android", mode: "device", lease: true,
    live: true, record: true, drops: ["display/view"], adds: ["files/list", "files/write"] },
  { label: "Android lease without shell or capture", provider: android(false), os: "android", mode: "device", lease: true,
    drops: ["display/live", "display/record", "display/view", "terminal/open"] },
  { label: "iOS machine with capture", provider: ios(true), os: "ios", mode: "device", view: true, live: true, record: true },
  { label: "iOS machine with recording only", provider: ios(true), os: "ios", mode: "device", view: true, record: true, drops: ["display/live"] },
  { label: "iOS machine without file or capture transports", provider: ios(false), os: "ios", mode: "device", view: true,
    drops: ["display/live", "display/record", "files/list", "files/read", "files/write"] },
  { label: "iOS lease", provider: ios(true), os: "ios", mode: "device", lease: true, drops: ["display/view"] },
  { label: "iOS lease without file transport", provider: ios(false), os: "ios", mode: "device", lease: true,
    drops: ["display/view", "files/list", "files/read", "files/transfer", "files/write"] },
];

for (const scenario of scenarios) {
  test(`unified controller operation delta from e78adc81: ${scenario.label}`, () => {
    const { provider, os, mode, guest, lease, terminal, view, live, record } = scenario;
    const image = { id: "image", revision: "1", arch: "arm64", os, mode, guestAccess: !!guest };
    const machine = { ready: true, ...(lease ? { lease: {} } : { ownerId: "owner" }) };
    const ctx = { machine, image, folder, authorized: fail, signal: new AbortController().signal };
    const module = new RuntimeModule(provider.kind, provider.kind, {}, folder, provider);
    const adapters = module.capabilityAdapters({
      ...(guest ? { guest } : {}), ownerTerminal: terminal ?? false,
      display: { offered: (_ctx, operation) => !!{ view, live, record }[operation] },
      ...(os === "android" && lease ? { tunnels: { offered: () => true } } : {}),
      artifacts: { installUploaded: async () => fail(), "inspect-install": async () => fail() },
    });
    const bound = Object.fromEntries(Object.entries(adapters).map(([name, adapter]) => [name, adapter.descriptor(ctx)]));
    const offer = { remoteTerminal: terminal ? [os] : [], mobileDisplay: mode === "device" ? [os] : [], leaseTunnelProtocol: 1 };
    const entry = { id: image.id, revision: image.revision, arch: image.arch, machine: lease ? {} : bound, ...(lease ? { lease: bound } : {}) };
    const operations = (advertised: boolean) => {
      const result: TargetDescriptor = { target: "", kind: lease ? "lease" : "machine", platform: image, state: "ready", capabilities: {} };
      runtimeCapabilities(result, image, advertised ? { ...offer, capabilityAdapters: [entry] } : offer, true, !lease, true, 2);
      return Object.entries(result.capabilities).flatMap(([name, descriptor]) => descriptor.operations.map(operation => `${name}/${operation}`)).sort();
    };
    // Omitting adapter claims runs the unchanged e78adc81 runtime policy. Lifecycle
    // and Linux workspace leases are evaluated outside this intersection.
    const before = operations(false), after = operations(true);
    assert.deepEqual(before.filter(operation => !after.includes(operation)), scenario.drops ?? []);
    assert.deepEqual(after.filter(operation => !before.includes(operation)), scenario.adds ?? []);
    if (os === "macos" && guest) assert.ok(after.includes("files/list"));
  });
}
