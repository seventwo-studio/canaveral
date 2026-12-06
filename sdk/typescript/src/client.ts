import { retryAfterDelay, retryDelay, waitForRetry } from "./backoff.js";
import { routes } from "./routes.js";
import type { components, operations } from "./schema.js";
import { startWatch } from "./watch.js";
import type { WatchFactory, WatchOptions } from "./watch.js";
import { discardedFields, inspectResponse } from "./validation.js";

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

export interface ApiResponse<T> {
  data: T;
  /** Indicates that this SDK discarded additive fields while validating the response. */
  hasUnknownFields?: true;
  /** Parsed strong ETag when present. Organisation versions are only available here. */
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
  constructor() {
    super("Could not read the Canaveral API response.");
    this.name = "TransportError";
  }
}

export class InvalidResponseError extends TransportError {
  constructor(readonly status: number) {
    super();
    this.name = "InvalidResponseError";
    this.message = "The Canaveral API response did not match the contract.";
  }
}

/** The request may have committed. The prepared request stays private because it can contain a credential. */
export class UncertainMutationError<T = unknown> extends TransportError {
  readonly #replay?: (signal?: AbortSignal) => Promise<ApiResponse<T>>;

  constructor(
    readonly operationId: string,
    readonly apiError?: ApiError,
    replay?: (signal?: AbortSignal) => Promise<ApiResponse<T>>,
    readonly validationError?: InvalidResponseError,
  ) {
    super();
    this.name = "UncertainMutationError";
    this.#replay = replay;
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
  getControlSet = this.bind("getControlSet");
  editInstallation = this.bind("editInstallation");
  listNodes = this.bind("listNodes");
  getNode = this.bind("getNode");
  getNodeUsage = this.bind("getNodeUsage");
  editNode = this.bind("editNode");
  removeNode = this.bind("removeNode");
  rotateNodeIdentity = this.bind("rotateNodeIdentity");
  getNodeDefaults = this.bind("getNodeDefaults");
  setNodeDefaults = this.bind("setNodeDefaults");
  listJoinTokens = this.bind("listJoinTokens");
  getJoinMaterial = this.bind("getJoinMaterial");
  createJoinToken = this.bind("createJoinToken", "joinTokenId");
  revokeJoinToken = this.bind("revokeJoinToken");
  explainPlacement = this.bind("explainPlacement");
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
        const value = input[field];
        if (value != null && (!Array.isArray(value) || value.length)) url.searchParams.set(field, String(value));
      }
      const body = input.body as Record<string, unknown> | undefined;
      const payload = owner && body && body[String(owner)] == null
        ? { ...body, [owner]: crypto.randomUUID() }
        : body;
      const operationId = method === "GET" ? undefined : String(input.operationId ?? crypto.randomUUID());
      const replayable = !!operationId && !["signIn", "redeemSetup", "signOut"].includes(key);
      const headers = new Headers({ Accept: "application/json, application/problem+json" });
      if (operationId) headers.set("Operation-Id", operationId);
      if (input.version != null) headers.set("If-Match", `"${input.version}"`);
      if (payload) headers.set("Content-Type", "application/json");
      if (this.authorization) headers.set("Authorization", this.authorization);
      return this.send<Output<K>>(key, url, {
        method, headers, body: JSON.stringify(payload),
        signal: (options as Options).signal, credentials: this.credentialMode, redirect: "error", cache: "no-store",
      }, operationId, replayable);
    };
  }

  private async send<T>(
    operation: HttpOperation, url: URL, init: RequestInit, operationId: string | undefined, replayable: boolean,
    deadline = Date.now() + 24 * 60 * 60 * 1000, priorFailures = 0,
  ): Promise<ApiResponse<T>> {
    const retries = replayable ? this.mutationRetries : 0;
    for (let attempt = 0; ; attempt++) {
      let retryAfter = 0;
      try {
        const response = await this.fetcher(new URL(url), { ...init, headers: new Headers(init.headers) });
        const { status } = response;
        if (status >= 500 || status === 408) retryAfter = retryAfterDelay(response.headers.get("retry-after"));
        let body: unknown;
        if (status !== 204) {
          const type = response.headers.get("content-type")?.split(";")[0]?.trim().toLowerCase();
          if (type !== (response.ok ? "application/json" : "application/problem+json")) throw new InvalidResponseError(status);
          try { body = await response.json(); } catch { throw new InvalidResponseError(status); }
        }
        const checked = inspectResponse(operation, status, body);
        if (!checked.valid) throw new InvalidResponseError(status);
        if (!response.ok) throw new ApiError(status, checked.value as Schemas["Problem"], response.headers.get("retry-after"));
        const data = checked.value as T;
        const etag = response.headers.get("etag")?.match(/^"([1-9][0-9]*)"$/);
        const version = etag ? Number(etag[1]) : undefined;
        return { data, version: Number.isSafeInteger(version) ? version : undefined,
          ...(discardedFields(body, data) ? { hasUnknownFields: true } : {}) };
      } catch (error) {
        if (init.signal?.aborted) throw init.signal.reason;
        if (error instanceof InvalidResponseError && (!operationId || (error.status >= 400 && error.status < 500 && error.status !== 408))) throw error;
        const timeout = error instanceof ApiError && error.status === 408 && error.code === "request_timeout";
        if (timeout && operationId && !replayable) throw error;
        if (error instanceof ApiError && !timeout && (!operationId || error.status < 500)) throw error;
        const delay = Math.max(retryAfter, retryDelay(priorFailures + attempt));
        const retryAt = Date.now() + delay;
        if (attempt < (timeout && !operationId ? 1 : retries) && retryAt < deadline) {
          await waitForRetry(delay, init.signal);
          if (Date.now() < deadline) continue;
        }
        if (operationId) {
          const replay = replayable && retryAt < deadline ? async (signal?: AbortSignal) => {
            if (Date.now() >= deadline) throw new Error("The operation receipt window has ended.");
            await waitForRetry(Math.max(0, retryAt - Date.now()), signal);
            if (Date.now() >= deadline) throw new Error("The operation receipt window has ended.");
            return this.send<T>(operation, url, { ...init, signal }, operationId, true, deadline, priorFailures + attempt + 1);
          } : undefined;
          throw new UncertainMutationError(operationId, error instanceof ApiError ? error : undefined, replay,
            error instanceof InvalidResponseError ? error : undefined);
        }
        if (error instanceof ApiError) throw error;
        throw new TransportError();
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
