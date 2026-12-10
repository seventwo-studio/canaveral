/*
 * Mutation outcome invariant
 *
 * Once a mutation has been dispatched and no response has established its outcome, the
 * outcome stays "unknown" for that operation ID until a response establishes it. Nothing
 * else (a later refusal, an abort, a new error or the end of the receipt window) may
 * replace "unknown" with a definite error.
 *
 * Each prepared mutation carries an explicit `Progress` through automatic retries and into
 * the replay attached to `UncertainMutationError`:
 *
 *   not-sent --dispatch--> unknown --establishing response--> established
 *                           ^    |   (2xx resolves; an established refusal is ApiError)
 *                           +----+   408, 5xx, transport failure, abort, or a refusal
 *                                    issued before the daemon looked up the receipt
 *
 * The daemon checks authentication and authorization before it looks up an operation's
 * receipt, so such a refusal of a same-ID retry says nothing about the earlier dispatch.
 * `establishesOutcome` lists which responses do establish it. An abort before the first
 * dispatch leaves the state "not-sent" and rejects with the signal's reason.
 */
import { retryAfterDelay, retryDelay, waitForRetry } from "./backoff.js";
import { routes } from "./routes.js";
import type { components, operations } from "./schema.js";
import { startWatch } from "./watch.js";
import type { WatchFactory, WatchOptions } from "./watch.js";

export type Schemas = components["schemas"];
export type Operation = keyof operations;
type HttpOperation = Exclude<Operation, "watchResources">;
type Path<K extends HttpOperation> = NonNullable<operations[K]["parameters"]["path"]>;
type Query<K extends HttpOperation> = NonNullable<operations[K]["parameters"]["query"]>;
type Header<K extends HttpOperation> = NonNullable<operations[K]["parameters"]["header"]>;
type JsonBody<T> = T extends { content: { "application/json": infer B } } ? B : never;
type Body<K extends HttpOperation> = JsonBody<NonNullable<operations[K]["requestBody"]>>;
type Success<K extends HttpOperation> = operations[K]["responses"][
  Extract<keyof operations[K]["responses"], 200 | 201 | 204>
];
type Output<K extends HttpOperation> = [JsonBody<Success<K>>] extends [never] ? void : JsonBody<Success<K>>;
type WithDefault<T, D extends PropertyKey> = T extends object ? Omit<T, D> & Partial<Pick<T, Extract<keyof T, D>>> : never;
type RequestOptions<K extends HttpOperation, Id extends keyof Path<K>, Owner extends keyof Body<K>> =
  & { signal?: AbortSignal }
  & ([Path<K>] extends [never] ? object : WithDefault<Path<K>, Id>)
  & ([Query<K>] extends [never] ? object : Query<K>)
  & ([Body<K>] extends [never] ? object : { body: WithDefault<Body<K>, Owner> })
  & ([Header<K>] extends [never] ? object :
    ("Operation-Id" extends keyof Header<K> ? { operationId?: string } : object) &
    ("If-Match" extends keyof Header<K> ? { version: number } : object));

export type Credentials =
  | { kind: "cookie" }
  | { kind: "anonymous" }
  | { kind: "bearer" | "projectKey"; token: string };

export interface ClientOptions {
  /** Absolute HTTP(S) URL of the API, including /api/v1. Defaults to the browser's same origin. */
  baseUrl?: string | URL;
  credentials?: Credentials;
  fetch?: typeof fetch;
  socket?: WatchFactory;
  /** Number of automatic retries after an uncertain replayable mutation. Defaults to one. */
  mutationRetries?: number;
}

/** The daemon keeps operation receipts for 24 hours; replay only inside that window. */
const receiptWindow = 24 * 60 * 60 * 1000;

interface PreparedRequest {
  url: URL;
  init: Omit<RequestInit, "signal">;
  operationId?: string;
  replayable: boolean;
  deadline: number;
}

export interface ApiResponse<T> {
  data: T;
  /**
   * Parsed strong ETag when present. A single organisation's version is only
   * available here; organisation list items also carry it as `version`.
   */
  version?: number;
}

