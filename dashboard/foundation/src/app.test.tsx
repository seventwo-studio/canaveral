import { webcrypto } from "node:crypto";
import { CanaveralClient, composeJoinString, generateCredential, setupAccountId } from "@canaveral/sdk";
import type { Schemas } from "@canaveral/sdk";
import { act, cleanup, configure, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { useContext } from "react";
import { validatedFetch } from "../../../sdk/typescript/test/contract";
import type { FakeReply, ValidatedRequest } from "../../../sdk/typescript/test/contract";
import { account, audit, candidate, controlSet, defaults, diagnostics, grant, id, installation, issue, joinMaterial, joinToken, key, listedOrganisation, me, node, nodeUsage, now, organisation, orgMember, page, project, scope, session } from "../../../sdk/typescript/test/fixtures";
import { sockets } from "../../../sdk/typescript/test/socket";
import { App } from "./app";
import { CredentialConfirmation, ShowCredential } from "./components/credential";

configure({ getElementError: message => new Error(message?.split("\nHere are")[0]) });
beforeEach(() => vi.stubGlobal("crypto", webcrypto));
afterEach(() => {
  cleanup();
  history.replaceState(null, "", "/");
  vi.unstubAllGlobals();
  vi.useRealTimers();
  vi.restoreAllMocks();
  sessionStorage.clear();
});

const ok = (data: unknown): FakeReply => ({ status: 200, data });
const created = (data: unknown): FakeReply => ({ status: 201, data });
const noContent = { status: 204 };

function baseline(call: ValidatedRequest): FakeReply {
  switch (call.operation) {
    case "getMe": return ok(me);
    case "getInstallation": return ok(installation);
    case "getInstallationDiagnostics": return ok(diagnostics);
    case "listNodes": return ok(page([node]));
    case "getNodeUsage": return ok(nodeUsage);
    case "listOrganisations": return ok(page([listedOrganisation], null));
    case "getOrganisation": return { ...ok(organisation), headers: { ETag: '"1"' } };
    case "listOrganisationMembers": return ok(page([orgMember]));
    case "listSetupAudit": return ok(page([]));
    case "listProjects": return ok(page([project]));
    case "getProject": return ok(project);
    case "listGrantCandidates": return ok({ items: [candidate], nextCursor: null });
    case "listProjectMembers": return ok(page([grant]));
    case "listProjectKeys": return ok(page([key]));
    default: throw new Error(`Unexpected fixture operation: ${call.operation}`);
  }
}

function workspace(handler: (call: ValidatedRequest) => FakeReply | Promise<FakeReply> = baseline,
  rawResponse?: (url: string, method: string | undefined) => Response | undefined) {
  const validated = validatedFetch(handler);
  const fake = sockets();
  const client = new CanaveralClient({
    fetch: async (url, init) => rawResponse?.(String(url), init?.method) ?? validated.fetch(url, init),
    socket: fake.factory,
  });
  const user = userEvent.setup();
  render(<App client={client} />);
  const button = (name: string) => screen.getByRole("button", { name });
  const dialogButton = (name: string) => within(screen.getByRole("dialog")).getByRole("button", { name });
  return { user, button, dialogButton, ...fake, validated };
}

it("redeems setup with a password, signs in with an account ID, and signs out", async () => {
  let authenticated = false;
  const { user, button, validated } = workspace(call => {
    switch (call.operation) {
      case "getMe": return authenticated ? ok(me) : issue(401, "unauthenticated");
      case "redeemSetup": return created(account);
      case "signIn":
        authenticated = true;
        return { ...created({ session: { ...session, expiresAt: Math.floor(Date.now() / 1000) + 360 }, delivery: "cookie" }),
          headers: { "Cache-Control": "no-store" } };
      case "signOut":
        authenticated = false;
        return noContent;
      default: return baseline(call);
    }
  });
  await user.click(await screen.findByRole("button", { name: "New account with a setup credential or invitation" }));
  await user.type(screen.getByLabelText("Setup credential"), generateCredential("setup"));
  await user.type(screen.getByLabelText("Display name"), account.displayName);
  await user.type(screen.getByLabelText("Password"), "test-only password");
  await user.click(button("Create account"));
  const idField = await screen.findByLabelText<HTMLInputElement>("Account ID");
  expect(idField.value).toBe(account.id);
  await user.click(button("Copy account ID"));
  expect(await navigator.clipboard.readText()).toBe(account.id);
  await user.clear(idField);
  await user.type(idField, "  " + account.id + "  ");
  await user.type(screen.getByLabelText("Password"), "test-only password");
  await user.click(button("Sign in"));
  await user.click(await screen.findByRole("button", { name: "Copy account ID" }));
  expect(await navigator.clipboard.readText()).toBe(account.id);
  await user.click(await screen.findByRole("button", { name: "Sign out" }));
  expect(await screen.findByRole("heading", { name: "Sign in" })).toBeTruthy();
  validated.assertValid();
});

it.each(["drop", "timeout"] as const)("recovers a lost setup response and checks authentication after a lost sign-out (%s)", async loss => {
  // Each mutation commits, then the reply is lost in transit or replaced by a 408.
  const lost = (reply: FakeReply): FakeReply => loss === "drop" ? { ...reply, drop: true } : issue(408, "request_timeout");
  const token = generateCredential("setup");
  let signedIn = false;
  let tries = 0;
  const recoveredId = await setupAccountId(token);
  const recovered = { ...account, id: recoveredId };
  const { user, button, validated } = workspace(call => {
    if (call.operation === "getMe") return signedIn
      ? ok({ account: recovered, memberships: [] }) : issue(401, "unauthenticated");
    if (call.operation === "redeemSetup") return lost(created(recovered));
    if (call.operation === "signIn") {
      tries++;
      signedIn = tries > 1;
      const reply = {
        ...created({ session: { ...session, accountId: recoveredId, expiresAt: Math.floor(Date.now() / 1000) + 360 }, delivery: "cookie" }),
        headers: { "Cache-Control": "no-store" },
      };
      return signedIn ? reply : lost(reply);
    }
    if (call.operation === "signOut") {
      signedIn = false;
      return lost(noContent);
    }
    return baseline(call);
  });
  await user.click(await screen.findByRole("button", { name: "New account with a setup credential or invitation" }));
  await user.type(screen.getByLabelText("Setup credential"), token);
  await user.type(screen.getByLabelText("Display name"), account.displayName);
  await user.type(screen.getByLabelText("Password"), "test-only password");
  await user.click(button("Create account"));
  expect(await screen.findByText(/Try signing in with the recovered account ID/)).toBeTruthy();
  expect(screen.getByLabelText<HTMLInputElement>("Account ID").value).toBe(recoveredId);
  await user.type(screen.getByLabelText("Password"), "test-only password");
  await user.click(button("Sign in"));
  expect(await screen.findByText(/Submit again to create a fresh session/)).toBeTruthy();
  await user.click(button("Sign in"));
  await user.click(await screen.findByRole("button", { name: "Sign out" }));
  expect(await screen.findByRole("heading", { name: "Sign in" })).toBeTruthy();
  // The dashboard re-reads the session before claiming sign-out.
  const signOut = validated.calls.findIndex(call => call.operation === "signOut");
  expect(validated.calls.slice(signOut + 1).some(call => call.operation === "getMe")).toBe(true);
  expect(validated.calls.filter(call => call.operation === "signOut")).toHaveLength(1);
  const attempts = validated.calls.filter(call => call.operation === "signIn");
  expect(attempts).toHaveLength(2);
  expect(attempts[0]!.headers.get("Operation-Id")).not.toBe(attempts[1]!.headers.get("Operation-Id"));
  validated.assertValid();
});

it.each(["none", "drop", "timeout"] as const)("shows a joined organisation after sign-in invitation acceptance (lost response: %s)", async loss => {
  const otherOrg = { ...organisation, id: id(22), name: "Voyager" };
  const membership = { ...orgMember, organisationId: otherOrg.id, id: id(23), role: "member" };
  let joined = false;
  const { user, button, dialogButton, validated } = workspace(call => {
    if (call.operation === "redeemSetup") {
      expect(Object.keys(call.body as object)).toEqual(["token"]);
      joined = true;
      if (loss === "timeout") return issue(408, "request_timeout");
      return { ...created(account), drop: loss === "drop" };
    }
    if (call.operation === "getMe" && joined) return ok({ ...me, memberships: [...me.memberships, membership] });
    if (call.operation === "getOrganisation" && call.params.organisationId === otherOrg.id) return ok(otherOrg);
    if (call.operation === "listProjects") return ok(page([]));
    return baseline(call);
  });
  await user.click(await screen.findByRole("button", { name: "Accept invitation" }));
  await user.type(screen.getByLabelText("Invitation credential"), generateCredential("setup"));
  await user.click(dialogButton("Accept invitation"));
  if (loss !== "none") {
    expect(await screen.findByText(/Check your memberships before submitting the invitation again/)).toBeTruthy();
    await user.click(dialogButton("Cancel"));
  }
  await user.click(await screen.findByRole("button", { name: "Open Voyager" }));
  expect(await screen.findByRole("heading", { name: "Voyager" })).toBeTruthy();
  expect(screen.getByText("Ask an owner for access to a project.")).toBeTruthy();
  expect(screen.getByText("Organisation owners manage membership, invitations and project creation.")).toBeTruthy();
  expect(button("Account")).toBeTruthy();
  expect(validated.calls.filter(call => call.operation === "redeemSetup")).toHaveLength(1);
  validated.assertValid();
});

it("returns to sign-in when the session reaches its expiry time", async () => {
  let signedIn = false;
  const { user, validated } = workspace(call => {
    if (call.operation === "getMe") return signedIn
      ? ok({ ...me, memberships: [] }) : issue(401, "unauthenticated");
    if (call.operation === "signIn") {
      signedIn = true;
      return { ...created({ session: { ...session, expiresAt: now + 1 }, delivery: "cookie" }),
        headers: { "Cache-Control": "no-store" } };
    }
    return baseline(call);
  });
  const idField = await screen.findByLabelText("Account ID");
  await user.type(idField, account.id);
  await user.type(screen.getByLabelText("Password"), "test-only password");
  vi.useFakeTimers();
  vi.setSystemTime(now * 1000);
  fireEvent.submit(idField.closest("form")!);
  await act(async () => { await vi.advanceTimersByTimeAsync(0); });
  expect(screen.getByRole("heading", { name: "Account" })).toBeTruthy();
  await act(async () => { await vi.advanceTimersByTimeAsync(1000); });
  expect(screen.getByText(/^Your session has ended/)).toBeTruthy();
  validated.assertValid();
});

it("loads inventory and operator metadata, retries the same create intent and handles a stale state", async () => {
  let attempts = 0;
  let listed = 0;
  const client = workspace(call => {
    if (call.operation === "getMe") return ok({ ...me, memberships: [] });
    if (call.operation === "listOrganisations") listed++;
    if (call.operation === "createOrganisation") {
      attempts++;
      expect(call.body).not.toHaveProperty("setup");
      return { ...created({ ...organisation, name: "New organisation" }), drop: attempts < 3 };
    }
    if (call.operation === "editOrganisation") {
      expect(call.headers.get("If-Match")).toBe('"17"');
      return issue(412, "version_conflict");
    }
    return baseline(call);
  });
  const { user, button, dialogButton, validated } = client;
  await user.click(await screen.findByRole("button", { name: "Installation" }));
  expect(await screen.findByText("Local node")).toBeTruthy();
  expect(screen.getByText("8 logical · aarch64")).toBeTruthy();
  expect(screen.getByText("Health report stale")).toBeTruthy();
  expect(screen.getByRole("heading", { name: "Atlas" })).toBeTruthy();
  await user.click(button("Create organisation"));
  await user.type(screen.getByLabelText("Organisation name"), "New organisation");
  await user.click(dialogButton("Create organisation"));
  await user.click(await screen.findByRole("button", { name: "Retry safely" }));
  await waitFor(() => expect(attempts).toBe(3));
  const retries = validated.calls.filter(call => call.operation === "createOrganisation");
  expect(retries[0]).toEqual(retries[1]);
  expect(retries[1]).toEqual(retries[2]);
  await user.click(button("Disable Atlas"));
  await user.click(dialogButton("Disable organisation"));
  expect(await screen.findByText(/This resource changed/)).toBeTruthy();
  const previous = listed;
  await user.click(dialogButton("Reload"));
  await waitFor(() => expect(listed).toBeGreaterThan(previous));
  expect(validated.calls.some(call => call.operation === "getOrganisation")).toBe(false);
  validated.assertValid();
});

it("issues a pending invitation, shows its credential once, and revokes the seat", async () => {
  let pendingMember: Schemas["OrganisationMember"] | undefined;
  let revoked = false;
  const { user, button, dialogButton, validated } = workspace(call => {
    if (call.operation === "listOrganisationMembers") return ok(page(pendingMember ? [orgMember, pendingMember] : [orgMember]));
    if (call.operation === "createOrganisationMember") {
      pendingMember = { ...orgMember, id: call.params.organisationMemberId!, accountId: null, role: "member", displayName: null };
      return created(pendingMember);
    }
    if (call.operation === "deleteOrganisationMember") {
      pendingMember = undefined;
      revoked = true;
      return noContent;
    }
    return baseline(call);
  });
  await user.click(await screen.findByRole("button", { name: "Organisation" }));
  expect(await screen.findByText("Last active owner")).toBeTruthy();
  await user.click(button("Create invitation"));
  await user.click(dialogButton("Create invitation"));
  expect(await screen.findByText(/^Copy this invitation credential/)).toBeTruthy();
  expect(screen.getAllByText(/^cnv_setup_/)).toHaveLength(1);
  await user.click(dialogButton("Copy credential"));
  expect(await navigator.clipboard.readText().then(value => value.startsWith("cnv_setup_"))).toBe(true);
  vi.spyOn(navigator.clipboard, "writeText").mockRejectedValueOnce(new Error("Clipboard permission denied"));
  await user.click(dialogButton("Copy credential"));
  expect(await screen.findByText("Clipboard unavailable. Select and copy the credential.")).toBeTruthy();
  expect(screen.getAllByText(/^cnv_setup_/)).toHaveLength(1);
  await user.click(dialogButton("I have copied it"));
  expect(screen.queryByText(/^cnv_setup_/)).toBeNull();
  await user.click(await screen.findByRole("button", { name: "Revoke invitation" }));
  await user.click(dialogButton("Revoke invitation"));
  await waitFor(() => expect(revoked).toBe(true));
  expect(await screen.findByText("Choose Create invitation to invite someone.")).toBeTruthy();
  validated.assertValid();
});

it("refreshes operator organisation details and explains when first-owner setup completes before replacement", async () => {
  history.replaceState(null, "", "/installation/organisations/" + organisation.id);
  let ownerSetup: Schemas["OwnerSetup"] = "pending";
  const { user, button, dialogButton, validated } = workspace(call => {
    if (call.operation === "listOrganisations") return ok(page([{ ...listedOrganisation, ownerSetup }]));
    if (call.operation === "issueFirstOwnerSetup") {
      expect(call.params).toEqual({ organisationId: organisation.id });
      ownerSetup = "complete";
      return issue(409, "first_owner_setup_complete");
    }
    return baseline(call);
  });
  expect(await screen.findByText("Awaiting first owner")).toBeTruthy();
  await user.click(button("Replace first-owner invitation"));
  const confirmation = screen.getByRole("dialog");
  expect(confirmation.querySelector('[data-slot="dialog-description"]')?.textContent)
    .toMatch(/previous invitation will stop working.*new invitation once/);
  expect(confirmation.querySelector('[data-slot="dialog-header"]')?.classList.contains("border-b-0")).toBe(true);
  expect(confirmation.querySelector('[data-slot="dialog-footer"]')?.classList.contains("border-t")).toBe(true);
  await user.click(dialogButton("Replace first-owner invitation"));
  expect(await screen.findByText("The first owner of Atlas has already accepted their invitation.")).toBeTruthy();
  await waitFor(() => expect(screen.queryByText("Awaiting first owner")).toBeNull());
  expect(screen.queryByRole("button", { name: "Replace first-owner invitation" })).toBeNull();
  expect(screen.queryByRole("dialog")).toBeNull();
  validated.assertValid();
});

it("disables and re-enables an organisation using the latest version", async () => {
  let summary: Schemas["OrganisationListItem"] = listedOrganisation;
  const { user, button, dialogButton, validated } = workspace(call => {
    if (call.operation === "listOrganisations") return ok(page([summary]));
    if (call.operation === "editOrganisation") {
      expect(call.headers.get("If-Match")).toBe(`"${summary.version}"`);
      const { state } = call.body as Schemas["OrganisationPatch"];
      if (!state) throw new Error("Expected an organisation state change.");
      summary = { ...summary, state, version: summary.version + 1 };
      return ok({ ...organisation, state });
    }
    return baseline(call);
  });
  await user.click(await screen.findByRole("button", { name: "Installation" }));
  await user.click(await screen.findByRole("button", { name: "Disable Atlas" }));
  await user.click(dialogButton("Disable organisation"));
  await user.click(await screen.findByRole("button", { name: "Re-enable Atlas" }));
  await user.click(dialogButton("Re-enable organisation"));
  await waitFor(() => expect(button("Disable Atlas")).toBeTruthy());
  expect(summary.state).toBe("active");
  validated.assertValid();
});

it("changes an organisation member's role and removes them", async () => {
  let member: Schemas["OrganisationMember"] | undefined = {
    ...orgMember, id: id(80), accountId: id(81), displayName: "Riley", role: "member",
  };
  const { user, dialogButton, validated } = workspace(call => {
    if (call.operation === "listOrganisationMembers") return ok(page(member ? [orgMember, member] : [orgMember]));
    if (call.operation === "editOrganisationMember") {
      expect(call.headers.get("If-Match")).toBe('"1"');
      expect(call.body).toEqual({ role: "owner" });
      member = { ...member!, role: "owner", version: 2 };
      return ok(member);
    }
    if (call.operation === "deleteOrganisationMember") {
      expect(call.headers.get("If-Match")).toBe('"2"');
      member = undefined;
      return noContent;
    }
    return baseline(call);
  });
  await user.click(await screen.findByRole("button", { name: "Organisation" }));
  const row = within((await screen.findByRole("heading", { name: "Riley" })).closest("li")!);
  await user.click(row.getByRole("button", { name: "Change role" }));
  await user.selectOptions(screen.getByLabelText("Role"), "owner");
  await user.click(dialogButton("Change role"));
  await waitFor(() => expect(row.getByText("Owner")).toBeTruthy());
  await user.click(row.getByRole("button", { name: "Remove member" }));
  await user.click(dialogButton("Remove member"));
  await waitFor(() => expect(screen.queryByRole("heading", { name: "Riley" })).toBeNull());
  validated.assertValid();
});

it.each(["list", "detail"])("deletes a project from its %s after a dependency conflict clears", async surface => {
  let exists = true;
  let blocked = true;
  const { user, dialogButton, validated } = workspace(call => {
    if (call.operation === "listProjects") return ok(page(exists ? [project] : []));
    if (call.operation === "deleteProject") {
      expect(call.params).toEqual({ organisationId: scope.organisationId, projectId: scope.projectId });
      expect(call.headers.get("If-Match")).toBe('"1"');
      if (blocked) return issue(409, "parent_not_empty");
      exists = false;
      return noContent;
    }
    return baseline(call);
  });
  await user.click(await screen.findByRole("button", { name: "Organisation" }));
  if (surface === "detail") await user.click(await screen.findByRole("button", { name: "Open Orbital" }));
  await user.click(await screen.findByRole("button", { name: "Delete project" }));
  await user.click(dialogButton("Delete project"));
  expect(await screen.findByText("Remove dependent grants or keys before trying again.")).toBeTruthy();
  blocked = false;
  await user.click(dialogButton("Delete project"));
  expect(await screen.findByText(/No projects yet/)).toBeTruthy();
  validated.assertValid();
});

it("shows grants, creates and revokes a one-time project key, and explains receipt quota", async () => {
  let hasKey = true;
  let quota = false;
  const { user, button, dialogButton, validated } = workspace(call => {
    if (call.operation === "listProjectKeys") return ok(page(hasKey ? [key] : []));
    if (call.operation === "createProjectKey") return quota ? issue(429, "receipt_quota_exceeded") : created(key);
    if (call.operation === "deleteProjectKey") { hasKey = false; quota = true; return noContent; }
    return baseline(call);
  });
  await user.click(await screen.findByRole("button", { name: "Organisation" }));
  await user.click(await screen.findByRole("button", { name: "Open Orbital" }));
  expect(await screen.findByText("Last project owner")).toBeTruthy();
  await user.click(button("Create key"));
  await user.type(screen.getByLabelText("Key name"), "Automation");
  await user.click(dialogButton("Create key"));
  expect(await screen.findByText(/^Copy this project key/)).toBeTruthy();
  expect(screen.getAllByText(/^cnv_key_/)).toHaveLength(1);
  await user.click(dialogButton("Copy credential"));
  expect(await navigator.clipboard.readText().then(value => value.startsWith("cnv_key_"))).toBe(true);
  await user.click(dialogButton("I have copied it"));
  expect(screen.queryByText(/^cnv_key_/)).toBeNull();
  await user.click(button("Revoke key"));
  await user.click(dialogButton("Revoke key"));
  expect(await screen.findByText("Choose Create key to connect an integration to this project.")).toBeTruthy();
  await user.click(button("Create key"));
  await user.type(screen.getByLabelText("Key name"), "Automation");
  await user.click(dialogButton("Create key"));
  expect(await screen.findByText(/reached its operation quota/)).toBeTruthy();
  validated.assertValid();
});

it("shows restricted project access and updates inventory from a watch frame", async () => {
  let nodeName = node.name;
  let authenticated = true;
  const { user, connections, validated } = workspace(call => {
    if (!authenticated && (call.operation === "getMe" || call.operation === "listNodes")) return issue(401, "unauthenticated");
    if (call.operation === "listProjectKeys" || call.operation === "listProjectMembers") return issue(403, "forbidden");
    if (call.operation === "listNodes") return ok(page([{ ...node, name: nodeName }]));
    return baseline(call);
  });
  await user.click(await screen.findByRole("button", { name: "Organisation" }));
  await user.click(await screen.findByRole("button", { name: "Open Orbital" }));
  expect(await screen.findByText("Project owners can view and manage grants and keys.")).toBeTruthy();
  await user.click(screen.getByRole("button", { name: "Installation" }));
  expect(await screen.findByText(node.name)).toBeTruthy();
  const socket = connections.at(-1)!.socket;
  socket.open();
  nodeName = "Renamed node";
  socket.message({
    version: 1, type: "upsert", cursor: "second", subject: { kind: "node", id: node.id },
    resourceVersion: 2, resource: { ...node, version: 2, name: nodeName },
  });
  expect(await screen.findByText(nodeName)).toBeTruthy();
  expect(screen.getByText("Live updates")).toBeTruthy();
  authenticated = false;
  socket.refuse(4401);
  expect(await screen.findByText(/Your session has ended/)).toBeTruthy();
  validated.assertValid();
});

it("issues a first-owner invitation when the operator chooses another owner", async () => {
  const { user, button, dialogButton, validated } = workspace(call => {
    if (call.operation !== "createOrganisation") return baseline(call);
    return created({ ...organisation, id: call.params.organisationId, name: "External tenant" });
  });
  await user.click(await screen.findByRole("button", { name: "Installation" }));
  await user.click(await screen.findByRole("button", { name: "Create organisation" }));
  await user.type(screen.getByLabelText("Organisation name"), "External tenant");
  await user.click(screen.getByLabelText("Make me the first owner"));
  await user.click(dialogButton("Create organisation"));
  expect(await screen.findByText(/^Copy this first-owner invitation/)).toBeTruthy();
  expect(screen.getAllByText(/^cnv_setup_/)).toHaveLength(1);
  await user.click(dialogButton("I have copied it"));
  expect(screen.queryByText(/^cnv_setup_/)).toBeNull();
  expect(button("Create organisation")).toBeTruthy();
  validated.assertValid();
});

it("searches across grant candidate pages, selects a display name, and changes the granted role", async () => {
  let added: Schemas["ProjectMember"] | undefined;
  const { user, button, dialogButton, validated } = workspace(call => {
    if (call.operation === "listProjectMembers") return ok(page(added ? [grant, added] : [grant]));
    if (call.operation === "listGrantCandidates") {
      expect(call.url.searchParams.get("organisationId")).toBe(scope.organisationId);
      return call.url.searchParams.has("cursor") ? ok({ items: [candidate], nextCursor: null })
        : ok({ items: [{ membershipId: id(450), displayName: "Sasha" }], nextCursor: "candidate-two" });
    }
    if (call.operation === "createProjectMember") {
      expect((call.body as Schemas["ProjectMemberPut"]).organisationMemberId).toBe(candidate.membershipId);
      added = { ...grant, id: call.params.projectMemberId!, organisationMemberId: id(451), role: "viewer" };
      return created(added);
    }
    if (call.operation === "editProjectMember" && added) {
      added = { ...added, version: 2, role: "member" };
      return ok(added);
    }
    return baseline(call);
  });
  await user.click(await screen.findByRole("button", { name: "Organisation" }));
  await user.click(await screen.findByRole("button", { name: "Open Orbital" }));
  await user.click(await screen.findByRole("button", { name: "Grant access" }));
  expect(await screen.findByRole("option", { name: "Riley" })).toBeTruthy();
  expect(screen.getByRole("option", { name: "Sasha" })).toBeTruthy();
  await user.type(screen.getByRole("searchbox", { name: "Search members" }), "Ril");
  expect(screen.queryByRole("option", { name: "Sasha" })).toBeNull();
  expect(screen.queryByRole("option", { name: candidate.membershipId })).toBeNull();
  await user.tab();
  expect(document.activeElement).toBe(screen.getByRole("combobox", { name: "Member" }));
  await user.selectOptions(screen.getByRole("combobox", { name: "Member" }), candidate.membershipId);
  await user.click(dialogButton("Grant access"));
  expect(await screen.findByText("Viewer")).toBeTruthy();
  await user.click(button("Change role"));
  await user.selectOptions(screen.getByLabelText("Project role"), "member");
  await user.click(dialogButton("Change role"));
  expect(await screen.findByText("Member")).toBeTruthy();
  validated.assertValid();
});

it("keeps a displayed project key after the watch is revoked and the project view loses access", async () => {
  let access = true;
  const { user, button, dialogButton, connections, validated } = workspace(call => {
    if (call.operation === "createProjectKey") return created(key);
    if (!access && call.operation === "listProjects") return issue(403, "forbidden");
    return baseline(call);
  });
  await user.click(await screen.findByRole("button", { name: "Organisation" }));
  await user.click(await screen.findByRole("button", { name: "Open Orbital" }));
  await user.click(await screen.findByRole("button", { name: "Create key" }));
  await user.type(screen.getByLabelText("Key name"), "Automation");
  await user.click(dialogButton("Create key"));
  expect(await screen.findByText(/^Copy this project key/)).toBeTruthy();
  await user.keyboard("{Escape}");
  fireEvent.pointerDown(document.body);
  expect(screen.getAllByText(/^cnv_key_/)).toHaveLength(1);
  access = false;
  act(() => connections.at(-1)!.socket.refuse(4403));
  expect(await screen.findByText(/This page is unavailable or you no longer have access/)).toBeTruthy();
  expect(screen.getAllByText(/^cnv_key_/)).toHaveLength(1);
  expect(screen.queryByRole("button", { name: "Close" })).toBeNull();
  await user.click(dialogButton("I have copied it"));
  expect(screen.queryByText(/^cnv_key_/)).toBeNull();
  expect(button("Account")).toBeTruthy();
  validated.assertValid();
});

it("reauthorizes the account watch with exponentially increasing backoff after grant changes", async () => {
  const { connections, validated } = workspace();
  expect(await screen.findByRole("heading", { name: "Account" })).toBeTruthy();
  await waitFor(() => expect(connections).toHaveLength(1));
  vi.useFakeTimers();
  vi.spyOn(Math, "random").mockReturnValue(0.5);

  act(() => connections[0]!.socket.refuse(4403));
  await act(() => vi.advanceTimersByTimeAsync(249));
  expect(connections).toHaveLength(1);
  await act(() => vi.advanceTimersByTimeAsync(1));
  expect(connections).toHaveLength(2);
  expect(connections[1]!.url.searchParams.get("cursor")).toBe("checkpoint");

  act(() => connections[1]!.socket.refuse(4403));
  await act(() => vi.advanceTimersByTimeAsync(499));
  expect(connections).toHaveLength(2);
  await act(() => vi.advanceTimersByTimeAsync(1));
  expect(connections).toHaveLength(3);
  validated.assertValid();
});

it("gives existing invitees a sign-in path distinct from creating a new account", async () => {
  const { user, validated } = workspace(call => call.operation === "getMe" ? issue(401, "unauthenticated") : baseline(call));
  const setupLink = await screen.findByRole("button", { name: "New account with a setup credential or invitation" });
  expect(screen.getByText("Already have an account? Sign in first, then choose Accept invitation.")).toBeTruthy();
  expect(screen.getByRole("button", { name: "Sign in" })).toBeTruthy();
  await user.click(setupLink);
  expect(screen.getByRole("heading", { name: "Set up your account" })).toBeTruthy();
  validated.assertValid();
});

it("shows answering-node diagnostics only on the operator installation screen", async () => {
  const operator = workspace();
  await operator.user.click(await screen.findByRole("button", { name: "Installation" }));
  expect(await screen.findByText(diagnostics.daemonVersion)).toBeTruthy();
  expect(screen.getByText("These values are from the node that answered this request.")).toBeTruthy();
  await operator.user.click(operator.button("Refresh diagnostics"));
  await waitFor(() => expect(operator.validated.calls.filter(call => call.operation === "getInstallationDiagnostics")).toHaveLength(2));
  operator.validated.assertValid();
  cleanup();
  history.replaceState(null, "", "/");

  const member = workspace(call => call.operation === "getMe"
    ? ok({ ...me, account: { ...me.account, operator: false } })
    : baseline(call));
  expect(await screen.findByRole("heading", { name: "Account" })).toBeTruthy();
  expect(screen.queryByRole("button", { name: "Installation" })).toBeNull();
  expect(member.validated.calls.some(call => call.operation === "getInstallationDiagnostics")).toBe(false);
  member.validated.assertValid();
});

it("keeps installation inventory available when diagnostics fail and lets the operator retry", async () => {
  let calls = 0;
  const { user, button, validated } = workspace(call => {
    if (call.operation === "getInstallationDiagnostics" && ++calls === 1) return issue(503, "unavailable");
    return baseline(call);
  });
  await user.click(await screen.findByRole("button", { name: "Installation" }));
  expect(await screen.findByText("Canaveral could not complete the request.")).toBeTruthy();
  expect(screen.getByText(node.name)).toBeTruthy();
  await user.click(button("Refresh diagnostics"));
  expect(await screen.findByText(diagnostics.daemonVersion)).toBeTruthy();
  expect(calls).toBe(2);
  validated.assertValid();
});

it("explains the rename fan-out limit and preserves the current and proposed names", async () => {
  const { user, button, dialogButton, validated } = workspace(call => call.operation === "editMe"
    ? issue(409, "membership_fanout_exceeded") : baseline(call));
  await user.click(await screen.findByRole("button", { name: "Edit profile" }));
  const name = screen.getByLabelText<HTMLInputElement>("Display name");
  await user.clear(name);
  await user.type(name, "Proposed name");
  await user.click(dialogButton("Save name"));
  expect(await screen.findByText(/belongs to too many organisations and projects/)).toBeTruthy();
  expect(name.value).toBe("Proposed name");
  await user.click(dialogButton("Cancel"));
  expect(screen.getAllByText(account.displayName).length).toBeGreaterThan(0);
  validated.assertValid();
});

it("explains when grant candidates are hidden and does not submit without a candidate", async () => {
  const { user, dialogButton, validated } = workspace(call => call.operation === "listGrantCandidates"
    ? issue(404, "not_found") : baseline(call));
  await user.click(await screen.findByRole("button", { name: "Organisation" }));
  await user.click(await screen.findByRole("button", { name: "Open Orbital" }));
  await user.click(await screen.findByRole("button", { name: "Grant access" }));
  expect(await screen.findByText("You don’t have access to list eligible members for this project.")).toBeTruthy();
  expect(screen.queryByRole("searchbox", { name: "Search members" })).toBeNull();
  await user.click(dialogButton("Grant access"));
  expect(validated.calls.some(call => call.operation === "createProjectMember")).toBe(false);
  validated.assertValid();
});

it.each([false, true])("shows the setup Retry-After wait time with signedIn=%s", async signedIn => {
  const { user, button, dialogButton, validated } = workspace(call => {
    if (call.operation === "getMe" && !signedIn) return issue(401, "unauthenticated");
    if (call.operation === "redeemSetup") return { ...issue(429, "rate_limited"), headers: { "Retry-After": "42" } };
    return baseline(call);
  });
  const submit = signedIn ? "Accept invitation" : "Create account";
  await user.click(await screen.findByRole("button", {
    name: signedIn ? "Accept invitation" : "New account with a setup credential or invitation",
  }));
  await user.type(screen.getByLabelText(signedIn ? "Invitation credential" : "Setup credential"), generateCredential("setup"));
  if (!signedIn) {
    await user.type(screen.getByLabelText("Display name"), account.displayName);
    await user.type(screen.getByLabelText("Password"), "test-only password");
  }
  await user.click(signedIn ? dialogButton(submit) : button(submit));
  expect(await screen.findByText("Too many setup attempts. Try again in 42 seconds.")).toBeTruthy();
  expect(validated.calls.filter(call => call.operation === "redeemSetup")).toHaveLength(1);
  validated.assertValid();
});

it("distinguishes and selects same-name candidates by short membership ID", async () => {
  const { user, validated } = workspace(call => call.operation === "listGrantCandidates"
    ? ok({ items: [candidate, { ...candidate, membershipId: "cccccccc-0000-4000-8000-000000000452" }], nextCursor: null })
    : baseline(call));
  await user.click(await screen.findByRole("button", { name: "Organisation" }));
  await user.click(await screen.findByRole("button", { name: "Open Orbital" }));
  await user.click(await screen.findByRole("button", { name: "Grant access" }));
  const options = await screen.findAllByRole<HTMLOptionElement>("option", { name: new RegExp("^" + candidate.displayName + " · ") });
  expect(options.map(option => option.textContent?.trim())).toEqual(["Riley · 00000000", "Riley · cccccccc"]);
  await user.selectOptions(screen.getByRole("combobox", { name: "Member" }), candidate.membershipId);
  expect((screen.getByRole("combobox", { name: "Member" }) as HTMLSelectElement).value).toBe(candidate.membershipId);
  validated.assertValid();
});

it("identifies colliding people by name and disambiguates destructive member and grant confirmations", async () => {
  const other = { ...orgMember, id: "abcdef12-0000-4000-8000-000000000022", accountId: id(22), displayName: "Casey", role: "member" };
  const named = { ...orgMember, displayName: "Casey" };
  const firstGrant = { ...grant, displayName: "Casey" };
  const secondGrant = { ...grant, id: id(101), organisationMemberId: other.id, displayName: "Casey", role: "viewer" };
  const { user, button, validated } = workspace(call => {
    if (call.operation === "getMe") return ok({ ...me, memberships: [named] });
    if (call.operation === "listOrganisationMembers") return ok(page([named, other]));
    if (call.operation === "listProjectMembers") return ok(page([firstGrant, secondGrant]));
    return baseline(call);
  });
  await user.click(await screen.findByRole("button", { name: "Organisation" }));
  expect(await screen.findByRole("heading", { name: "Casey · abcdef12" })).toBeTruthy();
  await user.click(button("Change role"));
  expect(screen.getByRole("heading", { name: "Change role for Casey · abcdef12" })).toBeTruthy();
  await user.keyboard("{Escape}");
  await user.click(button("Remove member"));
  expect(screen.getByRole("heading", { name: "Remove member for Casey · abcdef12" })).toBeTruthy();
  await user.keyboard("{Escape}");
  await user.click(button("Open Orbital"));
  expect(await screen.findByRole("heading", { name: "Casey · abcdef12" })).toBeTruthy();
  await user.click(button("Change role"));
  expect(screen.getByRole("heading", { name: "Change role for Casey · abcdef12" })).toBeTruthy();
  await user.keyboard("{Escape}");
  await user.click(button("Remove grant"));
  expect(screen.getByRole("heading", { name: "Remove grant for Casey · abcdef12" })).toBeTruthy();
  expect(within(screen.getByRole("dialog")).getByRole("button", { name: "Remove grant" }).getAttribute("data-variant")).toBe("destructive");
  validated.assertValid();
});

it("offers invitation notes only for operations whose schema accepts them", async () => {
  const seat = { ...orgMember, id: id(45), accountId: null, role: "member",
    displayName: null };
  const { user, button, dialogButton, validated } = workspace(call => {
    if (call.operation === "listOrganisationMembers") return ok(page([orgMember, seat]));
    if (call.operation === "issueSetupCredential") {
      const body = call.body as Record<string, unknown>;
      expect(body.note).toBe("For the evening team");
      return noContent;
    }
    return baseline(call);
  });
  await user.click(await screen.findByRole("button", { name: "Organisation" }));
  await user.click(await screen.findByRole("button", { name: "Create invitation" }));
  expect(screen.queryByLabelText("Note (optional)")).toBeNull();
  await user.keyboard("{Escape}");
  await user.click(button("Replace credential"));
  await user.type(screen.getByLabelText("Note (optional)"), "For the evening team");
  await user.click(dialogButton("Replace credential"));
  expect(await screen.findByText(/^Invitation to join Atlas as a member\. Valid until/)).toBeTruthy();
  validated.assertValid();
});

it("shows visible invitation actors by name, keeps unknown IDs and lets an owner copy a named actor's ID", async () => {
  const redeemer = { ...orgMember, id: id(61), accountId: id(62), displayName: "Riley" };
  const unavailableId = id(63);
  const records = [
    { ...audit, note: "Current invitation", createdBy: unavailableId },
    { ...audit, id: id(64), note: "Used invitation", redeemedAt: now + 30, redeemedBy: redeemer.accountId },
  ];
  const { user, validated } = workspace(call => {
    if (call.operation === "listSetupAudit") return ok(page(records));
    if (call.operation === "listOrganisationMembers") return ok(page([orgMember, redeemer]));
    return baseline(call);
  });
  await user.click(await screen.findByRole("button", { name: "Organisation" }));
  await user.click(await screen.findByText("Invitation history"));
  const pending = within(screen.getByText("Current invitation").closest("li")!);
  expect(pending.getByText("Not yet redeemed")).toBeTruthy();
  expect(pending.queryByText("Redeemed by")).toBeNull();
  expect(pending.getByText(unavailableId)).toBeTruthy();
  const redeemed = within(screen.getByText("Used invitation").closest("li")!);
  expect(redeemed.getByText(account.displayName)).toBeTruthy();
  expect(redeemed.getByText(redeemer.displayName)).toBeTruthy();
  expect(redeemed.queryByText(redeemer.accountId)).toBeNull();
  await user.click(redeemed.getByRole("button", { name: "Copy redeemer account ID" }));
  expect(await navigator.clipboard.readText()).toBe(redeemer.accountId);
  vi.spyOn(navigator.clipboard, "writeText").mockRejectedValueOnce(new Error("Clipboard unavailable"));
  await user.click(redeemed.getByRole("button", { name: "Copy redeemer account ID" }));
  expect(await redeemed.findByText(redeemer.accountId)).toBeTruthy();
  validated.assertValid();
});

it("shows cluster inventory, configured budgets and read-only scheduling flags", async () => {
  history.replaceState(null, "", "/installation/nodes");
  const { validated } = workspace(call => {
    if (call.operation === "getMe") return ok({ ...me, memberships: [] });
    if (call.operation === "listNodes") return ok(page([{ ...node, cluster: {
      ...node.cluster, tenancy: { kind: "dedicated", organisationId: organisation.id },
      placement: { fenced: true, draining: true },
    } }]));
    return baseline(call);
  });
  expect(await screen.findByRole("link", { name: node.name })).toBeTruthy();
  expect(screen.getByText("Incarnation")).toBeTruthy();
  expect(screen.getByText("Ledger revision")).toBeTruthy();
  expect(screen.getAllByText("Yes")).toHaveLength(2);
  expect(screen.getByRole("heading", { name: "Configured budgets" })).toBeTruthy();
  expect(screen.queryByRole("button", { name: /fence|drain/i })).toBeNull();
  expect(screen.queryByText(organisation.id)).toBeNull();
  expect(validated.calls.some(call => call.operation === "getOrganisation" || call.operation === "listOrganisations")).toBe(false);
  validated.assertValid();
});

it("renders one node usage snapshot even when node metadata is older", async () => {
  history.replaceState(null, "", "/installation/nodes/" + node.id);
  let unavailable = true;
  const { user, button, validated } = workspace(call => {
    if (call.operation === "getNode") return ok(node);
    if (call.operation === "getNodeUsage" && unavailable) return issue(503, "unavailable");
    return baseline(call);
  });
  const capacity = within(await screen.findByRole("region", { name: "Capacity usage" }));
  expect(await capacity.findByRole("alert")).toBeTruthy();
  unavailable = false;
  await user.click(button("Reload"));
  const permanent = within(await capacity.findByRole("table", { name: "Permanent" }));
  const cpu = within(permanent.getByRole("row", { name: /CPU \(millicores\)/ }));
  expect(cpu.getAllByRole("cell").map(cell => cell.textContent)).toEqual([
    (1000).toLocaleString(), (300).toLocaleString(), (700).toLocaleString(),
  ]);
  expect(capacity.getByText(/Ledger revision/).textContent).toContain("Ledger revision 7.");
  expect(screen.getAllByText(/Ledger revision/)).toHaveLength(1);
  expect(capacity.getByRole("heading", { name: "Configured headroom" })).toBeTruthy();
  validated.assertValid();
});

it("reloads conflicting node configuration, edits its roles and budgets, and explains a removal refusal", async () => {
  history.replaceState(null, "", "/installation/nodes/" + node.id);
  const failoverReserve = { ...node.cluster.budgets.ephemeral, cpuMillicores: 500 };
  let current: Schemas["Node"] = { ...node, cluster: { ...node.cluster, roles: { ...node.cluster.roles, host: [] },
    budgets: { ...node.cluster.budgets, failoverReserve, volumeBytes: 1024 ** 3 } } };
  let conflict = true;
  let canRemove = false;
  const { user, button, dialogButton, validated } = workspace(call => {
    if (call.operation === "getNode") return ok(current);
    if (call.operation === "editNode") {
      if (conflict) {
        expect(call.headers.get("If-Match")).toBe('"1"');
        conflict = false;
        current = { ...current, version: 2 };
        return issue(412, "version_conflict");
      }
      expect(call.headers.get("If-Match")).toBe('"2"');
      const body = call.body as Schemas["NodePatch"];
      expect(body.roles?.host.includes("vm")).toBe(true);
      expect(body.budgets?.permanent.cpuMillicores).toBe(100);
      expect(body.budgets?.failoverReserve).toEqual(failoverReserve);
      expect(body.budgets?.volumeBytes).toBe(1024 ** 3);
      current = { ...current, version: 3, cluster: { ...current.cluster, roles: body.roles!, budgets: body.budgets! } };
      return ok(current);
    }
    if (call.operation === "removeNode") {
      if (!canRemove) return issue(409, "last_control_node");
      current = { ...current, version: 4, cluster: { ...current.cluster, state: "removed" } };
      return noContent;
    }
    return baseline(call);
  });
  await user.click(await screen.findByRole("button", { name: "Edit node configuration" }));
  await user.click(screen.getByLabelText("Vm", { exact: true }));
  await user.click(dialogButton("Save configuration"));
  await user.click(await within(await screen.findByRole("dialog")).findByRole("button", { name: "Reload" }));
  await waitFor(() => expect(validated.calls.filter(call => call.operation === "getNode")).toHaveLength(2));
  await user.click(button("Edit node configuration"));
  await user.click(screen.getByLabelText("Vm", { exact: true }));
  const cpu = screen.getByLabelText("Permanent CPU (millicores)");
  await user.clear(cpu);
  await user.type(cpu, "100");
  await user.click(dialogButton("Save configuration"));
  expect(await screen.findByText("Control, vm")).toBeTruthy();
  await user.click(button("Remove node"));
  expect(screen.getByText(/stop being eligible for placement/)).toBeTruthy();
  await user.click(dialogButton("Remove node"));
  expect(await screen.findByText("Keep at least one active control node.")).toBeTruthy();
  canRemove = true;
  await user.click(dialogButton("Remove node"));
  expect(await screen.findByText("Removed")).toBeTruthy();
  expect(screen.queryByRole("button", { name: "Remove node" })).toBeNull();
  validated.assertValid();
});

it("reads and edits node defaults with their own version", async () => {
  history.replaceState(null, "", "/installation/node-defaults");
  let current: Schemas["NodeDefaults"] = defaults;
  const { user, dialogButton, validated } = workspace(call => {
    if (call.operation === "getNodeDefaults") return ok(current);
    if (call.operation === "setNodeDefaults") {
      expect(call.headers.get("If-Match")).toBe('"1"');
      current = { ...call.body as Omit<Schemas["NodeDefaults"], "version">, version: 2 };
      return ok(current);
    }
    return baseline(call);
  });
  await user.click(await screen.findByRole("button", { name: "Edit node defaults" }));
  await user.click(screen.getByLabelText("Browser", { exact: true }));
  await user.click(dialogButton("Save defaults"));
  expect(await screen.findByText("Control, browser")).toBeTruthy();
  validated.assertValid();
});

it("reloads conflicting node defaults and accepts only one concurrent submit", async () => {
  history.replaceState(null, "", "/installation/node-defaults");
  let current: Schemas["NodeDefaults"] = defaults;
  let finish!: () => void;
  const pending = new Promise<void>(resolve => { finish = resolve; });
  const { user, button, validated } = workspace(async call => {
    if (call.operation === "getNodeDefaults") return ok(current);
    if (call.operation === "setNodeDefaults") {
      if (current.version === 1) {
        expect(call.headers.get("If-Match")).toBe('"1"');
        current = { ...defaults, version: 2 };
        return issue(412, "version_conflict");
      }
      expect(call.headers.get("If-Match")).toBe('"2"');
      await pending;
      current = { ...(call.body as Omit<Schemas["NodeDefaults"], "version">), version: 3 };
      return ok(current);
    }
    return baseline(call);
  });
  await user.click(await screen.findByRole("button", { name: "Edit node defaults" }));
  await user.click(within(screen.getByRole("dialog")).getByRole("button", { name: "Save defaults" }));
  await user.click(await within(screen.getByRole("dialog")).findByRole("button", { name: "Reload" }));
  await waitFor(() => expect(validated.calls.filter(call => call.operation === "getNodeDefaults")).toHaveLength(2));
  await user.click(button("Edit node defaults"));
  const save = within(screen.getByRole("dialog")).getByRole("button", { name: "Save defaults" });
  await user.click(screen.getByLabelText("Browser", { exact: true }));
  act(() => { fireEvent.submit(save.closest("form")!); fireEvent.submit(save.closest("form")!); });
  await waitFor(() => expect(validated.calls.filter(call => call.operation === "setNodeDefaults")).toHaveLength(2));
  finish();
  expect(await screen.findByText("Control, browser")).toBeTruthy();
  expect(validated.calls.filter(call => call.operation === "setNodeDefaults")).toHaveLength(2);
  validated.assertValid();
});

it("lists join token metadata and revokes a token without displaying its secret", async () => {
  history.replaceState(null, "", "/installation/join-tokens");
  let current: Schemas["JoinToken"] = joinToken;
  const { user, dialogButton, validated } = workspace(call => {
    if (call.operation === "listJoinTokens") return ok(page([current], null));
    if (call.operation === "revokeJoinToken") {
      expect(call.headers.get("If-Match")).toBe('"1"');
      current = { ...current, version: 2, state: "revoked" };
      return noContent;
    }
    return baseline(call);
  });
  expect(await screen.findByText(joinToken.name)).toBeTruthy();
  await user.click(screen.getByRole("button", { name: "Revoke join token" }));
  await user.click(dialogButton("Revoke join token"));
  expect(await screen.findByText("Revoked")).toBeTruthy();
  expect(screen.queryByText(/^cnv1\.|^cnv_join_/)).toBeNull();
  validated.assertValid();
});

it("replays join token creation with the same intent and offers the join string once", async () => {
  history.replaceState(null, "", "/installation/join-tokens");
  let attempts = 0;
  let token = "";
  const { user, button, dialogButton, validated } = workspace(call => {
    if (call.operation === "getJoinMaterial") return ok(joinMaterial);
    if (call.operation === "listJoinTokens") return ok(page(attempts ? [joinToken] : [], null));
    if (call.operation === "createJoinToken") {
      token = (call.body as Schemas["JoinTokenPut"]).token;
      return { ...created(joinToken), drop: ++attempts < 3 };
    }
    return baseline(call);
  });
  await user.click(await screen.findByRole("button", { name: "Create join token" }));
  await user.type(screen.getByLabelText("Name (optional)"), joinToken.name);
  await user.click(dialogButton("Create join token"));
  await user.click(await screen.findByRole("button", { name: "Retry safely" }));
  const confirmation = within(await screen.findByRole("dialog", { name: "Save your join string" }));
  const offer = composeJoinString(joinMaterial, token);
  const shown = confirmation.getByText(/^cnv1\./);
  expect(shown.textContent === offer).toBe(true);
  expect(confirmation.getByText(/cannot be shown again/)).toBeTruthy();
  await user.click(confirmation.getByRole("button", { name: "Copy credential" }));
  expect(await navigator.clipboard.readText() === offer).toBe(true);
  await navigator.clipboard.writeText("");
  await user.click(confirmation.getByRole("button", { name: "I have copied it" }));
  expect(await screen.findByText(joinToken.name)).toBeTruthy();
  await user.click(button("Refresh join tokens"));
  await user.click(button("Create join token"));
  expect(screen.queryByText(/^cnv1\./)).toBeNull();
  const requests = validated.calls.filter(call => call.operation === "createJoinToken");
  expect(requests).toHaveLength(3);
  expect(validated.calls.filter(call => call.operation === "getJoinMaterial")).toHaveLength(1);
  expect(new Set(requests.map(call => call.headers.get("Operation-Id"))).size).toBe(1);
  expect(new Set(requests.map(call => call.url.pathname)).size).toBe(1);
  expect(requests.every(call => (call.body as Schemas["JoinTokenPut"]).token === token)).toBe(true);
  validated.assertValid();
});

it.each([200, 503])("keeps the join token unissued when material cannot be used (%s)", async status => {
  history.replaceState(null, "", "/installation/join-tokens");
  const { user, dialogButton, validated } = workspace(call => {
    if (call.operation === "listJoinTokens") return ok(page([], null));
    if (call.operation === "getJoinMaterial") return status === 200
      ? ok({ ...joinMaterial, endpoints: [] }) : issue(status, "unavailable");
    return baseline(call);
  });
  await user.click(await screen.findByRole("button", { name: "Create join token" }));
  await user.click(dialogButton("Create join token"));
  const alert = await screen.findByRole("alert");
  expect(alert.textContent).toContain(status === 200 ? "Configure advertised enrolment addresses" : "Canaveral could not complete");
  expect(validated.calls.some(call => call.operation === "createJoinToken")).toBe(false);
  validated.assertValid();
});

it("clears the credential object when its confirmation closes", async () => {
  const credential = { secret: "test credential", label: "join string", context: "Test", nextStep: "Test" };
  function Show() {
    const show = useContext(ShowCredential);
    return <button onClick={event => show({ value: credential, returnTo: event.currentTarget })}>Show test credential</button>;
  }
  const user = userEvent.setup();
  render(<CredentialConfirmation><Show /></CredentialConfirmation>);
  await user.click(screen.getByRole("button", { name: "Show test credential" }));
  const display = screen.getByText("test credential", { exact: true });
  await user.click(screen.getByRole("button", { name: "I have copied it" }));
  expect(credential.secret).toBe("");
  expect(display.textContent).toBe("");
  expect(screen.queryByText("test credential", { exact: true })).toBeNull();
});

it("previews placement failures per node and shows an empty search result", async () => {
  history.replaceState(null, "", "/installation/placement");
  let empty = false;
  const { user, button, validated } = workspace(call => {
    if (call.operation === "explainPlacement") {
      expect(call.url.searchParams.get("architecture")).toBe("x86_64");
      expect(call.url.searchParams.get("cpuMillicores")).toBe("500");
      const decision = { kind: "blocked", reason: "node_fenced" };
      return empty ? ok({ decision: { kind: "blocked", reason: "no_eligible_node" }, nodes: [] })
        : ok({ decision, nodes: [{ node: { nodeId: node.id, incarnation: 1 }, decision }] });
    }
    return baseline(call);
  });
  await user.type(await screen.findByLabelText("Architecture"), "x86_64");
  const cpu = screen.getByLabelText("Requested CPU (millicores)");
  await user.clear(cpu);
  await user.type(cpu, "500");
  await user.click(button("Explain placement"));
  expect(await screen.findByText(node.id)).toBeTruthy();
  expect(screen.getAllByText("Node fenced")).toHaveLength(2);
  empty = true;
  await user.click(button("Explain placement"));
  expect(await screen.findByText("No candidate nodes.")).toBeTruthy();
  validated.assertValid();
});

it.each([
  ["nodes", "listNodes", "No nodes have reported inventory yet."],
  ["join-tokens", "listJoinTokens", "No join tokens have been issued."],
])("handles empty %s results and access failures on refresh", async (path, operation, emptyLabel) => {
  history.replaceState(null, "", "/installation/" + path);
  const { validated } = workspace(call => call.operation === operation ? ok(page([], null)) : baseline(call));
  expect(await screen.findByText(emptyLabel)).toBeTruthy();
  validated.assertValid();
});

it.each([
  ["nodes/" + node.id, "getNode", 404, "not_found"],
  ["join-tokens", "listJoinTokens", 503, "unavailable"],
] as const)("shows denied or failed cluster reads at %s", async (path, operation, status, code) => {
  history.replaceState(null, "", "/installation/" + path);
  const { validated } = workspace(call => call.operation === operation ? issue(status, code) : baseline(call));
  expect(await screen.findByRole("alert")).toBeTruthy();
  expect(screen.queryByText(node.id)).toBeNull();
  validated.assertValid();
});

it.each(["nodes", "nodes/" + node.id, "node-defaults", "control-set", "join-tokens", "placement"])
  ("keeps cluster data and requests out of tenant view %s", async path => {
    history.replaceState(null, "", "/installation/" + path);
    const { validated } = workspace(call => call.operation === "getMe" ? ok({ ...me, account: { ...account, operator: false } }) : baseline(call));
    expect(await screen.findByText("Installation access requires the operator role.")).toBeTruthy();
    expect(screen.queryByRole("navigation", { name: "Cluster" })).toBeNull();
    expect(screen.queryByText(node.id)).toBeNull();
    expect(validated.calls.some(call => /Node|JoinToken|JoinMaterial|Placement|ControlSet/.test(call.operation))).toBe(false);
    validated.assertValid();
  });

it.each(["open", "in flight"] as const)("clears an %s join offer when the same account loses operator access", async phase => {
  history.replaceState(null, "", "/installation/join-tokens");
  let operator = true;
  let finish!: (response: FakeReply) => void;
  const delayed = new Promise<FakeReply>(resolve => { finish = resolve; });
  const { user, dialogButton, validated } = workspace(call => {
    if (call.operation === "getMe") return ok({ ...me, account: { ...account, operator }, memberships: [] });
    if (call.operation === "listJoinTokens") return ok(page([joinToken], null));
    if (call.operation === "getJoinMaterial") return ok(joinMaterial);
    if (call.operation === "createJoinToken") return phase === "in flight" ? delayed : created(joinToken);
    return baseline(call);
  });
  await user.click(await screen.findByRole("button", { name: "Create join token" }));
  await user.click(dialogButton("Create join token"));
  await waitFor(() => expect(validated.calls.some(call => call.operation === "createJoinToken")).toBe(true));
  const offer = phase === "open" ? await screen.findByText(/^cnv1\./) : null;
  operator = false;
  fireEvent(window, new Event("focus"));
  expect(await screen.findByText("Installation access requires the operator role.")).toBeTruthy();
  await act(async () => { finish(created(joinToken)); await delayed; });
  expect(offer?.textContent ?? "").toBe("");
  expect(screen.queryByText(/^cnv1\./)).toBeNull();
  expect(screen.queryByText(joinToken.name)).toBeNull();
  expect(screen.queryByRole("button", { name: "Copy credential" })).toBeNull();
  expect(screen.queryByRole("dialog")).toBeNull();
  validated.assertValid();
});

it("clears rendered inventory as soon as the installation watch refuses access", async () => {
  history.replaceState(null, "", "/installation/nodes");
  const { connections, validated } = workspace();
  expect(await screen.findByRole("link", { name: node.name })).toBeTruthy();
  const socket = connections.at(-1)!.socket;
  act(() => socket.refuse(4403));
  expect(await screen.findByText("Installation access requires the operator role.")).toBeTruthy();
  expect(screen.queryByText(node.name)).toBeNull();
  expect(screen.queryByText("Configured budgets")).toBeNull();
  validated.assertValid();
});

it("clears the operator scope on an operator read returning 403", async () => {
  history.replaceState(null, "", "/installation/nodes/" + node.id);
  const { validated } = workspace(call => {
    if (call.operation === "getNode") return ok(node);
    if (call.operation === "listNodes") return issue(403, "forbidden");
    return baseline(call);
  });
  expect(await screen.findByText("Installation access requires the operator role.")).toBeTruthy();
  expect(screen.queryByText(node.name)).toBeNull();
  validated.assertValid();
});

it("retains a node removal receipt retry across a removal watch update", async () => {
  history.replaceState(null, "", "/installation/nodes/" + node.id);
  let current: Schemas["Node"] = node;
  let attempts = 0;
  const { user, dialogButton, connections, validated } = workspace(call => {
    if (call.operation === "getNode") return ok(current);
    if (call.operation === "removeNode") return { ...noContent, drop: ++attempts < 3 };
    return baseline(call);
  });
  await user.click(await screen.findByRole("button", { name: "Remove node" }));
  const modal = screen.getByRole("dialog", { name: "Remove node for " + node.name });
  expect(modal.getAttribute("aria-describedby")).toBeTruthy();
  expect(within(modal).getByText(/Clear all reservations first/).textContent).toContain("does not stop or migrate work");
  await user.click(dialogButton("Remove node"));
  await screen.findByRole("button", { name: "Retry safely" });
  current = { ...node, version: 2, cluster: { ...node.cluster, state: "removed" } };
  act(() => connections.at(-1)!.socket.message({
    version: 1, type: "upsert", cursor: "removed", subject: { kind: "node", id: node.id },
    resourceVersion: 2, resource: current,
  }));
  expect(await screen.findByText("Removed")).toBeTruthy();
  await user.click(screen.getByRole("button", { name: "Retry safely" }));
  await waitFor(() => expect(screen.queryByRole("dialog")).toBeNull());
  await waitFor(() => expect(document.activeElement).toBe(screen.getByRole("main")));
  const calls = validated.calls.filter(call => call.operation === "removeNode");
  expect(calls).toHaveLength(3);
  expect(calls[0]).toEqual(calls[2]);
  validated.assertValid();
});

it("keeps a revoke retry after a list refresh reports the token revoked", async () => {
  history.replaceState(null, "", "/installation/join-tokens");
  let listReads = 0;
  let attempts = 0;
  let publish!: (value: FakeReply) => void;
  const refresh = new Promise<FakeReply>(resolve => { publish = resolve; });
  const { user, dialogButton, validated } = workspace(call => {
    if (call.operation === "listJoinTokens") return ++listReads === 2 ? refresh : ok(page([joinToken], null));
    if (call.operation === "revokeJoinToken") return { ...noContent, drop: ++attempts < 3 };
    return baseline(call);
  });
  await user.click(await screen.findByRole("button", { name: "Refresh join tokens" }));
  await user.click(screen.getByRole("button", { name: "Revoke join token" }));
  expect(screen.getByRole("dialog", { name: "Revoke join token for " + joinToken.name })).toBeTruthy();
  await user.click(dialogButton("Revoke join token"));
  await screen.findByRole("button", { name: "Retry safely" });
  publish(ok(page([{ ...joinToken, version: 2, state: "revoked" }], null)));
  expect(await screen.findByText("Revoked")).toBeTruthy();
  await user.click(screen.getByRole("button", { name: "Retry safely" }));
  await waitFor(() => expect(screen.queryByRole("dialog")).toBeNull());
  const calls = validated.calls.filter(call => call.operation === "revokeJoinToken");
  expect(calls).toHaveLength(3);
  expect(calls[0]).toEqual(calls[2]);
  validated.assertValid();
});

it("retains the open node configuration when a watch marks the node removed", async () => {
  history.replaceState(null, "", "/installation/nodes/" + node.id);
  let current: Schemas["Node"] = node;
  const { user, connections, validated } = workspace(call => call.operation === "getNode" ? ok(current) : baseline(call));
  await user.click(await screen.findByRole("button", { name: "Edit node configuration" }));
  current = { ...node, version: 2, cluster: { ...node.cluster, state: "removed" } };
  act(() => connections.at(-1)!.socket.message({
    version: 1, type: "upsert", cursor: "removed", subject: { kind: "node", id: node.id },
    resourceVersion: 2, resource: current,
  }));
  expect(await screen.findByText("This action is unavailable for the current resource state.")).toBeTruthy();
  const modal = within(screen.getByRole("dialog", { name: "Edit node configuration" }));
  expect((modal.getByRole("button", { name: "Save configuration" }) as HTMLButtonElement).disabled).toBe(true);
  await user.click(modal.getByRole("button", { name: "Cancel" }));
  await waitFor(() => expect(document.activeElement).toBe(screen.getByRole("main")));
  validated.assertValid();
});

it("renders 1000 paginated nodes within the inventory time budget", async () => {
  history.replaceState(null, "", "/installation/nodes");
  const start = performance.now();
  const { validated } = workspace(call => {
    if (call.operation !== "listNodes") return baseline(call);
    const offset = Number(call.url.searchParams.get("cursor") ?? 0);
    const items = Array.from({ length: 100 }, (_, index) => {
      const row = offset + index + 1;
      return { ...node, id: id(row + 10_000), name: "Node " + row };
    });
    return ok(page(items, "checkpoint", offset < 900 ? String(offset + 100) : null));
  });
  const link = await screen.findByRole("link", { name: /^Node 1000$/ }, { timeout: 8_000 });
  const elapsed = performance.now() - start;
  expect(link).toBeTruthy();
  expect(validated.calls.filter(call => call.operation === "listNodes")).toHaveLength(10);
  expect(elapsed).toBeLessThan(8_000);
  if (process.env.CANAVERAL_INVENTORY_TIMING) console.info("1000-node inventory rendered in %d ms", Math.round(elapsed));
  validated.assertValid();
}, 10_000);

it("shows control set confirmations and pending intents and refreshes the report", async () => {
  history.replaceState(null, "", "/installation/control-set");
  const joint = {
    ...controlSet, current: { ...controlSet.current, voterSets: [[id(2)], [id(2), id(19)]] },
    pending: { ...controlSet.pending, kind: "transition_voters" as const, jointRevision: controlSet.pending.expectedRevision },
  };
  let report: Schemas["ControlSetReport"] = joint;
  const { user, button, validated } = workspace(call => call.operation === "getControlSet" ? ok(report) : baseline(call));
  const voters = within(await screen.findByRole("region", { name: "Current voter set" }));
  expect(voters.getByText(/^Epoch 1$/)).toBeTruthy();
  expect(voters.getByText("Voter set 2")).toBeTruthy();
  expect(voters.getByText(id(19))).toBeTruthy();
  const awaiting = within(screen.getByRole("region", { name: "Awaiting confirmation" }));
  expect(awaiting.getByText(id(14))).toBeTruthy();
  expect(awaiting.getByText("No confirmation recorded.")).toBeTruthy();
  await user.click(awaiting.getByText("Last confirmed voter set"));
  expect(awaiting.getByText(id(16))).toBeTruthy();
  const pending = within(screen.getByRole("region", { name: "Pending membership change" }));
  expect(pending.getByText("Transition voters")).toBeTruthy();
  expect(pending.getByText(controlSet.pending.operationId)).toBeTruthy();
  expect(pending.getByRole("region", { name: "Joint revision" })).toBeTruthy();

  report = { ...controlSet, awaitingConfirmation: [], pending: null };
  await user.click(button("Refresh control set"));
  expect(await screen.findByText("No enrolled hosts are awaiting confirmation.")).toBeTruthy();
  expect(screen.getByText("No pending membership change.")).toBeTruthy();
  validated.assertValid();
});

it("clears the control set on watch denial and discards a late refresh", async () => {
  history.replaceState(null, "", "/installation/control-set");
  let reads = 0;
  let finish!: (value: FakeReply) => void;
  const refresh = new Promise<FakeReply>(resolve => { finish = resolve; });
  const { user, button, connections, validated } = workspace(call => call.operation === "getControlSet"
    ? ++reads === 1 ? ok(controlSet) : refresh : baseline(call));
  expect(await screen.findByText(controlSet.pending.operationId)).toBeTruthy();
  await user.click(button("Refresh control set"));
  await waitFor(() => expect(reads).toBe(2));
  act(() => connections.at(-1)!.socket.refuse(4403));
  expect(await screen.findByText("Installation access requires the operator role.")).toBeTruthy();
  await act(async () => { finish(ok(controlSet)); await refresh; });
  expect(screen.queryByText(controlSet.pending.operationId)).toBeNull();
  expect(screen.queryByRole("link", { name: "Control set" })).toBeNull();
  validated.assertValid();
});

it("clears token metadata when join material conceals lost operator access", async () => {
  history.replaceState(null, "", "/installation/join-tokens");
  const { user, dialogButton, validated } = workspace(call => {
    if (call.operation === "listJoinTokens") return ok(page([joinToken], null));
    if (call.operation === "getJoinMaterial") return issue(404, "not_found");
    return baseline(call);
  });
  expect(await screen.findByText(joinToken.name)).toBeTruthy();
  await user.click(screen.getByRole("button", { name: "Create join token" }));
  await user.click(dialogButton("Create join token"));
  expect(await screen.findByText("Installation access requires the operator role.")).toBeTruthy();
  expect(screen.queryByText(joinToken.name)).toBeNull();
  expect(screen.queryByRole("dialog")).toBeNull();
  expect(validated.calls.some(call => call.operation === "createJoinToken")).toBe(false);
  validated.assertValid();
});

it.each([
  ["node-defaults", "getNodeDefaults"], ["join-tokens", "listJoinTokens"], ["control-set", "getControlSet"],
] as const)("treats a concealed %s report as loss of access", async (path, operation) => {
  history.replaceState(null, "", "/installation/" + path);
  const { validated } = workspace(call => call.operation === operation ? issue(404, "not_found") : baseline(call));
  expect(await screen.findByText("Installation access requires the operator role.")).toBeTruthy();
  expect(screen.queryByRole("navigation", { name: "Cluster" })).toBeNull();
  validated.assertValid();
});

it("checks the account before rendering a concealed node usage error", async () => {
  history.replaceState(null, "", "/installation/nodes/" + node.id);
  let reads = 0;
  let finish!: (value: FakeReply) => void;
  const accountRefresh = new Promise<FakeReply>(resolve => { finish = resolve; });
  const { validated } = workspace(call => {
    if (call.operation === "getMe") return ++reads === 1 ? ok(me) : accountRefresh;
    if (call.operation === "getNode") return ok(node);
    if (call.operation === "getNodeUsage") return issue(404, "not_found");
    return baseline(call);
  });
  await waitFor(() => expect(reads).toBe(2));
  expect(screen.queryByRole("alert")).toBeNull();
  finish(ok({ ...me, account: { ...account, operator: false } }));
  expect(await screen.findByText("Installation access requires the operator role.")).toBeTruthy();
  expect(screen.queryByRole("region", { name: "Capacity usage" })).toBeNull();
  validated.assertValid();
});

it("checks the account after a concealed revoke before showing the error", async () => {
  history.replaceState(null, "", "/installation/join-tokens");
  let reads = 0;
  let finish!: (value: FakeReply) => void;
  const accountRefresh = new Promise<FakeReply>(resolve => { finish = resolve; });
  const { user, dialogButton, validated } = workspace(call => {
    if (call.operation === "getMe") return ++reads === 1 ? ok(me) : accountRefresh;
    if (call.operation === "listJoinTokens") return ok(page([joinToken], null));
    if (call.operation === "revokeJoinToken") return issue(404, "not_found");
    return baseline(call);
  });
  await user.click(await screen.findByRole("button", { name: "Revoke join token" }));
  await user.click(dialogButton("Revoke join token"));
  await waitFor(() => expect(reads).toBe(2));
  expect(screen.queryByRole("alert")).toBeNull();
  finish(ok({ ...me, account: { ...account, operator: false } }));
  expect(await screen.findByText("Installation access requires the operator role.")).toBeTruthy();
  expect(screen.queryByText(joinToken.name)).toBeNull();
  validated.assertValid();
});

it("keeps a committed tenant invitation open after the operator role is lost", async () => {
  history.replaceState(null, "", "/organisations/" + organisation.id);
  let operator = true;
  const { user, dialogButton, validated } = workspace(call => {
    if (call.operation === "getMe") return ok({ ...me, account: { ...account, operator } });
    if (call.operation === "createOrganisationMember") return created({
      ...orgMember, id: call.params.organisationMemberId, role: "member", accountId: null, displayName: null,
    });
    return baseline(call);
  });
  await user.click(await screen.findByRole("button", { name: "Create invitation" }));
  await user.selectOptions(screen.getByLabelText("Role"), "member");
  await user.click(dialogButton("Create invitation"));
  const text = await screen.findByText(/^cnv_setup_/);
  const secret = text.textContent;
  operator = false;
  fireEvent(window, new Event("focus"));
  await waitFor(() => expect(validated.calls.filter(call => call.operation === "getMe").length).toBeGreaterThan(1));
  await waitFor(() => expect(screen.queryByRole("button", { name: "Installation", hidden: true })).toBeNull());
  expect(screen.getByText(/^cnv_setup_/).textContent === secret).toBe(true);
  await user.click(dialogButton("Copy credential"));
  expect(await navigator.clipboard.readText() === secret).toBe(true);
  await navigator.clipboard.writeText("");
  await user.click(dialogButton("I have copied it"));
  expect(screen.queryByText(/^cnv_setup_/)).toBeNull();
  validated.assertValid();
});

it.each(["node", "defaults"] as const)("blocks a %s configuration write after projecting unknown fields", async resource => {
  const isNode = resource === "node";
  const path = isNode ? "/nodes/" + node.id : "/installation/node-defaults";
  history.replaceState(null, "", isNode ? "/installation" + path : path);
  const futureBudgets = { ...defaults.budgets, failoverReserve: { ...defaults.budgets.ephemeral, acceleratorUnits: 1 } };
  const future = isNode ? { ...node, cluster: { ...node.cluster, budgets: futureBudgets } }
    : { ...defaults, budgets: futureBudgets };
  const { user, dialogButton, validated } = workspace(baseline, (url, method) =>
    method === "GET" && new URL(url).pathname === "/api/v1" + path ? Response.json(future) : undefined);
  await user.click(await screen.findByRole("button", { name: isNode ? "Edit node configuration" : "Edit node defaults" }));
  await user.click(screen.getByLabelText("Vm", { exact: true }));
  await user.click(dialogButton(isNode ? "Save configuration" : "Save defaults"));
  expect(await screen.findByText(/configuration includes fields from a newer daemon/)).toBeTruthy();
  expect(validated.calls.some(call => call.operation === (isNode ? "editNode" : "setNodeDefaults"))).toBe(false);
  expect(screen.queryByText("acceleratorUnits")).toBeNull();
  validated.assertValid();
});

it("patches only the changed top-level node configuration fields", async () => {
  history.replaceState(null, "", "/installation/nodes/" + node.id);
  const { user, dialogButton, validated } = workspace(call => {
    if (call.operation === "getNode" || call.operation === "editNode") return ok(node);
    return baseline(call);
  });
  await user.click(await screen.findByRole("button", { name: "Edit node configuration" }));
  await user.click(screen.getByLabelText("Container", { exact: true }));
  await user.click(dialogButton("Save configuration"));
  await waitFor(() => expect(validated.calls.find(call => call.operation === "editNode")?.body)
    .toEqual({ roles: { ...node.cluster.roles, host: ["vm"] } }));
  validated.assertValid();
});
