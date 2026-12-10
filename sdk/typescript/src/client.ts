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
 * Why a dispatched mutation's outcome is unknown.
 * - `timeout`: the API or a proxy answered 408.
 * - `server`: a 5xx response, with or without a Canaveral problem.
 * - `transport`: the connection failed after sending, or the response was cut or unreadable.
 * - `aborted`: the caller's signal aborted after the request was sent.
 */
export type UncertainReason = "timeout" | "server" | "transport" | "aborted";

/**
 * A mutation was sent and its outcome is unknown: it may have committed.
 * The prepared request stays private because it can contain a credential.
 */
export class UncertainMutationError<T = unknown> extends Error {
  readonly #replay?: (signal?: AbortSignal) => Promise<ApiResponse<T>>;

  constructor(
    readonly operationId: string,
    readonly reason: UncertainReason,
    /** The API problem when the uncertain response carried one, such as a 408 `request_timeout`. */
    readonly apiError?: ApiError,
    replay?: (signal?: AbortSignal) => Promise<ApiResponse<T>>,
    options?: ErrorOptions,
  ) {
    super("The Canaveral API mutation may have committed; its outcome is unknown.", options);
    this.name = "UncertainMutationError";
    this.#replay = replay;
  }

  /** The HTTP status of the uncertain response, if one arrived. */
  get status(): number | undefined {
    return this.apiError?.status;
  }

  get canRetry() {
    return this.#replay !== undefined;
  }

  /** Replay the exact prepared request with the original IDs and precondition. */
  async retry(signal?: AbortSignal): Promise<ApiResponse<T>> {
    if (!this.#replay) throw new Error("This operation cannot be replayed.");
    return this.#replay(signal);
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

  /**
   * Send a prepared request. Every way a dispatched mutation's outcome can stay unknown
   * ends here as one `UncertainMutationError`; definite API refusals stay `ApiError`.
   */
  private async send<T>(
    request: PreparedRequest, signal?: AbortSignal, failures = 0, notBefore = 0, dispatched = false,
  ): Promise<ApiResponse<T>> {
    const { operationId, replayable, deadline } = request;
    const retries = replayable ? this.mutationRetries : 0;
    const ended = new Error("The operation receipt window has ended.");
    let wait = Math.max(0, notBefore - Date.now());
    for (let attempt = 0; ; attempt++) {
      let status: number | undefined;
      let retryAfter = 0;
      try {
        if (dispatched && Date.now() >= deadline) throw ended;
        if (wait > 0) await waitForRetry(wait, signal);
        signal?.throwIfAborted();
        if (dispatched && Date.now() >= deadline) throw ended;
        // From here the daemon may receive the request, so an abort no longer proves it did not commit.
        if (operationId) dispatched = true;
        const response = await this.fetcher(new URL(request.url), { ...request.init, headers: new Headers(request.init.headers), signal });
        status = response.status;
        if (!response.ok) {
          if (status >= 500 || status === 408) retryAfter = retryAfterDelay(response.headers.get("retry-after"));
          if (response.headers.get("content-type")?.split(";")[0]?.trim() !== "application/problem+json") {
            throw new TransportError();
          }
          const problem: Schemas["Problem"] = await response.json();
          if (typeof problem?.code !== "string") throw new TransportError();
          throw new ApiError(status, problem, response.headers.get("retry-after"));
        }
        const data = (status === 204 ? undefined : await response.json()) as T;
        const etag = response.headers.get("etag")?.match(/^"([1-9][0-9]*)"$/);
        const version = etag ? Number(etag[1]) : undefined;
        return { data, version: Number.isSafeInteger(version) ? version : undefined };
      } catch (error) {
        if (error === ended) throw error;
        const apiError = error instanceof ApiError ? error : undefined;
        if (!operationId) {
          if (signal?.aborted) throw signal.reason;
          if (apiError?.status === 408 && apiError.code === "request_timeout" && attempt === 0) {
            wait = Math.max(retryAfter, retryDelay(failures));
            continue;
          }
          throw apiError ?? (error instanceof TransportError ? error : new TransportError({ cause: error }));
        }
        if (signal?.aborted) {
          // Cancelled before any attempt was sent: nothing reached the daemon.
          if (!dispatched) throw signal.reason;
          const replay = replayable && Date.now() < deadline
            ? (next?: AbortSignal) => this.send<T>(request, next, failures + attempt, 0, true)
            : undefined;
          throw new UncertainMutationError<T>(operationId, "aborted", undefined, replay, { cause: signal.reason });
        }
        // The API answered with a definite refusal: the mutation did not commit.
        if (apiError && apiError.status < 500 && apiError.status !== 408) throw apiError;
        const reason: UncertainReason = status === 408 ? "timeout" : status !== undefined && status >= 500 ? "server" : "transport";
        const delay = Math.max(retryAfter, retryDelay(failures + attempt));
        const retryAt = Date.now() + delay;
        if (attempt < retries && retryAt < deadline) {
          wait = delay;
          continue;
        }
        const replay = replayable && retryAt < deadline
          ? (next?: AbortSignal) => this.send<T>(request, next, failures + attempt + 1, retryAt, true)
          : undefined;
        throw new UncertainMutationError<T>(operationId, reason, apiError, replay, { cause: error });
      }
    }
  }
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
