import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { ApiError, CanaveralClient, establishesOutcome, UncertainMutationError } from "../src/index.js";
import { project, scope } from "./fixtures.js";

// The mutation outcome invariant (src/client.ts): once a mutation has been dispatched and no
// response has established its outcome, the outcome stays unknown for that operation ID.

beforeEach(() => {
  vi.useFakeTimers();
  vi.spyOn(Math, "random").mockReturnValue(0.5);
});
afterEach(() => {
  vi.useRealTimers();
  vi.restoreAllMocks();
});

const baseUrl = "http://127.0.0.1/api/v1";
interface Dispatch { at: number; url: string; operationId: string | null; authorization: string | null; body: unknown }

const problem = (status: number, code: string, headers: Record<string, string> = {}) => new Response(JSON.stringify({
  status, code, type: `urn:canaveral:problem:${code}`, title: "Test response",
}), { status, headers: { "Content-Type": "application/problem+json", ...headers } });
const created = () => new Response(JSON.stringify(project), { status: 201, headers: { "Content-Type": "application/json" } });

/** A fetch that records each dispatch and answers with `reply`, honouring the abort signal. */
function daemon(reply: (dispatch: number, signal?: AbortSignal) => Response | Promise<Response>) {
  const dispatches: Dispatch[] = [];
  const fetcher: typeof fetch = async (input, init) => {
    const headers = new Headers(init?.headers);
    dispatches.push({
      at: Date.now(), url: String(input), operationId: headers.get("Operation-Id"),
      authorization: headers.get("Authorization"), body: init?.body,
    });
    const signal = init?.signal ?? undefined;
    signal?.throwIfAborted();
    return await new Promise<Response>((resolve, reject) => {
      signal?.addEventListener("abort", () => reject(signal.reason), { once: true });
      Promise.resolve().then(() => reply(dispatches.length, signal)).then(resolve, reject);
    });
  };
  return { dispatches, fetch: fetcher };
}

const create = (client: CanaveralClient, signal?: AbortSignal) =>
  client.createProject({ organisationId: scope.organisationId, body: { name: project.name }, signal });
const settle = <T>(promise: Promise<T>): Promise<{ value?: T; error?: unknown }> =>
  promise.then(value => ({ value }), (error: unknown) => ({ error }));

describe("a refused same-ID retry", () => {
  it("keeps the outcome unknown after a lost reply and a 401, and replays after re-authentication", async () => {
    const fake = daemon(dispatch => {
      if (dispatch === 1) throw new TypeError("Connection lost after the commit");
      if (dispatch === 2) return problem(401, "unauthenticated");
      return created();
    });
    const client = new CanaveralClient({ baseUrl, fetch: fake.fetch, credentials: { kind: "bearer", token: "expired" } });
    const result = settle(create(client));
    await vi.advanceTimersByTimeAsync(250);
    const { error } = await result as { error: UncertainMutationError };
    expect(error).toBeInstanceOf(UncertainMutationError);
    expect(error).toMatchObject({ reason: "refused", status: 401, canRetry: true, apiError: { code: "unauthenticated" } });
    expect(error.apiError).toBeInstanceOf(ApiError);
    expect(error.cause).toBe(error.apiError);
    await expect(error.retry(undefined, { token: "renewed" })).resolves.toMatchObject({ data: project });
    expect(fake.dispatches).toHaveLength(3);
    expect(fake.dispatches.map(d => d.authorization)).toEqual(["Bearer expired", "Bearer expired", "Bearer renewed"]);
    for (const dispatch of fake.dispatches) {
      expect([dispatch.url, dispatch.operationId, dispatch.body])
        .toEqual([fake.dispatches[0]!.url, fake.dispatches[0]!.operationId, fake.dispatches[0]!.body]);
    }
  });

  it("is a definite refusal when no earlier dispatch is unknown", async () => {
    const fake = daemon(() => problem(401, "unauthenticated"));
    const client = new CanaveralClient({ baseUrl, fetch: fake.fetch });
    const { error } = await settle(create(client));
    expect(error).toBeInstanceOf(ApiError);
    expect(error).toMatchObject({ status: 401 });
    expect(fake.dispatches).toHaveLength(1);
  });

  it.each([
    [409, "operation_conflict", true],
    [409, "already_exists", true],
    [412, "version_conflict", true],
    [422, "budget_cpu_exceeded", true],
    [400, "invalid_request", false],
    [403, "forbidden", false],
    [404, "not_found", false],
    [429, "rate_limited", false],
    [429, "receipt_quota_exceeded", false],
    [401, "invalid_credentials", false],
  ] as const)("after a lost reply, %i %s establishes the outcome: %s", async (status, code, established) => {
    expect(establishesOutcome(new ApiError(status, {
      status, code, type: `urn:canaveral:problem:${code}`, title: "Test",
    }, null))).toBe(established);
    const fake = daemon(dispatch => {
      if (dispatch === 1) throw new TypeError("Connection lost");
      return problem(status, code);
    });
    const client = new CanaveralClient({ baseUrl, fetch: fake.fetch });
    const result = settle(create(client));
    await vi.advanceTimersByTimeAsync(250);
    const { error } = await result as { error: Error };
    if (established) {
      expect(error).toBeInstanceOf(ApiError);
    } else {
      expect(error).toBeInstanceOf(UncertainMutationError);
      expect(error).toMatchObject({ reason: "refused", status, canRetry: true });
    }
  });
});

