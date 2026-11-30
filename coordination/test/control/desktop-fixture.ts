import { join } from 'node:path';
import { HostRunner, type HostConfig } from '../../src/host.ts';
import type { DisplayConnection } from '../../src/guest/display.ts';
import type { RecordValue } from '../../src/runtime-process.ts';

/** A private RFB 3.8 peer standing in for the guest's VNC server; it records applied input. */
class FixtureDisplay implements DisplayConnection {
  private output: Buffer[] = [Buffer.from('RFB 003.008\n')];
  private stage = 0;
  frames = 0;
  closed = false;
  readonly input: Buffer[] = [];
  constructor(displays: FixtureDisplay[], private readonly width: number, private readonly height: number) { displays.push(this); }
  async read(maximum: number): Promise<Uint8Array | null> {
    if (this.closed) return Buffer.alloc(0);
    const next = this.output.shift();
    if (!next) { await new Promise(resolve => setTimeout(resolve, 10)); return null; }
    if (next.length > maximum) { this.output.unshift(next.subarray(maximum)); return next.subarray(0, maximum); }
    return next;
  }
  async write(data: Uint8Array): Promise<void> {
    if (this.closed) throw new Error('fixture display closed');
    if (this.stage === 0) this.output.push(Buffer.from([1, 1]));
    else if (this.stage === 1) this.output.push(Buffer.alloc(4));
    else if (this.stage === 2) { const header = Buffer.alloc(24); header.writeUInt16BE(this.width, 0); header.writeUInt16BE(this.height, 2); this.output.push(header); }
    else {
      this.input.push(Buffer.from(data));
      if (data[0] === 3) {
        // The SDK requests a full update in raw 32-bit true color.
        const frame = Buffer.alloc(16 + this.width * this.height * 4);
        frame.writeUInt16BE(1, 2);
        frame.writeUInt16BE(this.width, 8);
        frame.writeUInt16BE(this.height, 10);
        // A newly attached viewer sees one uniform frame before the desktop paints.
        if (this.frames++ > 0) {
          for (let i = 16; i < frame.length; i += 4) frame[i] = (i / 4) % 256;
        }
        this.output.push(frame);
      }
    }
    this.stage++;
  }
  close(): void { this.closed = true; }
  keys(): number { return this.input.filter(frame => frame[0] === 4).length; }
  /** Key events whose keysym falls in [low, high]; reset frames for held keys use other keysyms. */
  keysIn(low: number, high: number): number { return this.input.filter(frame => frame[0] === 4 && frame.readUInt32BE(4) >= low && frame.readUInt32BE(4) <= high).length; }
}

/** Run the existing display stand-in behind a loopback HostRunner. Apple mode
 * adds guest readiness and the owned removal receipt required by lifecycle tests. */
export async function desktopFixture(origin: string, root: string, enrollment: string, apple = false) {
  const displays: FixtureDisplay[] = [];
  const image: RecordValue = { id: 'desktop-fixture', revision: '1', os: apple ? 'macos' : 'linux',
    arch: apple ? 'arm64' : 'amd64', mode: 'desktop', ...(apple ? { guestAccess: true } : {}),
    minimum: { cpu: 1, memoryMiB: 1024, diskGiB: 8 }, image: '/fixture/desktop.img' };
  const headless = { id: 'headless-fixture', revision: '1', os: 'linux', arch: 'arm64', mode: 'headless',
    minimum: image.minimum, image: '/fixture/headless.img' };
  const kind = apple ? 'apple' : 'libvirt';
  const config: HostConfig = { url: origin, stateDir: join(root, 'desktop-runner'), enrollmentToken: enrollment, name: 'desktop-runner',
    provider: kind, storage: join(root, 'desktop-disks'), templates: apple ? [image, headless] : [image],
    capacity: { cpu: 4, memoryMiB: 8192, diskGiB: 64 }, pollIntervalSeconds: .25 };
  const clock = { suspendAware: true, now: () => performance.now() / 1000, wall: () => Date.now() / 1000 };
  const stopped = new Set<unknown>(), removed = new Set<unknown>();
  const runner = new HostRunner(apple ? { ...config, pressure: { enabled: false } } : config, {
    clock, providerFactory: () => ({
      kind, check: async () => ({}),
      async reconcile(machine) {
        if (machine.desired === 'stopped') stopped.add(machine.id);
        return { state: machine.desired };
      },
      async ready() { return true; },
      async removeOwnedStorage(machine: RecordValue, _image: RecordValue, _folder: string, id: string) {
        if (!stopped.has(machine.id)) throw new Error('Fixture must first confirm stop.');
        removed.add(machine.id);
        return { id, machineId: machine.id, state: 'complete' };
      },
      desktop: async () => new FixtureDisplay(displays, apple ? 96 : 1440, apple ? 80 : 900),
    }),
  });
  try {
    await runner.initializeProviders();
    await runner.connect();
    await runner.checkEnvironment();
  } catch (error) {
    await runner.close();
    throw error;
  }
  let pumping = true;
  const pump = (async () => {
    while (pumping) {
      try { await runner.poll(); await runner.step(); } catch { /* The next round retries. */ }
      await new Promise(resolve => setTimeout(resolve, 50));
    }
  })();
  return { image, headless, displays, removed,
    async close() { pumping = false; await pump; await runner.close(); } };
}
