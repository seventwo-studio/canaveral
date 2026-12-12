import { readFileSync } from "node:fs";
import { describe, expect, it } from "vitest";
import { ApiError, CanaveralClient, composeJoinString, InvalidResponseError, collectPages, generateCredential, paginate, setupAccountId, UncertainMutationError } from "../src/index.js";
import type { JoinMaterial, Operation } from "../src/index.js";
import { operationIds, unwrappedOperationIds, validatedFetch } from "./contract.js";
import type { FakeReply } from "./contract.js";
import { account, amounts, controlSet, joinMaterial, nodeUsage, audit, budgets, candidate, diagnostics, grant, id, identity, installation, issue, joinToken, key, listedOrganisation, me, node, nodeDefaults, now, organisation, orgMember, page, placement, project, roles, scope, session } from "./fixtures.js";

const baseUrl = "http://127.0.0.1/api/v1";
const org = { organisationId: organisation.id };
const version = { version: 1 };
const name = { body: { name: "Example" } };
const member = { ...org, organisationMemberId: orgMember.id };
const projectMember = { ...scope, projectMemberId: grant.id };
const projectKey = { ...scope, keyId: key.id };
const setupAudit = { ...org, setupId: audit.id };
const setup = { id: audit.id, token: generateCredential("setup"), ttlSeconds: 60 };
const ok = (data: unknown): FakeReply => ({ status: 200, data });
const created = (data: unknown): FakeReply => ({ status: 201, data });
const empty: FakeReply = { status: 204 };

// The HTTP operations the client wraps as methods.
type Wrapped = Exclude<Extract<keyof CanaveralClient, Operation>, "watchResources">;

