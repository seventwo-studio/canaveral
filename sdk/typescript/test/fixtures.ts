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
export const controlSet = {
  current: { epoch: 1, term: 2, index: 10, leader: id(2), voterSets: [[id(2)]] },
  awaitingConfirmation: [
    { nodeId: id(14), lastConfirmed: null },
    { nodeId: id(15), lastConfirmed: { epoch: 1, term: 1, index: 1, leader: id(2), voterSets: [[id(2), id(16)]] } },
  ],
  pending: { operationId: id(17), kind: "add_learner", nodes: [id(18)],
    intentPosition: { term: 2, index: 11, leader: id(2) },
    expectedRevision: { term: 2, index: 10, leader: id(2) }, jointRevision: null },
} satisfies Schemas["ControlSetReport"];
export const amounts = { cpuMillicores: 0, memoryBytes: 0, diskBytes: 0, gpuMemoryBytes: 0 };
export const budgets = { permanent: amounts, ephemeral: amounts, headroom: amounts };
const unusedBucket = { configured: amounts, reserved: amounts, free: amounts };
export const nodeUsage = { ledgerRevision: 7, permanent: {
  configured: { ...amounts, cpuMillicores: 1000 }, reserved: { ...amounts, cpuMillicores: 300 },
  free: { ...amounts, cpuMillicores: 700 },
}, ephemeral: unusedBucket, headroom: amounts } satisfies Schemas["NodeUsage"];
export const joinMaterial = { installationId: installation.id, endpoints: ["127.0.0.1:3800"], authorities: [
  { certificate: "AQID", fingerprint: "a".repeat(64) },
] } satisfies Schemas["JoinMaterial"];
export const defaults = { version: 1, roles: { control: true, host: [] }, budgets } satisfies Schemas["NodeDefaults"];
export const joinToken = { ...meta(11), name: "Test seat", roles: null, usedBy: null, state: "available", expiresAt: now + 900 } satisfies Schemas["JoinToken"];
export const node = { ...meta(2), name: "Local node", inventory: {
  platform: "linux", architecture: "aarch64", logicalCpus: 8, memoryBytes: 1024 ** 3,
  reportedAt: now, osName: "Linux", osVersion: "1", disk: { totalBytes: 1024 ** 3, availableBytes: 512 ** 3 },
  virtualisation: { kvm: true, nested: false }, health: { healthy: true, reportedAt: now },
}, cluster: {
  state: "active", incarnation: 1, roles: defaults.roles, budgets, joinedAt: now, updatedAt: now,
  ledgerRevision: 1, overCommitted: false, placement: { fenced: false, draining: false },
  tenancy: { kind: "shared" }, reservationLimit: 1024, controlCa: null,
  identity: { certificateFingerprint: null, meshPublicKey: "", endpoints: [], revision: 0 },
} } satisfies Schemas["Node"];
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
