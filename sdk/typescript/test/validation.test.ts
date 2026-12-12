import { afterEach, expect, it, vi } from "vitest";
import { ApiError, CanaveralClient, InvalidResponseError, UncertainMutationError } from "../src/index.js";
import { inspectResponse, validateWatch } from "../src/validation.js";
import { budgets, controlSet, node, project, scope } from "./fixtures.js";

const baseUrl = "http://127.0.0.1/api/v1";
afterEach(() => { vi.useRealTimers(); vi.restoreAllMocks(); });

it("rejects every missing required project field after compacting property rules", () => {
  expect(inspectResponse("getProject", 200, project)).toEqual({ valid: true, value: project });
  for (const field of Object.keys(project)) {
    const incomplete = { ...project };
    delete incomplete[field as keyof typeof incomplete];
    expect(inspectResponse("getProject", 200, incomplete).valid, field).toBe(false);
  }
  expect(inspectResponse("getProject", 200, { ...project, future: true })).toEqual({ valid: true, value: project });
});

it("retains known failover reserve capacity while projecting future nested fields", async () => {
  const reserve = { ...budgets.ephemeral, cpuMillicores: 100 };
  const current = { ...node, cluster: { ...node.cluster, budgets: { ...budgets, failoverReserve: reserve } } };
  const read = (data: unknown) => new CanaveralClient({ baseUrl, fetch: async () => Response.json(data) }).getNode({ nodeId: node.id });
  const known = await read(current);
  expect(known.data).toEqual(current);
  expect(known.hasUnknownFields).toBeUndefined();
  const future = await read({ ...current, cluster: { ...current.cluster,
    budgets: { ...current.cluster.budgets, failoverReserve: { ...reserve, acceleratorUnits: 1 } },
  } });
  expect(future.data).toEqual(current);
  expect(future.hasUnknownFields).toBe(true);
  await expect(read({ ...current, cluster: { ...current.cluster,
    budgets: { ...current.cluster.budgets, failoverReserve: { ...reserve, cpuMillicores: -1 } },
  } })).rejects.toBeInstanceOf(InvalidResponseError);
});

it("validates all budget problem constraints and retains its JSON Pointer", () => {
  const problem = { type: "urn:canaveral:problem:budget_cpu_exceeded", title: "Budget exceeds inventory",
    code: "budget_cpu_exceeded", status: 422, field: "/budgets/permanent/cpuMillicores" };
  expect(inspectResponse("editNode", 422, { ...problem, future: true })).toEqual({ valid: true, value: problem });
  const { field: _, ...missingField } = problem;
  for (const malformed of [missingField, { ...problem, status: 403 }, { ...problem, field: [] }, { ...problem, code: "forbidden" }]) {
    expect(inspectResponse("editNode", 422, malformed).valid).toBe(false);
  }
});

it("keeps validation evidence and same-ID replay through a refusal and reauthentication", async () => {
  vi.useFakeTimers();
  vi.spyOn(Math, "random").mockReturnValue(0.5);
  const requests: { body: unknown; id: string | null; authorization: string | null }[] = [];
  const client = new CanaveralClient({ baseUrl, credentials: { kind: "bearer", token: "expired" }, fetch: async (_, init) => {
    const headers = new Headers(init?.headers);
    requests.push({ body: init?.body, id: headers.get("Operation-Id"), authorization: headers.get("Authorization") });
    if (requests.length === 1) return Response.json({});
    if (requests.length === 2) return Response.json({ status: 401, code: "unauthenticated", title: "Sign in",
      type: "urn:canaveral:problem:unauthenticated" }, { status: 401, headers: { "Content-Type": "application/problem+json" } });
    return Response.json(project);
  } });
  const result = client.editProject({ ...scope, version: 1, body: { name: project.name } }).catch((error: unknown) => error);
  await vi.advanceTimersByTimeAsync(250);
  const error = await result;
  expect(error).toBeInstanceOf(UncertainMutationError);
  if (!(error instanceof UncertainMutationError)) throw new Error("Expected uncertainty");
  expect(error.reason).toBe("refused");
  expect(error.apiError).toBeInstanceOf(ApiError);
  expect(error.validationError).toBeInstanceOf(InvalidResponseError);
  expect(error.validationError?.status).toBe(200);
  await expect(error.retry(undefined, { token: "renewed" })).resolves.toMatchObject({ data: project });
  expect(requests.map(({ body, id }) => ({ body, id }))).toEqual(Array(3).fill({ body: requests[0]!.body, id: requests[0]!.id }));
  expect(requests.map(request => request.authorization)).toEqual(["Bearer expired", "Bearer expired", "Bearer renewed"]);
});

it("accepts upserts for all project workload kinds and rejects mismatched resources", () => {
  const id = project.id;
  const resources = { cpuMillicores: 1, memoryBytes: 1, diskBytes: 1, gpuMemoryBytes: 1 };
  const meta = { id, project: scope, version: 1, generation: 1 };
  const permanent = { ...meta, state: "desired", managedBy: { kind: "direct" }, drift: null, observed: [], conditions: [] };
  const workload = (kind: string, config: unknown) => ({
    ...permanent, spec: { schemaVersion: 1, name: "work", workload: { kind, config } },
  });
  const fixtures = {
    ephemeral: { ...meta, createdAt: 1, state: "waiting", refusal: null, lease: null, spec: {
      kind: "linux_sandbox", image: "a", imageSource: "installation", architecture: "aarch64",
      workloadKind: "general", resources, durationSeconds: 1, access: [], priority: 1,
      preemptible: false, queueDeadline: 10,
    } },
    vm: workload("vm", { architecture: "aarch64", resources, boot: { platform: "linux", image: { id } }, volumes: [], secrets: [] }),
    service: workload("service", { architecture: "aarch64", replicas: 1, containers: [
      { name: "app", image: { id }, resources, ports: [], restartPolicy: "always", volumes: [], secrets: [] },
    ] }),
    route: workload("route", { listener: { kind: "https", hostname: "app.example" },
      backend: { kind: "service", serviceId: id, port: "http" }, audience: "public" }),
    volume: { ...meta, spec: { sizeBytes: 4096, placement: { kind: "local", nodeId: id } },
      state: "desired", observed: null, conditions: [] },
  };
  for (const [kind, resource] of Object.entries(fixtures)) {
    const frame = { version: 1, type: "upsert", cursor: "next", subject: { kind, id, ...scope }, resourceVersion: 1, resource };
    expect(validateWatch(frame), kind).toEqual(frame);
    expect(validateWatch({ ...frame, resource: node }), kind).toBeUndefined();
  }
});

it("validates nullable control progress and the values in the missing signer map", () => {
  const valid = (age: unknown, signer: unknown) => inspectResponse("getControlSet", 200, {
    ...controlSet,
    progress: [{ nodeId: node.id, matched: null, applied: null, lastContactAgeMillis: age, promotionBlocker: null }],
    pending: { ...controlSet.pending, archiveFailure: {
      position: controlSet.pending.intentPosition, reason: "pending", missingSigners: { [node.id]: signer },
    } },
  }).valid;
  expect(valid(null, "unreachable")).toBe(true);
  expect(valid(0, "offline")).toBe(true);
  expect(valid(-1, "offline")).toBe(false);
  expect(valid("1", "offline")).toBe(false);
  expect(valid(null, 42)).toBe(false);
});