const cases = {
  getInstallation: [c => c.getInstallation(), ok(installation)],
  getInstallationDiagnostics: [c => c.getInstallationDiagnostics(), ok(diagnostics)],
  getControlSet: [c => c.getControlSet(), ok(controlSet)],
  editInstallation: [c => c.editInstallation({ ...version, ...name }), ok(installation)],
  getNodeDefaults: [c => c.getNodeDefaults(), { ...ok(nodeDefaults), headers: { ETag: '"1"' } }],
  setNodeDefaults: [c => c.setNodeDefaults({ ...version, body: { roles, budgets } }), ok(nodeDefaults)],
  explainPlacement: [c => c.explainPlacement({
    architecture: "aarch64", role: "vm", bucket: "permanent", cpuMillicores: 500, memoryBytes: 1024 ** 3,
    diskBytes: 1024 ** 3, gpuMemoryBytes: 0, preemptible: true, excludedNodes: [id(98), id(99)],
  }), ok(placement)],
  listNodes: [c => c.listNodes({ limit: 5, cursor: "previous" }), ok(page([node]))],
  getNode: [c => c.getNode({ nodeId: node.id }), ok(node)],
  editNode: [c => c.editNode({ nodeId: node.id, ...version, body: { name: "Example", roles, budgets } }), ok(node)],
  removeNode: [c => c.removeNode({ nodeId: node.id, ...version, force: true }), empty],
  rotateNodeIdentity: [c => c.rotateNodeIdentity({ nodeId: node.id, ...version, body: identity }), ok(node)],
  listJoinTokens: [c => c.listJoinTokens({ limit: 5 }), ok({ items: [joinToken], nextCursor: null, watchCursor: null })],
  createJoinToken: [c => c.createJoinToken({ body: {
    token: generateCredential("join"), ttlSeconds: 900, name: joinToken.name, roles,
  } }), created(joinToken)],
  revokeJoinToken: [c => c.revokeJoinToken({ joinTokenId: joinToken.id, ...version }), empty],
  getNodeUsage: [c => c.getNodeUsage({ nodeId: node.id }), ok(nodeUsage)],
  getJoinMaterial: [c => c.getJoinMaterial(), ok(joinMaterial)],
  listOrganisations: [c => c.listOrganisations(), ok(page([listedOrganisation]))],
  getOrganisation: [c => c.getOrganisation(org), { ...ok(organisation), headers: { ETag: '"17"' } }],
  createOrganisation: [c => c.createOrganisation({ ...name }), created(organisation)],
  editOrganisation: [c => c.editOrganisation({ ...org, ...version, body: { state: "disabled" } }), ok(organisation)],
  listOrganisationMembers: [c => c.listOrganisationMembers(org), ok(page([orgMember]))],
  getOrganisationMember: [c => c.getOrganisationMember(member), ok(orgMember)],
  createOrganisationMember: [c => c.createOrganisationMember({ ...org, body: { role: "member", setup } }), created(orgMember)],
  editOrganisationMember: [c => c.editOrganisationMember({ ...member, ...version, body: { role: "owner" } }), ok(orgMember)],
  deleteOrganisationMember: [c => c.deleteOrganisationMember({ ...member, ...version }), empty],
  listSetupAudit: [c => c.listSetupAudit(org), ok(page([audit]))],
  getSetupAudit: [c => c.getSetupAudit(setupAudit), ok(audit)],
  issueSetupCredential: [c => c.issueSetupCredential({ ...org, body: {
    memberId: orgMember.id, token: setup.token, ttlSeconds: setup.ttlSeconds,
  } }), empty],
  issueFirstOwnerSetup: [c => c.issueFirstOwnerSetup({ ...org, body: {
    token: setup.token, ttlSeconds: setup.ttlSeconds, note: "For the first owner",
  } }), empty],
  listProjects: [c => c.listProjects(org), ok(page([project]))],
  getProject: [c => c.getProject(scope), ok(project)],
  createProject: [c => c.createProject({ ...org, ...name }), created(project)],
  editProject: [c => c.editProject({ ...scope, ...version, ...name }), ok(project)],
  deleteProject: [c => c.deleteProject({ ...scope, ...version }), empty],
  listGrantCandidates: [c => c.listGrantCandidates({ ...scope, limit: 1, cursor: "previous" }), ok({ items: [candidate], nextCursor: null })],
  listProjectMembers: [c => c.listProjectMembers(scope), ok(page([grant]))],
  getProjectMember: [c => c.getProjectMember(projectMember), ok(grant)],
  createProjectMember: [c => c.createProjectMember({ ...scope, body: {
    organisationMemberId: orgMember.id, role: "owner",
  } }), created(grant)],
  editProjectMember: [c => c.editProjectMember({ ...projectMember, ...version, body: { role: "owner" } }), ok(grant)],
  deleteProjectMember: [c => c.deleteProjectMember({ ...projectMember, ...version }), empty],
  listProjectKeys: [c => c.listProjectKeys(scope), ok(page([key]))],
  getProjectKey: [c => c.getProjectKey(projectKey), ok(key)],
  createProjectKey: [c => c.createProjectKey({ ...scope, body: {
    name: "Key", actions: ["project:read"], token: generateCredential("projectKey"),
  } }), created(key)],
  deleteProjectKey: [c => c.deleteProjectKey({ ...projectKey, ...version }), empty],
  getMe: [c => c.getMe(), ok(me)],
  editMe: [c => c.editMe({ ...version, body: { displayName: "Casey" } }), ok(account)],
  redeemSetup: [c => c.redeemSetup({ body: { token: setup.token, displayName: "Casey", password: "example password" } }), created(account)],
  signIn: [c => c.signIn({ body: { accountId: account.id, password: "example password", delivery: "cookie" } }), {
    ...created({ session, delivery: "cookie" }), headers: { "Cache-Control": "no-store" },
  }],
  signOut: [c => c.signOut(), empty],
} satisfies Record<Wrapped, [(client: CanaveralClient) => Promise<{ data: unknown; version?: number }>, FakeReply]>;

describe("contract methods", () => {
  it("covers the hand-written methods for every OpenAPI HTTP operation it does not list as unwrapped", () => {
    const unwrapped = new Set(unwrappedOperationIds);
    expect(unwrappedOperationIds.every(id => operationIds.includes(id))).toBe(true);
    expect(Object.keys(cases).sort())
      .toEqual(operationIds.filter(id => id !== "watchResources" && !unwrapped.has(id)).sort());
    const client = new CanaveralClient({ baseUrl, fetch: () => Promise.reject(new Error("unused")) });
    for (const id of unwrapped) expect(id in client, id).toBe(false);
  });
  for (const [operation, [run, reply]] of Object.entries(cases)) {
    it(operation, async () => {
      const fixture = validatedFetch(call => {
        expect(call.operation).toBe(operation);
        return reply;
      });
      const result = await run(new CanaveralClient({ baseUrl, fetch: fixture.fetch }));
      fixture.assertValid();
      expect(result.data).toEqual(reply.data);
      if (operation === "getOrganisation") expect(result.version).toBe(17);
    });
  }
});

const { offer, encoded, invalidEndpoints } = JSON.parse(readFileSync(new URL("../../../api/fixtures/join-string-v1.json", import.meta.url), "utf8")) as {
  offer: JoinMaterial & { token: string }; encoded: string; invalidEndpoints: string[];
};

