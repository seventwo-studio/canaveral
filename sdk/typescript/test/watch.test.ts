import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { CanaveralClient } from "../src/index.js";
import { issue, node, scope } from "./fixtures.js";
import { sockets } from "./socket.js";

beforeEach(() => {
  vi.useFakeTimers();
  vi.spyOn(Math, "random").mockReturnValue(0.5);
});
afterEach(() => { vi.useRealTimers(); vi.restoreAllMocks(); });

function watchFixture(cursor?: string | null) {
  const fake = sockets();
  const client = new CanaveralClient({ baseUrl: "https://example.test/api/v1", socket: fake.factory });
  const relist = vi.fn(async () => "fresh-checkpoint");
  const onChange = vi.fn();
  const onState = vi.fn();
  const stop = client.watchResources({ scope: "installation", cursor, relist, onChange, onState });
  return { ...fake, relist, onChange, onState, stop };
}

it("lists once at first start when the caller has no snapshot", async () => {
  const { connections, relist, stop } = watchFixture();
  expect(relist).toHaveBeenCalledTimes(1);
  await vi.advanceTimersByTimeAsync(0);
  expect(connections[0]!.url.searchParams.get("cursor")).toBe("fresh-checkpoint");
  stop();
});

it("resumes from checkpoints and relists only after a 4409 close", async () => {
  const { connections, relist, onChange, stop } = watchFixture("first");
  const first = connections[0]!;
  expect(first.url.protocol).toBe("wss:");
  expect(first.url.searchParams.get("cursor")).toBe("first");
  first.socket.open();
  first.socket.message({
    version: 1, type: "upsert", cursor: "upsert-first", subject: { kind: "node", id: node.id },
    resourceVersion: node.version, resource: node,
  });
  expect(onChange).toHaveBeenCalledTimes(1);
  first.socket.message({ version: 1, type: "checkpoint", cursor: "saved" });
  first.socket.close(1006);
  await vi.advanceTimersByTimeAsync(250);
  expect(relist).not.toHaveBeenCalled();
  const second = connections[1]!;
  expect(second.url.searchParams.get("cursor")).toBe("saved");
  second.socket.open();
  second.socket.refuse(4409);
  await vi.advanceTimersByTimeAsync(499);
  expect(relist).not.toHaveBeenCalled();
  await vi.advanceTimersByTimeAsync(1);
  expect(relist).toHaveBeenCalledTimes(1);
  expect(connections[2]!.url.searchParams.get("cursor")).toBe("fresh-checkpoint");
  stop();
});

it.each([[4401, "signed-out"], [4403, "access-lost"]] as const)(
  "reports %i as %s and stops", async (code, state) => {
    const { connections, onState, relist, stop } = watchFixture("first");
    connections[0]!.socket.open();
    connections[0]!.socket.refuse(code);
    expect(onState).toHaveBeenLastCalledWith(state);
    await vi.advanceTimersByTimeAsync(60_000);
    expect(connections).toHaveLength(1);
    expect(relist).not.toHaveBeenCalled();
    stop();
  },
);

it("backs off repeated 1013 refusals and resumes without relisting", async () => {
  const { connections, relist, onState, stop } = watchFixture("saved");
  connections[0]!.socket.open();
  connections[0]!.socket.refuse(1013);
  expect(onState).not.toHaveBeenCalledWith("live");
  await vi.advanceTimersByTimeAsync(250);
  connections[1]!.socket.open();
  connections[1]!.socket.refuse(1013);
  await vi.advanceTimersByTimeAsync(499);
  expect(connections).toHaveLength(2);
  await vi.advanceTimersByTimeAsync(1);
  expect(connections[2]!.url.searchParams.get("cursor")).toBe("saved");
  expect(relist).not.toHaveBeenCalled();
  stop();
});

it("backs off failed upgrades and abnormal closes without relisting", async () => {
  vi.mocked(Math.random).mockReturnValue(0.9);
  const { connections, relist, stop } = watchFixture("saved");
  connections[0]!.socket.failUpgrade({ ...issue(429, "rate_limited"), headers: { "Retry-After": "30" } });
  await vi.advanceTimersByTimeAsync(299);
  expect(connections).toHaveLength(1);
  await vi.advanceTimersByTimeAsync(1);
  expect(connections[1]!.url.searchParams.get("cursor")).toBe("saved");
  connections[1]!.socket.open();
  connections[1]!.socket.close(1006);
  await vi.advanceTimersByTimeAsync(599);
  expect(connections).toHaveLength(2);
  await vi.advanceTimersByTimeAsync(1);
  expect(connections[2]!.url.searchParams.get("cursor")).toBe("saved");
  expect(relist).not.toHaveBeenCalled();
  stop();
});