export class ApiError extends Error {
  readonly code: Schemas["ErrorCode"];
  constructor(readonly status: number, readonly problem: Schemas["Problem"], readonly retryAfter: string | null) {
    super(`Canaveral API: ${problem.code} (${status})`);
    this.name = "ApiError";
    this.code = problem.code;
  }
}

export class TransportError extends Error {
  constructor(options?: ErrorOptions) {
    super("Could not read the Canaveral API response.", options);
    this.name = "TransportError";
  }
}

/**
 * Whether a problem returned for a dispatch establishes the outcome of its operation ID.
 * `true`: the daemon returns this code only after it looked up the operation's receipt,
 * either as the recorded result or as a rejection it records in a new receipt, so a later
 * dispatch with the same ID gets the same answer. `false`: the daemon or a proxy can return
 * it before the receipt lookup (authentication, authorization, request parsing, rate and
 * quota limits, timeouts, store failures), or the code is ambiguous, such as a `not_found`
 * that hides an inaccessible resource. A new code must be classified here.
 */
const establishedByCode: Record<Schemas["ErrorCode"], boolean> = {
  operation_conflict: true,
  already_exists: true,
  first_owner_setup_complete: true,
  parent_not_empty: true,
  membership_fanout_exceeded: true,
  last_owner: true,
  version_conflict: true,
  certificate_change_forbidden: true,
  node_identity_in_use: true,
  role_has_reservations: true,
  assignment_already_reserved: true,
  reservation_limit_exceeded: true,
  stale_incarnation: true,
  last_control_node: true,
  node_has_reservations: true,
  no_eligible_node: true,
  node_affinity_mismatch: true,
  node_excluded: true,
  node_fenced: true,
  node_draining: true,
  node_over_committed: true,
  node_tenancy_mismatch: true,
  platform_mismatch: true,
  macos_guest_limit: true,
  preemption_required: true,
  no_role: true,
  architecture_mismatch: true,
  insufficient_cpu: true,
  insufficient_memory: true,
  insufficient_disk: true,
  insufficient_gpu_memory: true,
  insufficient_failover_reserve: true,
  failover_reserve_occupied: true,
  budget_cpu_exceeded: true,
  budget_memory_exceeded: true,
  budget_disk_exceeded: true,
  budget_gpu_memory_exceeded: true,
  invalid_failover_reserve: true,
  invalid_request: false,
  unauthenticated: false,
  invalid_credentials: false,
  forbidden: false,
  origin_rejected: false,
  not_found: false,
  method_not_allowed: false,
  request_timeout: false,
  payload_too_large: false,
  unsupported_media_type: false,
  upgrade_required: false,
  precondition_required: false,
  receipt_quota_exceeded: false,
  rate_limited: false,
  cursor_expired: false,
  untrusted_certificate_issuer: false,
  node_not_active: false,
  internal: false,
  unavailable: false,
};

/**
 * Whether a problem answering a same-ID retry, after an earlier dispatch left the outcome
 * unknown, establishes that outcome. 401, 403, 404, 408, 429 and 5xx never do.
 */
export function establishesOutcome(error: ApiError): boolean {
  if ([401, 403, 404, 408, 429].includes(error.status) || error.status >= 500) return false;
  return establishedByCode[error.code] === true;
}

/**
 * Why a dispatched mutation's outcome is unknown, from the most recent dispatch.
 * - `timeout`: the API or a proxy answered 408.
 * - `server`: a 5xx response, with or without a Canaveral problem.
 * - `transport`: the connection failed after sending, or the response was cut or unreadable.
 * - `aborted`: the caller's signal aborted after a dispatch, including during a retry delay.
 * - `refused`: a same-ID retry was refused before the daemon looked up the receipt, for
 *   example 401 after the session expired. Re-authenticate, then call `retry`.
 */
export type UncertainReason = "timeout" | "server" | "transport" | "aborted" | "refused";

/** A replacement credential for a replay, after re-authenticating as the same account. */
export interface ReplayCredentials { token: string }
type Replay<T> = (signal?: AbortSignal, credentials?: ReplayCredentials) => Promise<ApiResponse<T>>;

/**
 * A mutation was sent and its outcome is unknown: it may have committed.
 * The prepared request stays private because it can contain a credential.
 */
