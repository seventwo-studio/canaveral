import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { ApiError, CanaveralClient, generateCredential, UncertainMutationError } from "../src/index.js";
import { validatedFetch } from "./contract.js";
import { retryAfterDelay } from "../src/backoff.js";
import { issue, project, scope } from "./fixtures.js";

beforeEach(() => {
  vi.useFakeTimers();
  vi.spyOn(Math, "random").mockReturnValue(0.5);
});
afterEach(() => {
  vi.useRealTimers();
  vi.restoreAllMocks();
});

const baseUrl = "http://127.0.0.1/api/v1";
const createProject = (client: CanaveralClient) => client.createProject({
  organisationId: scope.organisationId, body: { name: project.name },
});

it("replays generated IDs, preconditions and serialized input without exposing the prepared request", async () => {
  let tries = 0;
  const fake = validatedFetch(() => ({ status: 201, data: project, drop: tries++ === 0 }));
  const client = new CanaveralClient({ baseUrl, fetch: fake.fetch, mutationRetries: 0 });
  const result = await createProject(client).catch((error: unknown) => error);
  expect(result).toBeInstanceOf(UncertainMutationError);
  const error = result as UncertainMutationError;
  expect(error.operationId).toBe(fake.calls[0]!.headers.get("Operation-Id"));
  expect(error.canRetry).toBe(true);
  expect(JSON.stringify(error)).not.toContain(project.name);
  const replay = error.retry();
  await vi.advanceTimersByTimeAsync(250);
  expect((await replay).data).toEqual(project);
  expect(fake.calls[1]).toEqual(fake.calls[0]);
  fake.assertValid();
});

it("waits for exponential backoff and honors both Retry-After formats", async () => {
  const now = new Date("2026-07-01T12:00:00Z");
  vi.setSystemTime(now);
  let tries = 0;
  const fake = validatedFetch(() => {
    switch (++tries) {
      case 1: return issue(503, "unavailable");
      case 2: return { ...issue(503, "unavailable"), headers: { "Retry-After": "2" } };
      // The daemon sends seconds; a proxy may send an HTTP date (checked below).
      case 3: return { ...issue(503, "unavailable"), headers: { "Retry-After": "3" } };
      default: return { status: 201, data: project };
    }
  });
  const client = new CanaveralClient({ baseUrl, fetch: fake.fetch, mutationRetries: 3 });
  const request = createProject(client);
  await vi.advanceTimersByTimeAsync(249);
  expect(tries).toBe(1);
  await vi.advanceTimersByTimeAsync(1);
  expect(tries).toBe(2);
  await vi.advanceTimersByTimeAsync(1999);
  expect(tries).toBe(2);
  await vi.advanceTimersByTimeAsync(1);
  expect(tries).toBe(3);
  await vi.advanceTimersByTimeAsync(2999);
  expect(tries).toBe(3);
  await vi.advanceTimersByTimeAsync(1);
  await expect(request).resolves.toMatchObject({ data: project });
  expect(tries).toBe(4);
  fake.assertValid();
  vi.setSystemTime(now);
  expect(retryAfterDelay(new Date(now.getTime() + 5000).toUTCString())).toBe(5000);
  expect(retryAfterDelay(new Date(now.getTime() - 5000).toUTCString())).toBe(0);
});

it("blocks manual replay for sign-in and after the receipt deadline", async () => {
  const fake = validatedFetch(call => call.operation === "signIn"
    ? issue(503, "unavailable")
    : { status: 201, data: project, drop: true });
  const client = new CanaveralClient({ baseUrl, fetch: fake.fetch, mutationRetries: 0 });
  const signIn = await client.signIn({ body: { accountId: scope.organisationId, password: "example password", delivery: "cookie" } })
    .catch((error: unknown) => error) as UncertainMutationError;
  expect(signIn.canRetry).toBe(false);
  await expect(signIn.retry()).rejects.toThrow("cannot be replayed");
  const mutation = await createProject(client).catch((error: unknown) => error) as UncertainMutationError;
  vi.setSystemTime(Date.now() + 24 * 60 * 60 * 1000);
  // The window's end stops replays but never turns the unknown outcome into a definite error.
  const ended = await mutation.retry().catch((error: unknown) => error) as UncertainMutationError;
  expect(ended).toBeInstanceOf(UncertainMutationError);
  expect(ended).toMatchObject({ operationId: mutation.operationId, reason: "transport", canRetry: false });
  expect((ended.cause as Error).message).toContain("receipt window");
  expect(fake.calls).toHaveLength(2);
  fake.assertValid();
});

