import { randomUUID } from "node:crypto";
import { CanaveralClient, collectPages, generateCredential } from "@canaveral/sdk";
import { expect, test } from "@playwright/test";
import { withDaemon } from "./daemon";

test("TypeScript SDK HTTP methods against the real daemon", async () => {
  await withDaemon(async ({ origin, setup }) => {
    const baseUrl = origin + "/api/v1";
    const anonymous = new CanaveralClient({ baseUrl });
    const password = "Acceptance-" + randomUUID();
    const bootstrap = await anonymous.redeemSetup({ body: { token: setup, password, displayName: "Operator" } });
    async function signIn(accountId: string) {
      const { data } = await anonymous.signIn({ body: { accountId, password, delivery: "bearer" } });
      if (data.delivery !== "bearer") throw new Error("Expected a bearer session");
      return new CanaveralClient({ baseUrl, credentials: { kind: "bearer", token: data.token } });
    }
    const operator = await signIn(bootstrap.data.id);
    const install = (await operator.getInstallation()).data;
    expect((await operator.editInstallation({ version: install.version, body: { name: "Test installation" } })).data.name)
      .toBe("Test installation");
    const diagnostic = (await operator.getInstallationDiagnostics()).data;
    const nodeId = diagnostic.nodeId;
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

    const expiresAt = Math.floor(Date.now() / 1000) + 3600;
    const first = { id: randomUUID(), token: generateCredential("setup"), expiresAt };
    const created = await operator.createOrganisation({ body: { name: "SDK organisation", setup: first } });
    const org = { organisationId: created.data.id };
    expect(created.data.ownerSetup).toBe("pending");
    const replacement = { token: generateCredential("setup"), expiresAt };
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

    const initial = { id: randomUUID(), token: generateCredential("setup"), expiresAt };
    const seat = (await operator.createOrganisationMember({ ...org, body: { role: "member", setup: initial } })).data;
    const member = { ...org, organisationMemberId: seat.id };
    const invite = { token: generateCredential("setup"), expiresAt };
    const setupId = randomUUID();
    await operator.issueSetupCredential({ ...org, setupId, body: { ...invite, memberId: seat.id } });
    expect((await operator.listSetupAudit(org)).data.items.some(item => item.id === setupId)).toBe(true);
    expect((await operator.getSetupAudit({ ...org, setupId })).data.memberId).toBe(seat.id);
    const account = (await anonymous.redeemSetup({ body: { token: invite.token, password, displayName: "SDK member" } })).data;
    const user = await signIn(account.id);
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
  });
});
