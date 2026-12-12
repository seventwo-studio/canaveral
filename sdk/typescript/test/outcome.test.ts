import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { ApiError, CanaveralClient, establishesOutcome, UncertainMutationError } from "../src/index.js";
import { node, project, scope } from "./fixtures.js";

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
  ...(code === "budget_cpu_exceeded" ? { field: "/budgets/permanent/cpuMillicores" } : {}),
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
    // The API does not yet publish which codes come only from the receipt lookup, and the
    // daemon can answer operation_conflict for a replay whose node changed after the commit.
    // No refusal establishes the outcome until it does.
    [409, "operation_conflict", false],
    [409, "already_exists", false],
    [412, "version_conflict", false],
    [428, "precondition_required", false],
    [409, "last_owner", false],
    // A cluster guard rejects a stale incarnation before the receipt lookup.
    [409, "stale_incarnation", false],
    [409, "untrusted_certificate_issuer", false],
    [409, "node_not_active", false],
    [422, "budget_cpu_exceeded", false],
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
    // Node edits document conditional and budget errors as well as common refusals.
    const result = settle(client.editNode({ nodeId: node.id, version: node.version, body: { name: node.name } }));
    await vi.advanceTimersByTimeAsync(250);
    const { error } = await result as { error: Error };
    if (established) {
      expect(error).toBeInstanceOf(ApiError);
    } else {
      expect(error).toBeInstanceOf(UncertainMutationError);
      // The trust-bundle error is internal-only. Public response validation rejects it,
      // while preserving uncertainty and the same-ID replay.
      expect(error).toMatchObject(code === "untrusted_certificate_issuer"
        ? { reason: "transport", canRetry: true, validationError: { status } }
        : { reason: "refused", status, canRetry: true });
    }
  });
});