it("closes an incompatible watch without delivering its frame or reconnecting", async () => {
  const { connections, onChange, onState } = watchFixture("first");
  connections[0]!.socket.open();
  connections[0]!.socket.rawMessage(JSON.stringify({ version: 2, type: "checkpoint", cursor: "other-version" }));
  expect(onState).toHaveBeenLastCalledWith("incompatible");
  expect(connections[0]!.socket.closed).toBe(true);
  expect(onChange).not.toHaveBeenCalled();
  await vi.runAllTimersAsync();
  expect(connections).toHaveLength(1);
});

it("rejects a partial node watch frame even when its resource matches another kind", () => {
  const { connections, onChange, onState } = watchFixture("first");
  connections[0]!.socket.rawMessage(JSON.stringify({
    version: 1, type: "upsert", cursor: "second", subject: { kind: "node", id: node.id },
    resourceVersion: node.version, resource: { id: node.id, name: node.name, version: node.version, createdAt: node.createdAt },
  }));
  expect(onState).toHaveBeenLastCalledWith("incompatible");
  expect(onChange).not.toHaveBeenCalled();
});

it("cancels a watch while a reconnect is pending", async () => {
  const { connections, onState, stop } = watchFixture("first");
  connections[0]!.socket.close(1006);
  expect(onState).toHaveBeenLastCalledWith("reconnecting");
  stop();
  await vi.runAllTimersAsync();
  expect(connections).toHaveLength(1);
});

it("passes token authentication in the socket handshake headers", () => {
  const fake = sockets();
  const client = new CanaveralClient({
    baseUrl: "https://example.test/api/v1", credentials: { kind: "projectKey", token: "fixture" }, socket: fake.factory,
  });
  const stop = client.watchResources({ scope: "project", ...scope, cursor: null, relist: async () => null, onChange() {} });
  expect(fake.connections[0]!.url.searchParams.get("projectId")).toBe(scope.projectId);
  expect(fake.connections[0]!.headers.Authorization?.startsWith("ProjectKey ")).toBe(true);
  expect(fake.connections[0]!.url.search).not.toContain("fixture");
  stop();
});

const upsert = (cursor: string) => ({
  version: 1, type: "upsert", cursor, subject: { kind: "node", id: node.id }, resourceVersion: node.version, resource: node,
});

it.each(["throws", "rejects"] as const)("relists instead of checkpointing past an event whose callback %s", async mode => {
  const fake = sockets();
  const client = new CanaveralClient({ baseUrl: "https://example.test/api/v1", socket: fake.factory });
  const relist = vi.fn(async () => "fresh-checkpoint");
  const onCheckpoint = vi.fn();
  const onError = vi.fn();
  const failure = new Error("apply failed");
  const onChange = vi.fn(() => {
    if (mode === "throws") throw failure;
    return Promise.reject(failure);
  });
  const stop = client.watchResources({ scope: "installation", cursor: "first", relist, onChange, onCheckpoint, onError });
  const first = fake.connections[0]!;
  first.socket.open();
  first.socket.message(upsert("failed-event"));
  first.socket.message({ version: 1, type: "checkpoint", cursor: "after-failed-event" });
  await vi.advanceTimersByTimeAsync(0);
  expect(onChange).toHaveBeenCalledTimes(1);
  expect(onError).toHaveBeenCalledWith(failure);
  expect(onCheckpoint).not.toHaveBeenCalled();
  expect(first.socket.closed).toBe(true);
  await vi.advanceTimersByTimeAsync(250);
  expect(relist).toHaveBeenCalledTimes(1);
  expect(fake.connections[1]!.url.searchParams.get("cursor")).toBe("fresh-checkpoint");
  stop();
});