export class UncertainMutationError<T = unknown> extends Error {
  readonly #replay?: Replay<T>;
  /**
   * Earliest time, in milliseconds since the epoch, at which the replay dispatches. It
   * honours the last Retry-After and the backoff, including after an abort during a delay.
   */
  readonly retryAt: number;

  constructor(
    readonly operationId: string,
    readonly reason: UncertainReason,
    /**
     * The most recent API problem received for this operation ID, such as a 408
     * `request_timeout`, a 503 `unavailable` or the refusal of a retry. A later abort or
     * transport failure keeps it.
     */
    readonly apiError?: ApiError,
    replay?: Replay<T>,
    options?: ErrorOptions & { retryAt?: number },
  ) {
    super("The Canaveral API mutation may have committed; its outcome is unknown.", options);
    this.name = "UncertainMutationError";
    this.#replay = replay;
    this.retryAt = options?.retryAt ?? 0;
  }

  /** The HTTP status of `apiError`, if one arrived. */
  get status(): number | undefined {
    return this.apiError?.status;
  }

  get canRetry() {
    return this.#replay !== undefined;
  }

  /**
   * Replay the exact prepared request with the original operation ID, generated IDs,
   * preconditions and body, no earlier than `retryAt`. A token client that signed in again
   * passes its new token; the receipt belongs to the account, not the session.
   */
  async retry(signal?: AbortSignal, credentials?: ReplayCredentials): Promise<ApiResponse<T>> {
    if (!this.#replay) throw new Error("This operation cannot be replayed.");
    return this.#replay(signal, credentials);
  }
}

export class CanaveralClient {
  private readonly base: URL;
  private readonly fetcher: typeof fetch;
  private readonly credentialMode: RequestCredentials;
  private readonly authorization?: string;
  private readonly socketFactory?: WatchFactory;
  private readonly mutationRetries: number;

  constructor(options: ClientOptions = {}) {
    const browserOrigin = globalThis.location?.origin;
    if (!options.baseUrl && !browserOrigin) throw new TypeError("An API base URL is required.");
    this.base = new URL(options.baseUrl ?? "/api/v1", browserOrigin);
    if (!["http:", "https:"].includes(this.base.protocol) ||
        this.base.username || this.base.password || this.base.search || this.base.hash) {
      throw new TypeError("Expected an HTTP(S) API base URL without credentials, query, or fragment.");
    }
    const credential = options.credentials ?? { kind: browserOrigin ? "cookie" : "anonymous" };
    this.credentialMode = credential.kind === "cookie" ? "same-origin" : "omit";
    if (credential.kind === "cookie" && browserOrigin !== this.base.origin) {
      throw new TypeError("Cookie authentication requires the current browser origin.");
    }
    if ("token" in credential) {
      this.authorization = `${credential.kind === "bearer" ? "Bearer" : "ProjectKey"} ${credential.token}`;
    }
    this.fetcher = options.fetch ?? globalThis.fetch.bind(globalThis);
    this.socketFactory = options.socket;
    this.mutationRetries = options.mutationRetries ?? 1;
    if (!Number.isSafeInteger(this.mutationRetries) || this.mutationRetries < 0) {
      throw new TypeError("Expected a non-negative number of mutation retries.");
    }
  }

