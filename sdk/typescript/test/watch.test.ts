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