it("holds later frames while a callback is pending and reconnects only after it settles", async () => {
  const fake = sockets();
  const client = new CanaveralClient({ baseUrl: "https://example.test/api/v1", socket: fake.factory });
  const relist = vi.fn(async () => "fresh-checkpoint");
  const onCheckpoint = vi.fn();
  let finish!: () => void;
  const onChange = vi.fn(() => new Promise<void>(resolve => { finish = resolve; }));
  const stop = client.watchResources({ scope: "installation", cursor: "first", relist, onChange, onCheckpoint });
  const first = fake.connections[0]!;
  first.socket.open();
  first.socket.message(upsert("pending-event"));
  first.socket.message({ version: 1, type: "checkpoint", cursor: "after-pending-event" });
  await vi.advanceTimersByTimeAsync(0);
  expect(onCheckpoint).not.toHaveBeenCalled();
  // The stream drops while the event is still being applied: recovery waits for it.
  first.socket.close(1006);
  await vi.advanceTimersByTimeAsync(60_000);
  expect(fake.connections).toHaveLength(1);
  finish();
  await vi.advanceTimersByTimeAsync(0);
  // The completed frame advances the cursor; the closed stream's queued checkpoint is dropped.
  const second = fake.connections[1]!;
  expect(second.url.searchParams.get("cursor")).toBe("pending-event");
  second.socket.open();
  second.socket.message({ version: 1, type: "checkpoint", cursor: "second" });
  await vi.advanceTimersByTimeAsync(0);
  expect(onCheckpoint.mock.calls).toEqual([["second"]]);
  second.socket.close(1006);
  await vi.advanceTimersByTimeAsync(250);
  expect(fake.connections[2]!.url.searchParams.get("cursor")).toBe("second");
  expect(relist).not.toHaveBeenCalled();
  stop();
});

/** A watch whose callbacks and relist record overlap and their effect on a view. */
function viewFixture(maxPendingFrames?: number) {
  const fake = sockets();
  const client = new CanaveralClient({ baseUrl: "https://example.test/api/v1", socket: fake.factory });
  const view: string[] = [];
  let running = 0;
  let overlap = 0;
  const enter = () => { if (++running > 1) overlap++; };
  const pending: { resolve: () => void; reject: (error: unknown) => void }[] = [];
  const relist = vi.fn(async () => {
    enter();
    view.length = 0;
    view.push("snapshot");
    running--;
    return "fresh-checkpoint";
  });
  const onChange = vi.fn(async (message: { cursor: string }) => {
    enter();
    try {
      // The callback awaits I/O before writing to the view.
      await new Promise<void>((resolve, reject) => pending.push({ resolve, reject }));
      view.push(message.cursor);
    } finally {
      running--;
    }
  });
  const onError = vi.fn();
  const stop = client.watchResources({ scope: "installation", cursor: "first", relist, onChange, onError, maxPendingFrames });
  return { ...fake, view, pending, relist, onChange, onError, stop, overlap: () => overlap };
}

it("never relists while an earlier connection's callback is in flight after a 4409 close", async () => {
  const watch = viewFixture();
  const first = watch.connections[0]!.socket;
  first.open();
  first.message(upsert("in-flight"));
  first.message(upsert("queued"));
  await vi.advanceTimersByTimeAsync(0);
  first.refuse(4409);
  await vi.advanceTimersByTimeAsync(60_000);
  expect(watch.relist).not.toHaveBeenCalled();
  watch.pending.shift()!.resolve();
  await vi.advanceTimersByTimeAsync(0);
  // The old write lands before the relist, which replaces it; the queued frame never runs.
  expect(watch.relist).toHaveBeenCalledTimes(1);
  expect(watch.view).toEqual(["snapshot"]);
  expect(watch.onChange).toHaveBeenCalledTimes(1);
  expect(watch.connections[1]!.url.searchParams.get("cursor")).toBe("fresh-checkpoint");
  expect(watch.overlap()).toBe(0);
  watch.stop();
});

it("reports a callback that rejects after its socket closed and relists before the next frame", async () => {
  const watch = viewFixture();
  const first = watch.connections[0]!.socket;
  first.open();
  first.message(upsert("failing"));
  await vi.advanceTimersByTimeAsync(0);
  first.close(1006);
  await vi.advanceTimersByTimeAsync(250);
  const failure = new Error("apply failed");
  watch.pending.shift()!.reject(failure);
  await vi.advanceTimersByTimeAsync(0);
  expect(watch.onError).toHaveBeenCalledWith(failure);
  expect(watch.relist).toHaveBeenCalledTimes(1);
  expect(watch.connections[1]!.url.searchParams.get("cursor")).toBe("fresh-checkpoint");
  expect(watch.overlap()).toBe(0);
  watch.stop();
});

it("bounds frames queued behind a pending callback, then closes and resumes from the cursor", async () => {
  const watch = viewFixture(3);
  const first = watch.connections[0]!.socket;
  first.open();
  first.message(upsert("pending"));
  for (const cursor of ["one", "two", "three"]) first.message(upsert(cursor));
  expect(first.closed).toBe(false);
  first.message(upsert("overflow"));
  expect(first.closed).toBe(true);
  await vi.advanceTimersByTimeAsync(60_000);
  expect(watch.connections).toHaveLength(1);
  watch.pending.shift()!.resolve();
  await vi.advanceTimersByTimeAsync(0);
  // Only the completed frame was applied; the dropped ones arrive again from its cursor.
  expect(watch.view).toEqual(["pending"]);
  expect(watch.onChange).toHaveBeenCalledTimes(1);
  expect(watch.connections[1]!.url.searchParams.get("cursor")).toBe("pending");
  expect(watch.relist).not.toHaveBeenCalled();
  expect(watch.overlap()).toBe(0);
  watch.stop();
});

