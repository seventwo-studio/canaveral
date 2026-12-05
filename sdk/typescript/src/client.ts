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
  /** Number of immediate retries after an uncertain replayable mutation. Defaults to one. */
  mutationRetries?: number;
}

export interface ApiResponse<T> {
  data: T;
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

/** The request may have committed. For replayable calls keep the exact intent and IDs. */
export class UncertainMutationError extends TransportError {
  constructor(readonly operationId: string, readonly apiError?: ApiError) {
    super();
    this.name = "UncertainMutationError";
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
  editInstallation = this.bind("editInstallation");
  listNodes = this.bind("listNodes");
  getNode = this.bind("getNode");
  editNode = this.bind("editNode");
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
  listProjects = this.bind("listProjects");
  getProject = this.bind("getProject");
  createProject = this.bind("createProject", "projectId", "firstOwnerId");
  editProject = this.bind("editProject");
  deleteProject = this.bind("deleteProject");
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
      const { method, path } = routes[key];
      const input: Record<string, unknown> = options;
      const url = this.url(path.replace(/\{(\w+)\}/g, (_, field: string) => {
        const value = input[field] ?? (field === id ? crypto.randomUUID() : null);
        // Dot segments must not escape the API route, even for an invalid caller-supplied ID.
        if (typeof value !== "string" || !/^[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}$/i.test(value)) {
          throw new TypeError(`Expected a UUID for ${field}.`);
        }
        return value;
      }));
      for (const field of ["cursor", "limit"] as const) {
        if (input[field] != null) url.searchParams.set(field, String(input[field]));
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
      return this.send<Output<K>>(url, {
        method, headers, body: JSON.stringify(payload),
        signal: (options as Options).signal, credentials: this.credentialMode, redirect: "error", cache: "no-store",
      }, operationId, replayable);
    };
  }

  private async send<T>(url: URL, init: RequestInit, operationId: string | undefined, replayable: boolean): Promise<ApiResponse<T>> {
    const retries = replayable ? this.mutationRetries : 0;
    for (let attempt = 0; ; attempt++) {
      try {
        const response = await this.fetcher(url, init);
        if (!response.ok) {
          if (response.headers.get("content-type")?.split(";")[0]?.trim() !== "application/problem+json") {
            throw new TransportError();
          }
          const problem: Schemas["Problem"] = await response.json();
          if (typeof problem?.code !== "string") throw new TransportError();
          throw new ApiError(response.status, problem, response.headers.get("retry-after"));
        }
        const data = (response.status === 204 ? undefined : await response.json()) as T;
        const etag = response.headers.get("etag")?.match(/^"([1-9][0-9]*)"$/);
        const version = etag ? Number(etag[1]) : undefined;
        return { data, version: Number.isSafeInteger(version) ? version : undefined };
      } catch (error) {
        if (init.signal?.aborted) throw init.signal.reason;
        if (error instanceof ApiError && (!operationId || error.status < 500)) throw error;
        if (attempt < retries) continue;
        if (operationId) throw new UncertainMutationError(operationId, error instanceof ApiError ? error : undefined);
        throw new TransportError();
      }
    }
  }
}

export interface Page<T> { items: T[]; nextCursor: string | null; watchCursor: string | null }
type ReadPage<T> = (cursor?: string) => Promise<ApiResponse<Page<T>>>;

export async function* pages<T>(read: ReadPage<T>): AsyncGenerator<Page<T>> {
  let cursor: string | undefined;
  do {
    const { data } = await read(cursor);
    yield data;
    cursor = data.nextCursor ?? undefined;
  } while (cursor);
}

export async function* paginate<T>(read: ReadPage<T>): AsyncGenerator<T> {
  for await (const page of pages(read)) yield* page.items;
}

/** Collect the current pages and keep the first page's checkpoint, including null. */
export async function collectPages<T>(read: ReadPage<T>): Promise<{ items: T[]; watchCursor: string | null }> {
  const items: T[] = [];
  let watchCursor: string | null | undefined;
  for await (const page of pages(read)) {
    if (watchCursor === undefined) watchCursor = page.watchCursor;
    for (const item of page.items) items.push(item);
  }
  return { items, watchCursor: watchCursor ?? null };
}
