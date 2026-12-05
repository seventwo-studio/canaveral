import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { CanaveralClient } from "../src/index.js";
import { issue, node, scope } from "./fixtures.js";
import { sockets } from "./socket.js";

beforeEach(() => vi.spyOn(Math, "random").mockReturnValue(0.5));
afterEach(() => { vi.useRealTimers(); vi.restoreAllMocks(); });

it("resumes from checkpoints, re-lists on expiry, and closes on revocation", async () => {
  vi.useFakeTimers();
  const fake = sockets();
  const client = new CanaveralClient({ baseUrl: "https://example.test/api/v1", socket: fake.factory });
  const relist = vi.fn(async () => "fresh-checkpoint");
  const onChange = vi.fn();
  const onState = vi.fn();
  const stop = client.watchResources({ scope: "installation", cursor: "first", relist, onChange, onState });
  const [first] = fake.connections;
  expect(first!.url.protocol).toBe("wss:");
  expect(first!.url.searchParams.get("cursor")).toBe("first");
  first!.socket.open();
  first!.socket.message({
    version: 1, type: "upsert", cursor: "upsert-first", subject: { kind: "node", id: node.id },
    resourceVersion: node.version, resource: node,
  });
  expect(onChange).toHaveBeenCalledTimes(1);
  first!.socket.message({ version: 1, type: "checkpoint", cursor: "saved" });
  first!.socket.close(1006);
  await vi.advanceTimersByTimeAsync(250);
  const second = fake.connections[1]!;
  expect(second.url.searchParams.get("cursor")).toBe("saved");
  second.socket.open();
  second.socket.message({ version: 1, type: "problem", problem: issue(410, "cursor_expired").data });
  await vi.runOnlyPendingTimersAsync();
  const third = fake.connections[2]!;
  expect(relist).toHaveBeenCalledTimes(1);
  expect(third.url.searchParams.get("cursor")).toBe("fresh-checkpoint");
  third.socket.open();
  third.socket.close(4403);
  expect(onState).toHaveBeenLastCalledWith("revoked");
  await vi.advanceTimersByTimeAsync(60_000);
  expect(fake.connections).toHaveLength(3);
  stop();
});

it("re-lists after an opaque failed browser upgrade and backs off on repeated failure", async () => {
  vi.useFakeTimers();
  const fake = sockets();
  const client = new CanaveralClient({ baseUrl: "http://127.0.0.1/api/v1", socket: fake.factory });
  const stop = client.watchResources({
    scope: "project", ...scope, cursor: "old", relist: async () => "new", onChange() {},
  });
  fake.connections[0]!.socket.close(1006);
  await vi.advanceTimersByTimeAsync(249);
  expect(fake.connections).toHaveLength(1);
  await vi.advanceTimersByTimeAsync(1);
  const second = fake.connections[1]!;
  expect(second.url.searchParams.get("cursor")).toBe("new");
  expect(second.url.searchParams.get("projectId")).toBe(scope.projectId);
  second.socket.close(1006);
  await vi.advanceTimersByTimeAsync(499);
  expect(fake.connections).toHaveLength(2);
  stop();
  await vi.advanceTimersByTimeAsync(5_000);
  expect(fake.connections).toHaveLength(2);
});

it("passes token authentication in the socket handshake headers", () => {
  const fake = sockets();
  const client = new CanaveralClient({
    baseUrl: "https://example.test/api/v1", credentials: { kind: "projectKey", token: "fixture" }, socket: fake.factory,
  });
  const stop = client.watchResources({ scope: "project", ...scope, relist: async () => null, onChange() {} });
  expect(fake.connections[0]!.headers.Authorization?.startsWith("ProjectKey ")).toBe(true);
  expect(fake.connections[0]!.url.search).not.toContain("fixture");
  stop();
});

it("backs off repeated problem frames and relists once per failed upgrade step", async () => {
  vi.useFakeTimers();
  const fake = sockets();
  const client = new CanaveralClient({ baseUrl: "http://127.0.0.1/api/v1", socket: fake.factory });
  const relist = vi.fn(async () => "fresh");
  const stop = client.watchResources({ scope: "installation", relist, onChange() {} });
  const fatal = { version: 1, type: "problem", problem: issue(503, "unavailable").data };
  fake.connections[0]!.socket.open();
  fake.connections[0]!.socket.message(fatal);
  await vi.advanceTimersByTimeAsync(250);
  fake.connections[1]!.socket.open();
  fake.connections[1]!.socket.message(fatal);
  await vi.advanceTimersByTimeAsync(499);
  expect(fake.connections).toHaveLength(2);
  await vi.advanceTimersByTimeAsync(1);
  fake.connections[2]!.socket.close(1006);
  fake.connections[2]!.socket.close(1006);
  await vi.advanceTimersByTimeAsync(999);
  expect(relist).not.toHaveBeenCalled();
  await vi.advanceTimersByTimeAsync(1);
  expect(relist).toHaveBeenCalledTimes(1);
  expect(fake.connections).toHaveLength(4);
  stop();
});

it("waits for the jittered reconnect deadline before relisting a failed upgrade", async () => {
  vi.useFakeTimers();
  vi.mocked(Math.random).mockReturnValue(0.9);
  const fake = sockets();
  const client = new CanaveralClient({ baseUrl: "http://127.0.0.1/api/v1", socket: fake.factory });
  const relist = vi.fn(async () => "fresh");
  const stop = client.watchResources({ scope: "installation", relist, onChange() {} });
  fake.connections[0]!.socket.close(1006);
  await vi.advanceTimersByTimeAsync(299);
  expect(relist).not.toHaveBeenCalled();
  await vi.advanceTimersByTimeAsync(1);
  expect(relist).toHaveBeenCalledTimes(1);
  stop();
});