  getInstallation = this.bind("getInstallation");
  getInstallationDiagnostics = this.bind("getInstallationDiagnostics");
  editInstallation = this.bind("editInstallation");
  getNodeDefaults = this.bind("getNodeDefaults");
  setNodeDefaults = this.bind("setNodeDefaults");
  explainPlacement = this.bind("explainPlacement");
  listNodes = this.bind("listNodes");
  getNode = this.bind("getNode");
  editNode = this.bind("editNode");
  removeNode = this.bind("removeNode");
  rotateNodeIdentity = this.bind("rotateNodeIdentity");
  listJoinTokens = this.bind("listJoinTokens");
  createJoinToken = this.bind("createJoinToken", "joinTokenId");
  revokeJoinToken = this.bind("revokeJoinToken");
  listOrganisations = this.bind("listOrganisations");
  getOrganisation = this.bind("getOrganisation");
  createOrganisation = this.bind("createOrganisation", "organisationId", "firstOwnerId");
  editOrganisation = this.bind("editOrganisation");
  listOrganisationMembers = this.bind("listOrganisationMembers");
  getOrganisationMember = this.bind("getOrganisationMember");
  createOrganisationMember = this.bind("createOrganisationMember", "organisationMemberId");
  editOrganisationMember = this.bind("editOrganisationMember");
  deleteOrganisationMember = this.bind("deleteOrganisationMember");
  listSetupAudit = this.bind("listSetupAudit");
  getSetupAudit = this.bind("getSetupAudit");
  issueSetupCredential = this.bind("issueSetupCredential", "setupId");
  issueFirstOwnerSetup = this.bind("issueFirstOwnerSetup", undefined, "id");
  listProjects = this.bind("listProjects");
  getProject = this.bind("getProject");
  createProject = this.bind("createProject", "projectId", "firstOwnerId");
  editProject = this.bind("editProject");
  deleteProject = this.bind("deleteProject");
  listGrantCandidates = this.bind("listGrantCandidates");
  listProjectMembers = this.bind("listProjectMembers");
  getProjectMember = this.bind("getProjectMember");
  createProjectMember = this.bind("createProjectMember", "projectMemberId");
  editProjectMember = this.bind("editProjectMember");
  deleteProjectMember = this.bind("deleteProjectMember");
  listProjectKeys = this.bind("listProjectKeys");
  getProjectKey = this.bind("getProjectKey");
  createProjectKey = this.bind("createProjectKey", "keyId");
  deleteProjectKey = this.bind("deleteProjectKey");
  getMe = this.bind("getMe");
  editMe = this.bind("editMe");
  redeemSetup = this.bind("redeemSetup");
  signIn = this.bind("signIn", "sessionId");
  signOut = this.bind("signOut");

  watchResources(options: WatchOptions): () => void {
    if (this.authorization && !this.socketFactory) {
      throw new TypeError("Token-authenticated watches require a socket factory that accepts headers.");
    }
    const url = this.url(routes.watchResources.path);
    url.protocol = url.protocol === "https:" ? "wss:" : "ws:";
    return startWatch(url, options, this.socketFactory, this.authorization);
  }

  private url(path: string) {
    const url = new URL(this.base);
    url.pathname = this.base.pathname.replace(/\/$/, "") + path;
    return url;
  }

  private bind<K extends HttpOperation, Id extends keyof Path<K> = never, Owner extends keyof Body<K> = never>(
    key: K, id?: Id, owner?: Owner,
  ) {
    type Options = RequestOptions<K, Id, Owner>;
    return (...args: object extends Options ? [options?: Options] : [options: Options]) => {
      const options = args[0] ?? {};
      const { method, path, query } = routes[key];
      const input: Record<string, unknown> = options;
      const url = this.url(path.replace(/\{(\w+)\}/g, (_, field: string) => {
        const value = input[field] ?? (field === id ? crypto.randomUUID() : null);
        // Dot segments must not escape the API route, even for an invalid caller-supplied ID.
        if (typeof value !== "string" || !/^[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}$/i.test(value)) {
          throw new TypeError(`Expected a UUID for ${field}.`);
        }
        return value;
      }));
      for (const field of query) {
        // Array parameters use OpenAPI's form style without explode: one comma-separated value.
        if (input[field] != null) url.searchParams.set(field, String(input[field]));
      }
      const body = input.body as Record<string, unknown> | undefined;
      const payload = owner && body && body[String(owner)] == null
        ? { ...body, [owner]: crypto.randomUUID() }
        : body;
      const operationId = method === "GET" ? undefined : String(input.operationId ?? crypto.randomUUID());
      const headers = new Headers({ Accept: "application/json, application/problem+json" });
      if (operationId) headers.set("Operation-Id", operationId);
      if (input.version != null) headers.set("If-Match", `"${input.version}"`);
      if (payload) headers.set("Content-Type", "application/json");
      if (this.authorization) headers.set("Authorization", this.authorization);
      return this.send<Output<K>>({
        url, operationId,
        // Authentication operations return or revoke a credential, so the daemon keeps no replayable receipt.
        replayable: !!operationId && !["signIn", "redeemSetup", "signOut"].includes(key),
        deadline: Date.now() + receiptWindow,
        init: { method, headers, body: JSON.stringify(payload), credentials: this.credentialMode, redirect: "error", cache: "no-store" },
      }, (options as Options).signal);
    };
  }