it("encodes the CLI cnv1 enrolment offer byte for byte", () => {
  const { token, ...material } = offer;
  expect(composeJoinString(material, token) === encoded).toBe(true);
  expect(() => composeJoinString({ ...material, endpoints: [] }, token)).toThrow(TypeError);
  expect(() => composeJoinString({ ...material, authorities: [] }, token)).toThrow(TypeError);
});

it("rejects invalid and non-canonical enrolment sockets", () => {
  const { token, ...material } = offer;
  expect(invalidEndpoints.length).toBeGreaterThan(0);
  for (const endpoint of [...invalidEndpoints, "127.0.0.1:021111", "[0:0:0:0:0:0:0:1]:21112", "[::A]:21112"]) {
    expect(() => composeJoinString({ ...material, endpoints: [endpoint] }, token)).toThrow(TypeError);
  }
  for (const endpoint of ["[::ffff:192.0.2.1]:21112", "[fe80::1%1]:21112"]) {
    expect(composeJoinString({ ...material, endpoints: [endpoint] }, token).startsWith("cnv1.")).toBe(true);
  }
});

it("validates response status and required fields while discarding additive properties", async () => {
  const clientFor = (data: unknown, status = 200) => new CanaveralClient({
    baseUrl, fetch: async () => Response.json(data, { status }),
  });
  await expect(clientFor({ ledgerRevision: 7, unknown: "discard" }).getNodeUsage({ nodeId: node.id }))
    .rejects.toBeInstanceOf(InvalidResponseError);
  const invalidAmounts = { ...nodeUsage, permanent: { ...nodeUsage.permanent, reserved: { ...amounts, cpuMillicores: -1 } } };
  await expect(clientFor(invalidAmounts).getNodeUsage({ nodeId: node.id })).rejects.toBeInstanceOf(InvalidResponseError);
  await expect(clientFor(nodeUsage, 201).getNodeUsage({ nodeId: node.id })).rejects.toBeInstanceOf(InvalidResponseError);
  const additive = { ...nodeUsage, unknown: "discard", permanent: { ...nodeUsage.permanent, future: [] } };
  await expect(clientFor(additive).getNodeUsage({ nodeId: node.id })).resolves.toMatchObject({ data: nodeUsage });
  const projected = await clientFor(additive).getNodeUsage({ nodeId: node.id });
  expect(projected.data).toEqual(nodeUsage);
  expect(projected.hasUnknownFields).toBe(true);
  expect((await clientFor(nodeUsage).getNodeUsage({ nodeId: node.id })).hasUnknownFields).toBeUndefined();
});

it("rejects empty voter sets and empty constituent committees", async () => {
  for (const voterSets of [[], [[]], [[node.id], []]]) {
    const client = new CanaveralClient({ baseUrl, fetch: async () => Response.json({
      ...controlSet, current: { ...controlSet.current, voterSets },
    }) });
    await expect(client.getControlSet()).rejects.toBeInstanceOf(InvalidResponseError);
  }
});

it("rejects malformed problems and exposes only validated problem fields", async () => {
  const clientFor = (body: unknown) => new CanaveralClient({ baseUrl, fetch: async () => Response.json(body, {
    status: 404, headers: { "Content-Type": "application/problem+json" },
  }) });
  const problem = { type: "urn:canaveral:problem:not_found", status: 404, title: "Not found", code: "not_found" };
  for (const malformed of [{ code: "not_found" }, { ...problem, status: 403 }, { ...problem, code: "forbidden" }, { ...problem, field: [] }]) {
    await expect(clientFor(malformed).getNodeUsage({ nodeId: node.id })).rejects.toBeInstanceOf(InvalidResponseError);
  }
  const result = await clientFor({ ...problem, sensitive: "drop" }).getNodeUsage({ nodeId: node.id }).catch(error => error);
  expect(result).toBeInstanceOf(ApiError);
  expect(result.problem).toEqual(problem);
});

it("preserves safe replay when a mutation returns malformed success data", async () => {
  const requests: { body: unknown; id: string | null; version: string | null }[] = [];
  const client = new CanaveralClient({ baseUrl, mutationRetries: 0, fetch: async (_, init) => {
    const headers = new Headers(init?.headers);
    requests.push({ body: init?.body, id: headers.get("Operation-Id"), version: headers.get("If-Match") });
    return Response.json(requests.length === 1 ? {} : node);
  } });
  const failure = await client.editNode({ nodeId: node.id, version: node.version, body: { name: node.name } }).catch(error => error);
  if (!(failure instanceof UncertainMutationError)) throw new Error("Expected an uncertain mutation");
  expect(failure.validationError).toBeInstanceOf(InvalidResponseError);
  await expect(failure.retry()).resolves.toMatchObject({ data: node });
  expect(requests[0]).toEqual(requests[1]);
});

