import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { CanaveralClient, UncertainMutationError } from "../src/index.js";
import { validatedFetch } from "./contract.js";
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
      case 3: return { ...issue(503, "unavailable"), headers: {
        "Retry-After": new Date(now.getTime() + 5000).toUTCString(),
      } };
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
  await vi.advanceTimersByTimeAsync(2749);
  expect(tries).toBe(3);
  await vi.advanceTimersByTimeAsync(1);
  await expect(request).resolves.toMatchObject({ data: project });
  expect(tries).toBe(4);
  fake.assertValid();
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
  await expect(mutation.retry()).rejects.toThrow("receipt window");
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