  /** Send a read. Reads carry no operation ID, so they never report an uncertain outcome. */
  private async read<T>(request: PreparedRequest, signal?: AbortSignal): Promise<ApiResponse<T>> {
    for (let attempt = 0; ; attempt++) {
      signal?.throwIfAborted();
      const answer = await this.exchange<T>(request, signal);
      switch (answer.kind) {
        case "success": return answer.value;
        case "aborted": throw answer.cause;
        case "refused": throw answer.error;
        case "unknown":
          if (answer.apiError?.code === "request_timeout" && answer.apiError.status === 408 && attempt === 0) {
            await waitForRetry(Math.max(answer.retryAfter, retryDelay(0)), signal);
            continue;
          }
          throw answer.apiError ?? (answer.cause instanceof TransportError ? answer.cause : new TransportError({ cause: answer.cause }));
      }
    }
  }

  /**
   * Send a prepared mutation from `progress`, the state an earlier call left it in. See the
   * mutation outcome invariant at the top of this file: every return path either resolves
   * from a 2xx, rejects with an `ApiError` that establishes the outcome, rejects with the
   * signal's reason while still "not-sent", or rejects with `UncertainMutationError`.
   */
  private async send<T>(request: PreparedRequest, signal?: AbortSignal, progress: Progress = notSent): Promise<ApiResponse<T>> {
    const { operationId, replayable, deadline } = request;
    if (!operationId) return this.read<T>(request, signal);
    // The only way out while the outcome is unknown. The replay resumes from the same state.
    const uncertain = (outcome: Unknown, { failures, retryAt }: Progress, cause: unknown = outcome.cause) => {
      const state: Progress = { outcome, failures, retryAt };
      const replay = replayable && Math.max(retryAt, Date.now()) < deadline
        ? (next?: AbortSignal, credentials?: ReplayCredentials) => this.send<T>(reauthenticate(request, credentials), next, state)
        : undefined;
      return new UncertainMutationError<T>(operationId, outcome.reason, outcome.apiError, replay, { cause, retryAt });
    };
    for (let automatic = replayable ? this.mutationRetries : 0; ; automatic--) {
      const earlier = progress.outcome;
      try {
        await waitForRetry(progress.retryAt - Date.now(), signal);
      } catch (reason) {
        // Nothing reached the daemon yet, so the abort is the whole outcome.
        if (earlier.state === "not-sent") throw reason;
        throw uncertain({ ...earlier, reason: "aborted", cause: reason }, progress);
      }
      if (earlier.state === "unknown" && Date.now() >= deadline) {
        throw uncertain(earlier, progress, new Error("The operation receipt window has ended."));
      }
      // From here the daemon may receive the request: the outcome is unknown until a response establishes it.
      const last = earlier.state === "unknown" ? earlier.apiError : undefined;
      const answer = await this.exchange<T>(request, signal);
      switch (answer.kind) {
        case "success":
          return answer.value;
        case "aborted":
          throw uncertain({ state: "unknown", reason: "aborted", apiError: last, cause: answer.cause }, progress);
        case "refused":
          // A definite answer to the only dispatch, or an answer recorded under this operation ID.
          if (earlier.state === "not-sent" || establishesOutcome(answer.error)) throw answer.error;
          throw uncertain({ state: "unknown", reason: "refused", apiError: answer.error, cause: answer.error },
            { ...progress, retryAt: Date.now() + answer.retryAfter });
        case "unknown": {
          const outcome: Unknown = { state: "unknown", reason: answer.reason, apiError: answer.apiError ?? last, cause: answer.cause };
          progress = {
            outcome,
            failures: progress.failures + 1,
            retryAt: Date.now() + Math.max(answer.retryAfter, retryDelay(progress.failures)),
          };
          if (automatic <= 0 || progress.retryAt >= deadline) throw uncertain(outcome, progress);
        }
      }
    }
  }

