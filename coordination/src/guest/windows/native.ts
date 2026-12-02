import { ServiceError, base64, object } from "./common.ts";
import type { WorkerTransport } from "./ipc.ts";
import { type Bounds, type InputEvent } from "./input.ts";
import { type WindowsKeyAPI, type Layout } from "./keys.ts";
import { type UIADetails, type WindowsUIAAPI } from "./accessibility.ts";
export { nativeTransport, Win32Files } from "../../protocol/windows/native-files.ts";
export class NativeKeys implements WindowsKeyAPI {
  constructor(readonly transport: WorkerTransport) {}
  async layout(): Promise<Layout> { return await this.transport.request("keys.layout", {}) as Layout; }
  async scan(vk: number, layout: string): Promise<number> { return await this.transport.request("keys.scan", { vk, layout }) as number; }
  async map(character: string, layout: string): Promise<number> { return await this.transport.request("keys.map", { character, layout }) as number; }
  async translate(vk: number, scan: number, modifiers: number, layout: string): Promise<string> { return await this.transport.request("keys.translate", { vk, scan, modifiers, layout }) as string; }
}
export class NativeUIA implements WindowsUIAAPI<string> {
  constructor(readonly transport: WorkerTransport) {}
  async root(): Promise<string | null> { return await this.transport.request("uia.root", {}) as string | null; }
  async firstChild(element: string): Promise<string | null> { return await this.transport.request("uia.first", { element }) as string | null; }
  async nextSibling(element: string): Promise<string | null> { return await this.transport.request("uia.next", { element }) as string | null; }
  async describe(element: string): Promise<UIADetails> { return await this.transport.request("uia.describe", { element }) as UIADetails; }
  async same(a: string, b: string): Promise<boolean> { return await this.transport.request("uia.same", { a, b }) === true; }
  async invoke(element: string): Promise<void> { if (await this.transport.request("uia.invoke", { element }, { effect: true }) !== true) throw new ServiceError("Native invocation is unconfirmed.", 409, { outcome: "unknown" }); }
  async clear(): Promise<void> { await this.transport.request("uia.clear", {}); }
}
export class NativeDesktop {
  constructor(readonly transport: WorkerTransport) {}
  async capture(): Promise<{ bounds: Bounds; png: Buffer }> { const result = object(await this.transport.request("desktop.capture", {})); return { bounds: result.bounds as Bounds, png: base64(result.png, 4194303) }; }
  async geometry(): Promise<Bounds> { return await this.transport.request("desktop.geometry", {}) as Bounds; }
  async post(events: InputEvent[], bounds: Bounds | null, cleanup: boolean): Promise<number> { return await this.transport.request("desktop.post", { events, bounds, cleanup }, { effect: true, cleanup }) as number; }
  async close(): Promise<boolean> { return await this.transport.request("desktop.close", {}, { cleanup: true }) === true; }
}