it("ignores a callback that settles after the caller stopped the watch", async () => {
  const watch = viewFixture();
  const first = watch.connections[0]!.socket;
  first.open();
  first.message(upsert("late"));
  await vi.advanceTimersByTimeAsync(0);
  watch.stop();
  watch.pending.shift()!.reject(new Error("late failure"));
  await vi.runAllTimersAsync();
  expect(watch.onError).not.toHaveBeenCalled();
  expect(watch.connections).toHaveLength(1);
});

it("resumes from the received cursor even if a callback tries to replace it", async () => {
  const fake = sockets();
  const client = new CanaveralClient({ baseUrl: "https://example.test/api/v1", socket: fake.factory });
  const seen: unknown[] = [];
  const stop = client.watchResources({
    scope: "installation", cursor: "first", relist: async () => "relisted",
    onChange(message) {
      seen.push(message);
      expect(Object.isFrozen(message)).toBe(true);
      expect(Object.isFrozen((message as { resource?: object }).resource)).toBe(true);
      // A callback that writes to the frame cannot move the resume point, before or after it settles.
      expect(() => { (message as { cursor: string }).cursor = "skipped-ahead"; }).toThrow(TypeError);
      return Promise.resolve().then(() => {
        expect(() => { (message as { cursor: string }).cursor = "skipped-later"; }).toThrow(TypeError);
      });
    },
  });
  const first = fake.connections[0]!;
  first.socket.open();
  first.socket.message({
    version: 1, type: "upsert", cursor: "upsert-1", subject: { kind: "node", id: node.id },
    resourceVersion: node.version, resource: node,
  });
  await vi.advanceTimersByTimeAsync(0);
  expect(seen).toHaveLength(1);
  first.socket.close(1006);
  await vi.advanceTimersByTimeAsync(250);
  expect(fake.connections[1]!.url.searchParams.get("cursor")).toBe("upsert-1");
  stop();
});

it("reports a callback that never settles without advancing or recovering", async () => {
  const fake = sockets();
  const client = new CanaveralClient({ baseUrl: "https://example.test/api/v1", socket: fake.factory });
  const onStall = vi.fn();
  const relist = vi.fn(async () => "relisted");
  const stop = client.watchResources({
    scope: "installation", cursor: "first", relist, onStall, stallAfterMs: 5_000,
    onChange: () => new Promise<void>(() => {}),
  });
  const first = fake.connections[0]!;
  first.socket.open();
  first.socket.message({
    version: 1, type: "upsert", cursor: "stuck", subject: { kind: "node", id: node.id },
    resourceVersion: node.version, resource: node,
  });
  await vi.advanceTimersByTimeAsync(4_999);
  expect(onStall).not.toHaveBeenCalled();
  await vi.advanceTimersByTimeAsync(1);
  expect(onStall).toHaveBeenCalledExactlyOnceWith({ callback: "onChange", cursor: "stuck", elapsedMs: 5_000 });
  // The stalled callback still holds recovery: the closed stream does not reconnect.
  first.socket.close(1006);
  await vi.advanceTimersByTimeAsync(120_000);
  expect(fake.connections).toHaveLength(1);
  expect(relist).not.toHaveBeenCalled();
  expect(onStall).toHaveBeenCalledTimes(1);
  stop();
});

it("reports a stalled relist and stops reporting once the watch stops", async () => {
  const fake = sockets();
  const client = new CanaveralClient({ baseUrl: "https://example.test/api/v1", socket: fake.factory });
  const onStall = vi.fn();
  const watch = () => client.watchResources({
    scope: "installation", relist: () => new Promise<string>(() => {}), onChange: vi.fn(), onStall,
  });
  const stop = watch();
  await vi.advanceTimersByTimeAsync(30_000);
  expect(onStall).toHaveBeenCalledExactlyOnceWith({ callback: "relist", cursor: null, elapsedMs: 30_000 });
  expect(fake.connections).toHaveLength(0);
  stop();
  const stopEarly = watch();
  await vi.advanceTimersByTimeAsync(29_999);
  stopEarly();
  await vi.advanceTimersByTimeAsync(60_000);
  expect(onStall).toHaveBeenCalledTimes(1);
  expect(() => client.watchResources({
    scope: "installation", cursor: "x", relist: vi.fn(), onChange: vi.fn(), stallAfterMs: 0,
  })).toThrow(/stallAfterMs/);
});