it("keeps the last 503 and its absolute Retry-After deadline through an abort during the delay", async () => {
  const fake = daemon(dispatch => dispatch === 1 ? problem(503, "unavailable", { "Retry-After": "60" }) : created());
  const client = new CanaveralClient({ baseUrl, fetch: fake.fetch, mutationRetries: 3 });
  const controller = new AbortController();
  const started = Date.now();
  const result = settle(create(client, controller.signal));
  await vi.advanceTimersByTimeAsync(10_000);
  controller.abort();
  const { error } = await result as { error: UncertainMutationError };
  expect(error).toBeInstanceOf(UncertainMutationError);
  expect(error).toMatchObject({ reason: "aborted", status: 503, canRetry: true, apiError: { code: "unavailable" } });
  expect(error.retryAt).toBe(started + 60_000);
  const replay = settle(error.retry());
  await vi.advanceTimersByTimeAsync(49_999);
  expect(fake.dispatches).toHaveLength(1);
  await vi.advanceTimersByTimeAsync(1);
  expect(await replay).toMatchObject({ value: { data: project } });
  expect(fake.dispatches[1]!.at).toBe(started + 60_000);
});

// Property: random sequences of lost replies, 408, 5xx, 503 with Retry-After, 401, aborts,
// success receipts and conflicts never turn an unknown outcome into a definite error, and
// every dispatch repeats the same operation ID, URL and body no earlier than Retry-After.
type Event = "lost" | "lost-committed" | "408" | "500" | "503" | "401" | "hang" | "success" | "conflict";
const events: Event[] = ["lost", "lost-committed", "408", "500", "503", "401", "hang", "success", "conflict"];

function random(seed: number) {
  let state = seed >>> 0;
  return () => {
    state = (state + 0x6d2b79f5) >>> 0;
    let t = state;
    t = Math.imul(t ^ (t >>> 15), t | 1);
    t ^= t + Math.imul(t ^ (t >>> 7), t | 61);
    return ((t ^ (t >>> 14)) >>> 0) / 4294967296;
  };
}