it("keeps increasing the delay across manual replays until the cap", async () => {
  const fake = validatedFetch(() => issue(503, "unavailable"));
  const client = new CanaveralClient({ baseUrl, fetch: fake.fetch, mutationRetries: 0 });
  let error = await createProject(client).catch((failure: unknown) => failure) as UncertainMutationError;
  let sent = 1;
  for (const delay of [250, 500, 1000, 2000, 4000, 8000, 16000, 30000, 30000]) {
    const replay = error.retry().catch((failure: unknown) => failure);
    await vi.advanceTimersByTimeAsync(delay - 1);
    expect(fake.calls).toHaveLength(sent);
    await vi.advanceTimersByTimeAsync(1);
    expect(fake.calls).toHaveLength(++sent);
    error = await replay as UncertainMutationError;
  }
  fake.assertValid();
});

it("replays the exact prepared mutation after a 408", async () => {
  let tries = 0;
  const fake = validatedFetch(() => ++tries === 1 ? issue(408, "request_timeout") : { status: 201, data: project });
  const client = new CanaveralClient({ baseUrl, fetch: fake.fetch });
  const request = createProject(client);
  await vi.advanceTimersByTimeAsync(249);
  expect(fake.calls).toHaveLength(1);
  await vi.advanceTimersByTimeAsync(1);
  await expect(request).resolves.toMatchObject({ data: project });
  expect(fake.calls[1]).toEqual(fake.calls[0]);
  fake.assertValid();
});

it("retries a timed-out read once and preserves the 408 problem if it fails again", async () => {
  const fake = validatedFetch(() => issue(408, "request_timeout"));
  const client = new CanaveralClient({ baseUrl, fetch: fake.fetch });
  const response = expect(client.getProject(scope)).rejects.toMatchObject({ status: 408, code: "request_timeout" });
  await vi.advanceTimersByTimeAsync(250);
  await response;
  expect(fake.calls).toHaveLength(2);
  expect(fake.calls[1]).toEqual(fake.calls[0]);
  expect(fake.calls[0]!.headers.has("Operation-Id")).toBe(false);
  fake.assertValid();
});

it("reports timed-out authentication operations as uncertain without automatic or manual replay", async () => {
  const fake = validatedFetch(() => issue(408, "request_timeout"));
  const client = new CanaveralClient({ baseUrl, fetch: fake.fetch });
  for (const response of [
    client.signIn({ body: { accountId: scope.organisationId, password: "example password", delivery: "cookie" } }),
    client.redeemSetup({ body: { token: generateCredential("setup") } }),
    client.signOut(),
  ]) {
    const error = await response.catch((failure: unknown) => failure);
    expect(error).toBeInstanceOf(UncertainMutationError);
    expect(error).toMatchObject({ reason: "timeout", status: 408, canRetry: false, apiError: { code: "request_timeout" } });
    expect((error as UncertainMutationError).apiError).toBeInstanceOf(ApiError);
  }
  await vi.advanceTimersByTimeAsync(30_000);
  expect(fake.calls).toHaveLength(3);
  fake.assertValid();
});

/** A fetch that records each request and answers with the handler's Response, honoring the abort signal. */
function rawFetch(handler: (attempt: number, signal: AbortSignal | undefined) => Promise<Response>) {
  const calls: { url: string; method: string; headers: Headers; body: unknown }[] = [];
  const fetcher: typeof fetch = async (input, init) => {
    calls.push({ url: String(input), method: init!.method!, headers: new Headers(init!.headers), body: init!.body });
    init?.signal?.throwIfAborted();
    const signal = init?.signal ?? undefined;
    return await new Promise<Response>((resolve, reject) => {
      signal?.addEventListener("abort", () => reject(signal.reason), { once: true });
      handler(calls.length, signal).then(resolve, reject);
    });
  };
  return { calls, fetch: fetcher };
}
const never = () => new Promise<Response>(() => {});
const problemResponse = (status: number, code: string) => new Response(JSON.stringify({
  status, code, type: `urn:canaveral:problem:${code}`, title: "Test response",
}), { status, headers: { "Content-Type": "application/problem+json" } });
const cutBody = () => new Response(new ReadableStream({
  start(controller) {
    controller.enqueue(new TextEncoder().encode('{"id":'));
    controller.error(new TypeError("Connection reset"));
  },
}), { status: 201, headers: { "Content-Type": "application/json" } });