it("omits an empty placement exclusion list", async () => {
  const fixture = validatedFetch(call => {
    expect(call.url.searchParams.has("excludedNodes")).toBe(false);
    return ok({ decision: { kind: "blocked", reason: "no_eligible_node" }, nodes: [] });
  });
  await new CanaveralClient({ baseUrl, fetch: fixture.fetch }).explainPlacement({
    ...amounts, cpuMillicores: 1, role: "vm", bucket: "permanent", architecture: "aarch64", excludedNodes: [],
  });
  fixture.assertValid();
});

it("replays the same join-token creation after a lost response and keeps structured cluster refusals", async () => {
  let attempts = 0;
  const fixture = validatedFetch(call => {
    if (call.operation === "createJoinToken") return { ...created(joinToken), drop: ++attempts === 1 };
    return issue(409, "last_control_node");
  });
  const client = new CanaveralClient({ baseUrl, fetch: fixture.fetch });
  const result = await client.createJoinToken({ body: { token: generateCredential("join") } });
  expect(result.data.id).toBe(joinToken.id);
  expect(fixture.calls[1]).toEqual(fixture.calls[0]);
  await expect(client.removeNode({ nodeId: node.id, version: node.version }))
    .rejects.toMatchObject({ status: 409, code: "last_control_node" });
  fixture.assertValid();
});

it("resends the same generated IDs, operation ID and body after a lost response", async () => {
  let committed = false;
  const fixture = validatedFetch(() => {
    const reply = { ...created(project), drop: !committed };
    committed = true;
    return reply;
  });
  const client = new CanaveralClient({ baseUrl, fetch: fixture.fetch });
  await client.createProject({ ...org, ...name });
  fixture.assertValid();
  expect(fixture.calls).toHaveLength(2);
  expect(fixture.calls[1]).toEqual(fixture.calls[0]);
});

it("replays a first-owner replacement and keeps its outcome unknown after a completed-setup conflict", async () => {
  const replacement = { ...setup, id: id(1234) };
  const fixture = validatedFetch(call => {
    expect(call.operation).toBe("issueFirstOwnerSetup");
    expect(call.params).toEqual(org);
    expect(call.body).toEqual(replacement);
    return { ...issue(409, "first_owner_setup_complete"), drop: fixture.calls.length === 1 };
  });
  const client = new CanaveralClient({ baseUrl, fetch: fixture.fetch });
  const error = await client.issueFirstOwnerSetup({ ...org, body: replacement }).catch((error: unknown) => error);
  // The lost reply may have committed this replacement, so the later conflict cannot settle it.
  expect(error).toBeInstanceOf(UncertainMutationError);
  expect(error).toMatchObject({ reason: "refused", status: 409, apiError: { code: "first_owner_setup_complete" }, canRetry: true });
  fixture.assertValid();
  expect(fixture.calls).toHaveLength(2);
  expect(fixture.calls[1]).toEqual(fixture.calls[0]);
});

it("honors caller-supplied IDs, preconditions, and typed conflicts", async () => {
  const operationId = id(1234);
  const fixture = validatedFetch(call => {
    expect(call.params).toMatchObject({ projectId: scope.projectId });
    expect(call.headers.get("Operation-Id")).toBe(operationId);
    expect(call.headers.get("If-Match")).toBe('"19"');
    return issue(412, "version_conflict");
  });
  const client = new CanaveralClient({ baseUrl, fetch: fixture.fetch });
  await expect(client.deleteProject({ ...scope, operationId, version: 19 }))
    .rejects.toMatchObject({ code: "version_conflict", status: 412 });
  fixture.assertValid();
  expect(fixture.calls).toHaveLength(1);
});

it("encodes placement arrays and booleans in OpenAPI form style", async () => {
  const fixture = validatedFetch(call => {
    expect(call.url.searchParams.get("excludedNodes")).toBe(`${id(98)},${id(99)}`);
    expect(call.url.searchParams.get("preemptible")).toBe("true");
    expect(call.url.searchParams.has("failover")).toBe(false);
    return ok(placement);
  });
  await cases.explainPlacement[0](new CanaveralClient({ baseUrl, fetch: fixture.fetch }));
  fixture.assertValid();
});

