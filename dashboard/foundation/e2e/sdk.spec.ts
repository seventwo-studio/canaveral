import { randomUUID } from "node:crypto";
import { ApiError, CanaveralClient, collectPages, composeJoinString, generateCredential } from "@canaveral/sdk";
import type { Schemas } from "@canaveral/sdk";
import { expect, test } from "@playwright/test";
import { withDaemon } from "./daemon";

test("TypeScript SDK HTTP methods against the real daemon", async () => {
  await withDaemon(async ({ origin, setup, enrolment, cli }) => {
    const baseUrl = origin + "/api/v1";
    const anonymous = new CanaveralClient({ baseUrl });
    const password = "Acceptance-" + randomUUID();
    const bootstrap = await anonymous.redeemSetup({ body: { token: setup, password, displayName: "Operator" } });
    async function signIn(accountId: string) {
      const { data } = await anonymous.signIn({ body: { accountId, password, delivery: "bearer" } });
      if (data.delivery !== "bearer") throw new Error("Expected a bearer session");
      return new CanaveralClient({ baseUrl, credentials: { kind: "bearer", token: data.token } });
    }
    const bearer = (await anonymous.signIn({ body: { accountId: bootstrap.data.id, password, delivery: "bearer" } })).data;
    if (bearer.delivery !== "bearer" || !enrolment) throw new Error("Missing SDK test enrolment session");
    const operator = new CanaveralClient({ baseUrl, credentials: { kind: "bearer", token: bearer.token } });
    const install = (await operator.getInstallation()).data;
    expect((await operator.editInstallation({ version: install.version, body: { name: "Test installation" } })).data.name)
      .toBe("Test installation");
    const diagnostic = (await operator.getInstallationDiagnostics()).data;
    const nodeId = diagnostic.nodeId;
    const controlSet = (await operator.getControlSet()).data;
    expect(controlSet.current.voterSets).toEqual([[nodeId]]);
    expect(controlSet.awaitingConfirmation).toEqual([]);
    expect(controlSet.pending).toBeNull();
    // The committed clock can advance the local applied index between reads.
    const report = await cli(bearer.token, ["node", "control-set"]) as Schemas["ControlSetReport"];
    expect(controlSet.progress).toHaveLength(1);
    const [localProgress] = controlSet.progress;
    if (!localProgress?.applied || localProgress.nodeId !== nodeId) throw new Error("Missing local progress");
    const index = report.progress[0]?.applied?.index;
    expect(index).toBeGreaterThanOrEqual(localProgress.applied.index);
    expect(report).toEqual({
      ...controlSet,
      progress: [{ ...localProgress, applied: { ...localProgress.applied, index } }],
    });
    await expect.poll(async () => (await operator.listNodes()).data.items.some(item => item.id === nodeId)).toBe(true);
    // Inventory reports can advance the version between the read and edit.
    await expect.poll(async () => {
      const node = (await operator.getNode({ nodeId })).data;
      try {
        return (await operator.editNode({ nodeId, version: node.version, body: { name: "Test node" } })).data.name;
      } catch (error) {
        if (error instanceof Error && "code" in error && error.code === "version_conflict") return null;
        throw error;
      }
    }).toBe("Test node");
    const local = (await operator.getNode({ nodeId })).data;
    await expect(operator.removeNode({ nodeId, version: local.version }))
      .rejects.toMatchObject({ status: 409, code: "last_control_node" });
    await expect(operator.rotateNodeIdentity({
      nodeId, version: local.version + 1000, body: { meshPublicKey: "unused", endpoints: [] },
    })).rejects.toMatchObject({ status: 412, code: "version_conflict" });
    const defaults = await operator.getNodeDefaults();
    expect((await operator.setNodeDefaults({ version: defaults.data.version, body: {
      roles: defaults.data.roles, budgets: defaults.data.budgets,
    } })).data.roles).toEqual(defaults.data.roles);
    const preview = (await operator.explainPlacement({
      architecture: local.inventory.architecture, role: "vm", bucket: "permanent",
      cpuMillicores: 1, memoryBytes: 0, diskBytes: 0, gpuMemoryBytes: 0, excludedNodes: [nodeId],
    })).data;
    expect(preview.decision).toMatchObject({ kind: "blocked" });
    const joinToken = (await operator.createJoinToken({ body: { token: generateCredential("join"), ttlSeconds: 900, name: "SDK token" } })).data;
    expect(joinToken.state).toBe("available");
    expect((await collectPages(cursor => operator.listJoinTokens({ cursor, limit: 1 }))).items.some(item => item.id === joinToken.id))
      .toBe(true);
    await operator.revokeJoinToken({ joinTokenId: joinToken.id, version: joinToken.version });

    const identityNode = (await operator.getNode({ nodeId })).data;
    const changedIdentity = (await operator.rotateNodeIdentity({ nodeId, version: identityNode.version,
      body: { meshPublicKey: "sdk-fixture-mesh", endpoints: [enrolment] } })).data;
    expect(changedIdentity.cluster.identity.endpoints).toEqual([enrolment]);
    const usage = (await operator.getNodeUsage({ nodeId })).data;
    expect(usage.ledgerRevision).toBe(changedIdentity.cluster.ledgerRevision);
    for (const bucket of ["permanent", "ephemeral"] as const) {
      expect(usage[bucket].configured).toEqual(changedIdentity.cluster.budgets[bucket]);
      expect(usage[bucket].free).toEqual(usage[bucket].configured);
      expect(Object.values(usage[bucket].reserved).every(amount => amount === 0)).toBe(true);
    }
    await expect(operator.removeNode({ nodeId, version: changedIdentity.version }))
      .rejects.toMatchObject({ status: 409, code: "last_control_node" });

    const nextDefaults = (await operator.getNodeDefaults()).data;
    const roles = { ...nextDefaults.roles, host: ["vm" as const] };
    const configured = (await operator.setNodeDefaults({ version: nextDefaults.version, body: { budgets: nextDefaults.budgets, roles } })).data;
    expect(configured.roles).toEqual(roles);
    const placement = { architecture: local.inventory.architecture, role: "vm" as const, bucket: "permanent" as const,
      cpuMillicores: 1, memoryBytes: 0, diskBytes: 0, gpuMemoryBytes: 0, excludedNodes: [nodeId] };
    const placementPreview = (await operator.explainPlacement(placement)).data;
    expect(placementPreview.nodes.find(item => item.node.nodeId === nodeId)?.decision)
      .toEqual({ kind: "blocked", reason: "node_excluded" });

    const tokenRequest = { operationId: randomUUID(), joinTokenId: randomUUID(), body: { token: generateCredential("join") } };
    const join = (await operator.createJoinToken(tokenRequest)).data;
    expect((await operator.createJoinToken(tokenRequest)).data).toEqual(join);
    expect((await operator.listJoinTokens()).data.items.some(item => item.id === join.id)).toBe(true);
    await operator.revokeJoinToken({ joinTokenId: join.id, version: join.version });
    expect((await operator.listJoinTokens()).data.items.find(item => item.id === join.id)?.state).toBe("revoked");

    // The Rust CLI exercises the same offer encoder used in the durable enrolment test.
    // Keep the offer in memory and assert only equality, never credential values.
    const material = (await operator.getJoinMaterial()).data;
    expect(material.installationId).toBe(install.id);
    expect(material.endpoints).toEqual([enrolment]);
    expect(material.authorities.length > 0).toBe(true);
    const offer = await cli(bearer.token, ["join-token", "create"]) as {
      joinString: string; joinToken: Schemas["JoinToken"];
    };
    const offerSecret = JSON.parse(Buffer.from(offer.joinString.slice("cnv1.".length), "base64url").toString("utf8")).token;
    expect(composeJoinString(material, offerSecret)
      === offer.joinString, "SDK offer must match the CLI bytes").toBe(true);

    const ttlSeconds = 3600;
    const first = { id: randomUUID(), token: generateCredential("setup"), ttlSeconds };
    const created = await operator.createOrganisation({ body: { name: "SDK organisation", setup: first } });
    const org = { organisationId: created.data.id };
    expect(created.data.ownerSetup).toBe("pending");
    const replacement = { token: generateCredential("setup"), ttlSeconds };
    await operator.issueFirstOwnerSetup({ ...org, body: replacement });
    await operator.redeemSetup({ body: { token: replacement.token } });
    const summary = await operator.getOrganisation(org);
    expect(summary.data.ownerSetup).toBe("complete");
    const disabled = await operator.editOrganisation({ ...org, version: summary.version!, body: { state: "disabled" } });
    expect(disabled.data.state).toBe("disabled");
    expect((await operator.editOrganisation({ ...org, version: disabled.version!, body: { state: "active" } })).data.state)
      .toBe("active");
    expect((await collectPages(cursor => operator.listOrganisations({ cursor, limit: 1 }))).items.some(item => item.id === org.organisationId))
      .toBe(true);

    const initial = { id: randomUUID(), token: generateCredential("setup"), ttlSeconds };
    const seat = (await operator.createOrganisationMember({ ...org, body: { role: "member", setup: initial } })).data;
    const member = { ...org, organisationMemberId: seat.id };
    const invite = { token: generateCredential("setup"), ttlSeconds };
    const setupId = randomUUID();
    await operator.issueSetupCredential({ ...org, setupId, body: { ...invite, memberId: seat.id } });
    expect((await operator.listSetupAudit(org)).data.items.some(item => item.id === setupId)).toBe(true);
    expect((await operator.getSetupAudit({ ...org, setupId })).data.memberId).toBe(seat.id);
    const account = (await anonymous.redeemSetup({ body: { token: invite.token, password, displayName: "SDK member" } })).data;
    const user = await signIn(account.id);
    for (const read of [
      () => user.listNodes(), () => user.getNode({ nodeId }), () => user.getNodeDefaults(),
      () => user.listJoinTokens(), () => user.explainPlacement(placement),
      () => user.getNodeUsage({ nodeId }), () => user.getJoinMaterial(),
      () => user.getControlSet(),
    ]) {
      try {
        await read();
        throw new Error("Tenant account was given operator data");
      } catch (error) {
        expect(error instanceof ApiError && [403, 404].includes(error.status)).toBe(true);
      }
    }
    expect((await user.getMe()).data.account.id).toBe(account.id);
    expect((await user.editMe({ version: account.version, body: { displayName: "Renamed member" } })).data.displayName)
      .toBe("Renamed member");
    const membership = (await operator.getOrganisationMember(member)).data;
    expect((await operator.editOrganisationMember({ ...member, version: membership.version, body: { role: "owner" } })).data.role)
      .toBe("owner");
    expect((await operator.listOrganisationMembers(org)).data.items.some(item => item.id === seat.id)).toBe(true);

    const project = (await operator.createProject({ ...org, body: { name: "SDK project" } })).data;
    const scope = { ...org, projectId: project.id };
    expect((await operator.listProjects(org)).data.items.some(item => item.id === project.id)).toBe(true);
    const projectVersion = (await operator.getProject(scope)).data.version;
    const renamed = (await operator.editProject({ ...scope, version: projectVersion, body: { name: "Renamed project" } })).data;
    expect(renamed.name).toBe("Renamed project");
    expect((await operator.listGrantCandidates(scope)).data.items.some(item => item.membershipId === seat.id)).toBe(true);
    const grant = (await operator.createProjectMember({ ...scope, body: { organisationMemberId: seat.id, role: "viewer" } })).data;
    const memberScope = { ...scope, projectMemberId: grant.id };
    expect((await operator.listProjectMembers(scope)).data.items.some(item => item.id === grant.id)).toBe(true);
    const versionedGrant = (await operator.getProjectMember(memberScope)).data;
    const changed = (await operator.editProjectMember({ ...memberScope, version: versionedGrant.version, body: { role: "member" } })).data;
    expect(changed.role).toBe("member");
    await operator.deleteProjectMember({ ...memberScope, version: changed.version });

    const token = generateCredential("projectKey");
    const key = (await operator.createProjectKey({ ...scope, body: { name: "SDK key", actions: ["project:read"], token } })).data;
    const keyScope = { ...scope, keyId: key.id };
    expect((await operator.listProjectKeys(scope)).data.items.some(item => item.id === key.id)).toBe(true);
    const versionedKey = (await operator.getProjectKey(keyScope)).data;
    const integration = new CanaveralClient({ baseUrl, credentials: { kind: "projectKey", token } });
    expect((await integration.getProject(scope)).data.id).toBe(project.id);
    await operator.deleteProjectKey({ ...keyScope, version: versionedKey.version });
    await expect(integration.getProject(scope)).rejects.toMatchObject({ status: 401 });
    await operator.deleteProject({ ...scope, version: (await operator.getProject(scope)).data.version });
    await operator.deleteOrganisationMember({ ...member, version: (await operator.getOrganisationMember(member)).data.version });
    await user.signOut();
    await expect(user.getMe()).rejects.toMatchObject({ status: 401 });
  }, "directory", { enrolment: true });
});