  /** Dispatch once and classify the answer without deciding what it means for the operation. */
  private async exchange<T>(request: PreparedRequest, signal?: AbortSignal): Promise<Exchange<T>> {
    let status: number | undefined;
    let retryAfter = 0;
    try {
      const response = await this.fetcher(new URL(request.url), { ...request.init, headers: new Headers(request.init.headers), signal });
      status = response.status;
      if (!response.ok) {
        retryAfter = retryAfterDelay(response.headers.get("retry-after"));
        if (response.headers.get("content-type")?.split(";")[0]?.trim() !== "application/problem+json") {
          throw new TransportError();
        }
        const problem: Schemas["Problem"] = await response.json();
        if (typeof problem?.code !== "string") throw new TransportError();
        const error = new ApiError(status, problem, response.headers.get("retry-after"));
        if (status === 408 || status >= 500) {
          return { kind: "unknown", reason: status === 408 ? "timeout" : "server", apiError: error, retryAfter, cause: error };
        }
        return { kind: "refused", error, apiError: error, retryAfter };
      }
      const data = (status === 204 ? undefined : await response.json()) as T;
      const etag = response.headers.get("etag")?.match(/^"([1-9][0-9]*)"$/);
      const version = etag ? Number(etag[1]) : undefined;
      return { kind: "success", value: { data, version: Number.isSafeInteger(version) ? version : undefined } };
    } catch (cause) {
      if (signal?.aborted) return { kind: "aborted", cause: signal.reason };
      const reason = status === 408 ? "timeout" : status !== undefined && status >= 500 ? "server" : "transport";
      return { kind: "unknown", reason, retryAfter, cause };
    }
  }
}

/** The outcome of a dispatched mutation that no response has established yet. */
interface Unknown {
  state: "unknown";
  reason: UncertainReason;
  /** The most recent API problem for this operation ID. */
  apiError?: ApiError;
  cause: unknown;
}

/** What a prepared mutation's dispatches have shown so far. "Established" ends the send. */
interface Progress {
  outcome: { state: "not-sent" } | Unknown;
  /** Uncertain responses so far, for capped exponential backoff. */
  failures: number;
  /** Absolute time before which the next dispatch must not start. */
  retryAt: number;
}

const notSent: Progress = { outcome: { state: "not-sent" }, failures: 0, retryAt: 0 };

type Exchange<T> =
  | { kind: "success"; value: ApiResponse<T> }
  | { kind: "refused"; error: ApiError; apiError: ApiError; retryAfter: number }
  | { kind: "unknown"; reason: "timeout" | "server" | "transport"; apiError?: ApiError; retryAfter: number; cause: unknown }
  | { kind: "aborted"; cause: unknown };

/** The same prepared request, with a new token of the original scheme. */
function reauthenticate(request: PreparedRequest, credentials?: ReplayCredentials): PreparedRequest {
  if (!credentials) return request;
  const headers = new Headers(request.init.headers);
  const scheme = headers.get("Authorization")?.split(" ")[0];
  if (!scheme) throw new TypeError("Only a token-authenticated mutation takes replacement credentials.");
  headers.set("Authorization", `${scheme} ${credentials.token}`);
  return { ...request, init: { ...request.init, headers } };
}

export interface CursorPage<T> { items: T[]; nextCursor: string | null }
export interface Page<T> extends CursorPage<T> { watchCursor: string | null }
type ReadPage<P> = (cursor?: string) => Promise<ApiResponse<P>>;

export async function* pages<P extends CursorPage<unknown>>(read: ReadPage<P>): AsyncGenerator<P> {
  let cursor: string | undefined;
  do {
    const { data } = await read(cursor);
    yield data;
    cursor = data.nextCursor ?? undefined;
  } while (cursor);
}

export async function* paginate<T>(read: ReadPage<CursorPage<T>>): AsyncGenerator<T> {
  for await (const page of pages(read)) yield* page.items;
}

/** Collect the current pages and keep the first page's checkpoint, including null. */
export async function collectPages<T>(read: ReadPage<CursorPage<T> & { watchCursor?: string | null }>): Promise<{ items: T[]; watchCursor: string | null }> {
  const items: T[] = [];
  let watchCursor: string | null | undefined;
  for await (const page of pages(read)) {
    if (watchCursor === undefined) watchCursor = page.watchCursor ?? null;
    for (const item of page.items) items.push(item);
  }
  return { items, watchCursor: watchCursor ?? null };
}