describe("a replay that cannot be prepared", () => {
  const lostAfterCommit = () => daemon(dispatch => {
    if (dispatch === 1) throw new TypeError("Connection lost after the commit");
    return created();
  });

  it.each([
    ["a cookie client", { kind: "cookie" } as const, "renewed"],
    ["an anonymous client", { kind: "anonymous" } as const, "renewed"],
    ["a malformed bearer token", { kind: "bearer", token: "session" } as const, "bad\ntoken"],
    ["an empty project key", { kind: "projectKey", token: "key" } as const, ""],
  ])("keeps the outcome unknown for %s", async (_, credentials, token) => {
    const fake = lostAfterCommit();
    vi.stubGlobal("location", { origin: "http://127.0.0.1" });
    const client = new CanaveralClient({ baseUrl, fetch: fake.fetch, credentials, mutationRetries: 0 });
    vi.unstubAllGlobals();
    const { error } = await settle(create(client)) as { error: UncertainMutationError };
    expect(error).toBeInstanceOf(UncertainMutationError);
    const { error: replayed } = await settle(error.retry(undefined, { token })) as { error: UncertainMutationError };
    expect(replayed).toBeInstanceOf(UncertainMutationError);
    expect(replayed).toMatchObject({
      operationId: error.operationId, reason: error.reason, retryAt: error.retryAt, apiError: error.apiError, canRetry: true,
    });
    expect(replayed.cause).toBeInstanceOf(TypeError);
    expect(fake.dispatches).toHaveLength(1);
    // The same replay still works once it can be prepared.
    await vi.advanceTimersByTimeAsync(Math.max(0, error.retryAt - Date.now()));
    await expect(replayed.retry()).resolves.toMatchObject({ data: project });
    expect(fake.dispatches.map(d => d.operationId)).toEqual([error.operationId, error.operationId]);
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

// Property: a fake daemon with a receipt store, pre-receipt guards and lost requests and
// replies. Over random sequences, the SDK never reports a definite result that differs from
// the operation's recorded outcome, never turns an unknown outcome into a definite error,
// and repeats the same operation ID, URL and body no earlier than Retry-After.
//
// Each dispatch is one of:
// - lost-before: the request never reaches the daemon.
// - lost-after: the daemon processes it (commit or recorded rejection) and the reply is lost.
// - guard: a check before the receipt lookup refuses it; nothing is recorded.
// - 408 / 500: the daemon may or may not process it before failing.
// - 503: the daemon refuses it before proposing, with Retry-After.
// - process: the daemon processes it and replies (the recorded outcome on a replay).
// - hang: the reply never arrives and the caller aborts.
type Event = "lost-before" | "lost-after" | "guard" | "408" | "500" | "503" | "process" | "hang";
const events: Event[] = ["lost-before", "lost-after", "guard", "408", "500", "503", "process", "hang"];

/** Problems a daemon returns before the receipt lookup. The SDK must not treat them as established. */
const guards = [
  [401, "unauthenticated"], [401, "invalid_credentials"], [403, "forbidden"], [404, "not_found"],
  [400, "invalid_request"], [409, "stale_incarnation"],
  [409, "node_not_active"], [429, "rate_limited"], [429, "receipt_quota_exceeded"],
] as const;
/** Application rejections the daemon records in the receipt. */
const rejections = [[409, "already_exists"], [412, "version_conflict"], [409, "last_owner"]] as const;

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

type Recorded = { kind: "success" } | { kind: "rejected"; status: number; code: string };

async function scenario(seed: number) {
  const next = random(seed);
  const pick = <T>(items: readonly T[]) => items[Math.floor(next() * items.length)]!;
  const script = Array.from({ length: 1 + Math.floor(next() * 8) }, () => pick(events));
  // The daemon's state for this operation ID: its receipt, once one is recorded.
  let receipt: Recorded | undefined;
  let lastProblem: number | undefined;
  let notBefore = 0;
  let controller = new AbortController();
  let token = 0;
  const early: number[] = [];
  /** The daemon looks up the receipt and, without one, decides and records the outcome. */
  const processed = (): Recorded => {
    receipt ??= next() < 0.7 ? { kind: "success" } : { kind: "rejected", ...(([status, code]) => ({ status, code }))(pick(rejections)) };
    return receipt;
  };
  const reply = (outcome: Recorded) => outcome.kind === "success"
    ? Response.json(project) : problem(outcome.status, outcome.code);
  const fake = daemon((dispatch, signal) => {
    // An assertion thrown here would reach the SDK as a transport failure, so record it.
    if (Date.now() < notBefore) early.push(dispatch);
    const event = script[dispatch - 1] ?? "process";
    switch (event) {
      case "lost-before": throw new TypeError("Connection lost before the request arrived");
      case "lost-after": processed(); throw new TypeError("Connection lost after the commit");
      case "guard": {
        const [status, code] = pick(guards);
        lastProblem = status;
        return problem(status, code);
      }
      case "408": if (next() < 0.5) processed(); lastProblem = 408; return problem(408, "request_timeout");
      case "500": if (next() < 0.5) processed(); lastProblem = 500; return problem(500, "internal");
      case "503": {
        const seconds = 1 + Math.floor(next() * 60);
        notBefore = Date.now() + seconds * 1000;
        lastProblem = 503;
        return problem(503, "unavailable", { "Retry-After": String(seconds) });
      }
      case "process": {
        const outcome = processed();
        if (outcome.kind === "rejected") lastProblem = outcome.status;
        return reply(outcome);
      }
      case "hang": {
        if (next() < 0.5) processed();
        const abort = controller;
        setTimeout(() => abort.abort(), Math.floor(next() * 1000));
        return new Promise<Response>((_, reject) => signal?.addEventListener("abort", () => reject(signal.reason)));
      }
    }
  });
  const client = new CanaveralClient({
    baseUrl, fetch: fake.fetch, mutationRetries: Math.floor(next() * 4), credentials: { kind: "bearer", token: "session-0" },
  });
  // Conditional edits can record a version_conflict; creation has no precondition.
  let call: () => Promise<unknown> = () => client.editProject({
    ...scope, version: project.version, body: { name: project.name }, signal: controller.signal,
  });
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
      expect(fake.dispatches.length, label).toBeGreaterThan(0);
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
      // A definite refusal must be the recorded outcome, or the only dispatch's refusal
      // when nothing was recorded at all.
      if (receipt) {
        expect(receipt, label).toEqual({ kind: "rejected", status: error.status, code: error.code });
      } else {
        expect(fake.dispatches.length, label).toBe(1);
      }
    } else if (error !== undefined) {
      expect(fake.dispatches, label).toEqual([]);
      expect((error as Error).name, label).toBe("AbortError");
    } else {
      expect(receipt, label).toEqual({ kind: "success" });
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