it("exposes the field pointer of an invalid node budget", async () => {
  const fixture = validatedFetch(() => ({ status: 422, data: {
    status: 422, code: "budget_cpu_exceeded", type: "urn:canaveral:problem:budget_cpu_exceeded",
    title: "Test response", field: "/budgets/permanent/cpuMillicores",
  } }));
  const client = new CanaveralClient({ baseUrl, fetch: fixture.fetch });
  await expect(client.editNode({ nodeId: node.id, ...version, body: { budgets } }))
    .rejects.toMatchObject({ status: 422, code: "budget_cpu_exceeded", problem: { field: "/budgets/permanent/cpuMillicores" } });
  fixture.assertValid();
});

it("generates join tokens in the documented format", () => {
  expect(/^cnv_join_[A-Za-z0-9_-]{42}[AEIMQUYcgkosw048]$/.test(generateCredential("join"))).toBe(true);
});

it("never retries sign-in, setup redemption or sign-out automatically", async () => {
  for (const operation of ["signIn", "redeemSetup", "signOut"] as const) {
    const [run, response] = cases[operation];
    const fixture = validatedFetch(() => ({ ...response, drop: true }));
    await expect(run(new CanaveralClient({ baseUrl, fetch: fixture.fetch })))
      .rejects.toMatchObject({ name: "UncertainMutationError" });
    fixture.assertValid();
    expect(fixture.calls).toHaveLength(1);
  }
});

it("supports acceptance with an existing session without sending account credentials", async () => {
  const fixture = validatedFetch(call => {
    expect(Object.keys(call.body as object)).toEqual(["token"]);
    return created(account);
  });
  const client = new CanaveralClient({ baseUrl, fetch: fixture.fetch });
  await client.redeemSetup({ body: { token: setup.token } });
  fixture.assertValid();
});

it("uses the chosen Node authentication scheme and never redirects credentialed requests", async () => {
  for (const [kind, scheme] of [["bearer", "Bearer"], ["projectKey", "ProjectKey"]] as const) {
    const fixture = validatedFetch(call => {
      expect(call.headers.get("Authorization")?.startsWith(scheme + " ")).toBe(true);
      return ok(project);
    });
    const fetcher: typeof fetch = (input, init) => {
      expect(init?.credentials).toBe("omit");
      expect(init?.redirect).toBe("error");
      return fixture.fetch(input, init);
    };
    await new CanaveralClient({ baseUrl, credentials: { kind, token: "fixture" }, fetch: fetcher }).getProject(scope);
    fixture.assertValid();
  }
});

it("iterates all pages and retains the first checkpoint", async () => {
  const next = { ...node, id: id(123) };
  const fixture = validatedFetch(call => ok(call.url.searchParams.get("cursor") === "next"
    ? page([next], "second")
    : page([node], "first", "next")));
  const client = new CanaveralClient({ baseUrl, fetch: fixture.fetch });
  const read = (cursor?: string) => client.listNodes({ cursor, limit: 1 });
  const items = [];
  for await (const item of paginate(read)) items.push(item);
  expect(items).toEqual([node, next]);
  expect(await collectPages(read)).toEqual({ items: [node, next], watchCursor: "first" });
  fixture.assertValid();
});

it("derives the setup login ID with RFC version 8 and generates canonical credentials", async () => {
  const token = generateCredential("setup");
  expect(/^cnv_setup_[A-Za-z0-9_-]{42}[AEIMQUYcgkosw048]$/.test(token)).toBe(true);
  expect(await setupAccountId("fixture")).toBe("15b00dc1-7670-8b99-a411-ecef829ba8b5");
});

it("replays the original mutation and surfaces conflicting reuse of the operation ID", async () => {
  const operationId = id(111);
  const receipts = new Map<string, string>();
  let applied = 0;
  const fixture = validatedFetch(call => {
    const id = call.headers.get("Operation-Id")!;
    const body = JSON.stringify(call.body);
    const original = receipts.get(id);
    if (original !== undefined && original !== body) return issue(409, "operation_conflict");
    if (original === undefined) {
      receipts.set(id, body);
      applied++;
    }
    return created(project);
  });
  const client = new CanaveralClient({ baseUrl, fetch: fixture.fetch });
  const request = { ...scope, operationId, body: { name: project.name, firstOwnerId: grant.id } };
  expect((await client.createProject(request)).data).toEqual(project);
  expect((await client.createProject(request)).data).toEqual(project);
  await expect(client.createProject({ ...request, body: { ...request.body, name: "Changed name" } }))
    .rejects.toMatchObject({ status: 409, code: "operation_conflict" });
  expect(applied).toBe(1);
  fixture.assertValid();
});