describe("every unknown mutation outcome is one UncertainMutationError", () => {
  const causes: [string, (signal: AbortSignal | undefined) => Promise<Response>, string, number | undefined][] = [
    ["a 408 request_timeout problem", async () => problemResponse(408, "request_timeout"), "timeout", 408],
    ["a 408 without a problem body", async () => new Response("timeout", { status: 408 }), "timeout", undefined],
    ["a 5xx problem", async () => problemResponse(503, "unavailable"), "server", 503],
    ["a proxy 502 without a problem body", async () => new Response("<html>Bad gateway</html>", {
      status: 502, headers: { "Content-Type": "text/html" },
    }), "server", undefined],
    ["a network error after sending", async () => { throw new TypeError("Connection lost"); }, "transport", undefined],
    ["a success response whose body stream is cut", async () => cutBody(), "transport", undefined],
  ];
  for (const [label, reply, reason, status] of causes) {
    it(`after ${label}, with the same prepared replay`, async () => {
      const fake = rawFetch((attempt, signal) => attempt === 1 ? reply(signal) : Promise.resolve(new Response(JSON.stringify(project), {
        status: 201, headers: { "Content-Type": "application/json" },
      })));
      const client = new CanaveralClient({ baseUrl, fetch: fake.fetch, mutationRetries: 0 });
      const error = await createProject(client).catch((failure: unknown) => failure);
      expect(error).toBeInstanceOf(UncertainMutationError);
      const uncertain = error as UncertainMutationError;
      expect(uncertain).toMatchObject({ reason, canRetry: true, operationId: fake.calls[0]!.headers.get("Operation-Id") });
      expect(uncertain.status).toBe(status);
      expect(uncertain.apiError?.status).toBe(status);
      const replay = uncertain.retry();
      await vi.advanceTimersByTimeAsync(30_000);
      await expect(replay).resolves.toMatchObject({ data: project });
      expect(fake.calls[1]).toEqual(fake.calls[0]);
    });
  }

  it("after the caller aborts a dispatched request, keeping its operation ID for replay", async () => {
    const fake = rawFetch(attempt => attempt === 1 ? never() : Promise.resolve(new Response(JSON.stringify(project), {
      status: 201, headers: { "Content-Type": "application/json" },
    })));
    const client = new CanaveralClient({ baseUrl, fetch: fake.fetch });
    const controller = new AbortController();
    const request = client.createProject({ organisationId: scope.organisationId, body: { name: project.name }, signal: controller.signal })
      .catch((failure: unknown) => failure);
    await vi.advanceTimersByTimeAsync(0);
    expect(fake.calls).toHaveLength(1);
    controller.abort();
    const error = await request as UncertainMutationError;
    expect(error).toBeInstanceOf(UncertainMutationError);
    expect(error).toMatchObject({ reason: "aborted", canRetry: true, operationId: fake.calls[0]!.headers.get("Operation-Id") });
    expect((error.cause as Error).name).toBe("AbortError");
    await expect(error.retry()).resolves.toMatchObject({ data: project });
    expect(fake.calls[1]).toEqual(fake.calls[0]);
  });

  it("after the caller aborts during an automatic retry delay", async () => {
    const fake = rawFetch(async () => problemResponse(503, "unavailable"));
    const client = new CanaveralClient({ baseUrl, fetch: fake.fetch, mutationRetries: 3 });
    const controller = new AbortController();
    const request = client.createProject({ organisationId: scope.organisationId, body: { name: project.name }, signal: controller.signal })
      .catch((failure: unknown) => failure);
    await vi.advanceTimersByTimeAsync(100);
    controller.abort();
    expect(await request).toMatchObject({ name: "UncertainMutationError", reason: "aborted", canRetry: true });
    expect(fake.calls).toHaveLength(1);
  });

  it("after an aborted sign-out, without a replay", async () => {
    const fake = rawFetch(never);
    const client = new CanaveralClient({ baseUrl, fetch: fake.fetch });
    const controller = new AbortController();
    const request = client.signOut({ signal: controller.signal }).catch((failure: unknown) => failure);
    await vi.advanceTimersByTimeAsync(0);
    controller.abort();
    expect(await request).toMatchObject({ name: "UncertainMutationError", reason: "aborted", canRetry: false });
  });

  it("but not when the abort happens before dispatch, or for reads", async () => {
    const fake = rawFetch(never);
    const client = new CanaveralClient({ baseUrl, fetch: fake.fetch });
    const before = AbortSignal.abort();
    const mutation = await client.createProject({ organisationId: scope.organisationId, body: { name: project.name }, signal: before })
      .catch((failure: unknown) => failure);
    expect(mutation).toBe(before.reason);
    expect(fake.calls).toHaveLength(0);
    const controller = new AbortController();
    const read = client.getProject({ ...scope, signal: controller.signal }).catch((failure: unknown) => failure);
    await vi.advanceTimersByTimeAsync(0);
    controller.abort();
    expect(await read).toBe(controller.signal.reason);
  });

  it("but not for a definite API refusal", async () => {
    const fake = rawFetch(async () => problemResponse(409, "operation_conflict"));
    const client = new CanaveralClient({ baseUrl, fetch: fake.fetch });
    const error = await createProject(client).catch((failure: unknown) => failure);
    expect(error).toBeInstanceOf(ApiError);
    expect(error).toMatchObject({ status: 409, code: "operation_conflict" });
  });
});
