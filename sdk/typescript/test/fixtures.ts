import type { Schemas } from "../src/index.js";
import type { FakeReply } from "./contract.js";

export const id = (i: number) => `00000000-0000-4000-8000-${String(i).padStart(12, "0")}`;
export const now = 1760000000;
const meta = (i: number) => ({ id: id(i), createdAt: now, version: 1 });
export const installation = { ...meta(1), name: "Canaveral One" } satisfies Schemas["Installation"];
export const diagnostics = {
  nodeId: id(2), daemonVersion: "1.0.0-test", uptimeSeconds: 42, roles: ["control", "host"],
  store: { schemaVersion: 1, sizeBytes: 4096, lastApplied: null },
} satisfies Schemas["InstallationDiagnostics"];
const amounts = (cpuMillicores: number) => ({ cpuMillicores, memoryBytes: 1024 ** 3, diskBytes: 1024 ** 3, gpuMemoryBytes: 0 });
export const roles = { control: true, host: ["vm", "container"] } satisfies Schemas["NodeRoles"];
export const budgets = {
  permanent: amounts(4000), ephemeral: amounts(2000), headroom: amounts(1000), failoverReserve: null,
} satisfies Schemas["NodeBudgets"];
export const identity = { meshPublicKey: "bWVzaCBwdWJsaWMga2V5", endpoints: ["192.0.2.10:51820"] } satisfies Schemas["NodeIdentityPatch"];
export const node = { ...meta(2), name: "Local node", cluster: {
  state: "active", incarnation: 1, roles, budgets,
  identity: { ...identity, certificateFingerprint: null, revision: 1 },
  controlCa: null, joinedAt: now, updatedAt: now, ledgerRevision: 1, overCommitted: false,
  placement: { fenced: false, draining: false }, tenancy: { kind: "shared" }, reservationLimit: 1024,
}, inventory: {
  platform: "linux", architecture: "aarch64", logicalCpus: 8, memoryBytes: 1024 ** 3,
  reportedAt: now, osName: "Linux", osVersion: "1", disk: { totalBytes: 1024 ** 3, availableBytes: 512 ** 3 },
  virtualisation: { kvm: true, nested: false }, health: { healthy: true, reportedAt: now },
} } satisfies Schemas["Node"];
export const nodeDefaults = { roles, budgets, version: 1 } satisfies Schemas["NodeDefaults"];
export const joinToken = {
  ...meta(11), name: "Rack two", roles, state: "available", usedBy: null, expiresAt: now + 900,
} satisfies Schemas["JoinToken"];
const placed = { node: { nodeId: id(2), incarnation: 1 }, decision: {
  kind: "place", node: { nodeId: id(2), incarnation: 1 }, expectedRevision: 1, resources: amounts(500), borrowed: amounts(0),
} } satisfies Schemas["PlacementExplanation"]["nodes"][number];
export const placement = { decision: placed.decision, nodes: [placed] } satisfies Schemas["PlacementExplanation"];
export const organisation = {
  id: id(3), createdAt: now, name: "Atlas", state: "active", memberCount: 1, projectCount: 1, ownerSetup: "complete",
} satisfies Schemas["Organisation"];
export const listedOrganisation = { ...organisation, version: 17 } satisfies Schemas["OrganisationListItem"];
export const account = { ...meta(4), displayName: "Casey", operator: true } satisfies Schemas["Account"];
export const orgMember = {
  ...meta(5), organisationId: organisation.id, accountId: account.id, role: "owner",
  displayName: account.displayName,
} satisfies Schemas["OrganisationMember"];
export const scope = { organisationId: organisation.id, projectId: id(6) };
export const candidate = { membershipId: id(451), displayName: "Riley" } satisfies Schemas["GrantCandidate"];
export const project = { ...meta(6), project: scope, name: "Orbital" } satisfies Schemas["Project"];
export const grant = { ...meta(7), project: scope, organisationMemberId: orgMember.id, role: "owner",
  displayName: account.displayName,
} satisfies Schemas["ProjectMember"];
export const key = { ...meta(8), project: scope, name: "Integration", actions: ["project:read"] } satisfies Schemas["ProjectKey"];
export const audit = {
  ...meta(9), organisationId: organisation.id, memberId: orgMember.id, createdBy: account.id,
  expiresAt: now + 60, redeemedAt: null, redeemedBy: null,
} satisfies Schemas["SetupAudit"];
export const session = { id: id(10), accountId: account.id, createdAt: now, expiresAt: now + 60 };
export const me = { account, memberships: [orgMember] };

export function page<T>(items: T[], watchCursor: string | null = "checkpoint", nextCursor: string | null = null) {
  return { items, watchCursor, nextCursor };
}

export function issue(status: number, code: Schemas["ErrorCode"]): FakeReply {
  return { status, data: { status, code, type: `urn:canaveral:problem:${code}`, title: "Test response" } };
}