async function scenario(seed: number) {
  const next = random(seed);
  const pick = <T>(items: readonly T[]) => items[Math.floor(next() * items.length)]!;
  const script = Array.from({ length: 1 + Math.floor(next() * 8) }, () => pick(events));
  let model: "not-sent" | "unknown" | "established" = "not-sent";
  let lastProblem: number | undefined;
  let notBefore = 0;
  let controller = new AbortController();
  let token = 0;
  const early: number[] = [];
  const fake = daemon((dispatch, signal) => {
    // An assertion thrown here would reach the SDK as a transport failure, so record it.
    if (Date.now() < notBefore) early.push(dispatch);
    const event = script[dispatch - 1] ?? "success";
    const before = model;
    model = event === "success" || event === "conflict" || (event === "401" && before === "not-sent") ? "established" : "unknown";
    switch (event) {
      case "lost": case "lost-committed": throw new TypeError("Connection lost");
      case "408": lastProblem = 408; return problem(408, "request_timeout");
      case "500": lastProblem = 500; return problem(500, "internal");
      case "503": {
        const seconds = 1 + Math.floor(next() * 60);
        notBefore = Date.now() + seconds * 1000;
        lastProblem = 503;
        return problem(503, "unavailable", { "Retry-After": String(seconds) });
      }
      case "401": lastProblem = 401; return problem(401, "unauthenticated");
      case "hang": {
        const abort = controller;
        setTimeout(() => abort.abort(), Math.floor(next() * 1000));
        return new Promise<Response>((_, reject) => signal?.addEventListener("abort", () => reject(signal.reason)));
      }
      case "success": return created();
      case "conflict": return problem(409, "operation_conflict");
    }
  });
  const client = new CanaveralClient({
    baseUrl, fetch: fake.fetch, mutationRetries: Math.floor(next() * 4), credentials: { kind: "bearer", token: "session-0" },
  });
  let call: () => Promise<unknown> = () => create(client, controller.signal);
  for (let calls = 0; calls < 24; calls++) {
    // The caller may give up at any point: during a delay, a dispatch or not at all.
    const abortAfter = next() < 0.3 ? Math.floor(next() * 70_000) : undefined;
    const abortTimer = abortAfter === undefined ? undefined : setTimeout(() => controller.abort(), abortAfter);
    let outcome: { value?: unknown; error?: unknown } | undefined;
    void settle(call()).then(result => { outcome = result; });
    for (let tick = 0; !outcome && tick < 1000; tick++) await vi.advanceTimersToNextTimerAsync();
    clearTimeout(abortTimer);
    const label = `seed ${seed}: ${script.join(",")} call ${calls}`;
    expect(outcome, label).toBeDefined();
    expect(early, `${label}: dispatched before Retry-After`).toEqual([]);
    const first = fake.dispatches[0];
    for (const dispatch of fake.dispatches) {
      expect([dispatch.url, dispatch.operationId, dispatch.body], label).toEqual([first!.url, first!.operationId, first!.body]);
    }
    const { value, error } = outcome!;
    if (error instanceof UncertainMutationError) {
      expect(model, label).toBe("unknown");
      expect(error.operationId, label).toBe(first!.operationId);
      expect(error.status, label).toBe(lastProblem);
      expect(error.retryAt, label).toBeGreaterThanOrEqual(notBefore);
      if (!error.canRetry) return;
      controller = new AbortController();
      const renewed = error.reason === "refused" ? { token: `session-${++token}` } : undefined;
      const signal = controller.signal;
      call = () => error.retry(signal, renewed);
      continue;
    }
    if (error instanceof ApiError) {
      expect(model, label).toBe("established");
      expect([409, 401], label).toContain(error.status);
    } else if (error !== undefined) {
      expect(model, label).toBe("not-sent");
      expect((error as Error).name, label).toBe("AbortError");
    } else {
      expect(model, label).toBe("established");
      expect(value, label).toMatchObject({ data: project });
    }
    return;
  }
}

it("holds the outcome invariant over random failure sequences", async () => {
  const base = Number(process.env.CANAVERAL_TEST_SEED ?? 1729);
  const runs = 400;
  console.log(`Mutation outcome seeds ${base} to ${base + runs - 1}`);
  for (let seed = base; seed < base + runs; seed++) await scenario(seed);
});
