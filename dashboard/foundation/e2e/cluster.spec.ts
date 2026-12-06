import { randomUUID } from "node:crypto";
import { ApiError, CanaveralClient, composeJoinString, generateCredential } from "@canaveral/sdk";
import type { Schemas } from "@canaveral/sdk";
import { expect, test } from "@playwright/test";
import type { Page } from "@playwright/test";
import { withDaemon } from "./daemon";
import { audit, review } from "./evidence";

const accessDenied = "Installation access requires the operator role.";
const install = "/installation/";
const button = (page: Page, name: string) => page.getByRole("button", { name, exact: true });
const dialog = (page: Page) => page.getByRole("dialog");
const submit = (page: Page, name: string) => dialog(page).getByRole("button", { name, exact: true }).click();

async function signIn(page: Page, accountId: string, password: string) {
  await page.getByLabel("Account ID").fill(accountId);
  try {
    await page.getByLabel("Password", { exact: true }).fill(password);
  } catch {
    throw new Error("Could not fill sign-in password");
  }
  await button(page, "Sign in").click();
  await expect(page.getByRole("heading", { name: "Account", exact: true })).toBeVisible();
}

async function cancel(page: Page, opener: string) {
  await submit(page, "Cancel");
  await expect(dialog(page)).toHaveCount(0);
  await expect(button(page, opener)).toBeFocused();
}

test("cluster operator views, revision recovery and tenant isolation", async ({ browser }, testInfo) => {
  await withDaemon(async ({ origin, setup, enrolment }) => {
    if (!enrolment) throw new Error("Missing test enrolment listener");
    const password = "Acceptance-" + randomUUID();
    const baseUrl = origin + "/api/v1";
    const anonymous = new CanaveralClient({ baseUrl });
    const account = (await anonymous.redeemSetup({ body: { token: setup, password, displayName: "Cluster operator" } })).data;
    const session = (await anonymous.signIn({ body: { accountId: account.id, password, delivery: "bearer" } })).data;
    if (session.delivery !== "bearer") throw new Error("Expected bearer session");
    const client = new CanaveralClient({ baseUrl, credentials: { kind: "bearer", token: session.token } });
    const nodeId = (await client.getInstallationDiagnostics()).data.nodeId;
    await expect.poll(async () => {
      const { data: node } = await client.getNode({ nodeId });
      try {
        await client.rotateNodeIdentity({ nodeId, version: node.version, body: {
          meshPublicKey: "cluster-acceptance-mesh", endpoints: [enrolment],
        } });
        return true;
      } catch (error) {
        if (error instanceof ApiError && error.status === 412) return false;
        throw error;
      }
    }).toBe(true);
    const paths = ["nodes", "nodes/" + nodeId, "node-defaults", "control-set", "join-tokens", "placement"];
    const contextOptions = { viewport: testInfo.project.use.viewport ?? undefined, colorScheme: testInfo.project.use.colorScheme };
    const operator = await browser.newContext(contextOptions);
    const tenant = await browser.newContext(contextOptions);
    try {
      const expectedStatus = new Map<string, number>();
      function observe(context: typeof operator) {
        return audit(context, origin, password, (url, status) =>
          (url.pathname === "/api/v1/me" && status === 401) || expectedStatus.get(url.pathname) === status);
      }
      const operatorAudit = observe(operator);
      const tenantAudit = observe(tenant);
      const page = await operator.newPage();
      await operatorAudit.watchStorage(page);
      await page.addInitScript(() => {
        // Verify the exact clipboard payload without writing to the host clipboard.
        Object.defineProperty(navigator, "clipboard", { value: {
          async writeText(text: string) {
            if (text !== document.querySelector('[role="dialog"] code[tabindex="0"]')?.textContent || !text.startsWith("cnv1.")) {
              throw new Error("Incorrect clipboard payload");
            }
          },
        } });
      });
      const capture = (name: string) => review(page, testInfo.project.name, "cluster-" + name);
      async function go(path: string) { await page.goto(origin + install + path); }

      await page.goto(origin);
      await signIn(page, account.id, password);
      await go("nodes");
      await expect(page.getByRole("navigation", { name: "Cluster" })).toBeVisible();
      const nodeLink = page.locator(`a[href="${install}nodes/${nodeId}"]`);
      await expect(nodeLink).toBeVisible();
      await expect(page.getByText("Ledger revision")).toBeVisible();
      const initialName = (await nodeLink.textContent())!;
      await capture("nodes");
      await nodeLink.click();
      await expect(page.getByRole("heading", { name: initialName })).toBeVisible();
      await expect(page.getByText("Live updates", { exact: true })).toBeVisible();
      const capacity = page.getByRole("region", { name: "Capacity usage" });
      const permanentCpu = capacity.getByRole("table", { name: "Permanent" }).getByRole("row", { name: /CPU \(millicores\)/ });
      const initialUsage = (await client.getNodeUsage({ nodeId })).data;
      await expect(capacity.getByText(/Ledger revision/)).toContainText(`Ledger revision ${initialUsage.ledgerRevision}.`);
      await expect(permanentCpu.getByRole("cell")).toHaveText([
        initialUsage.permanent.configured.cpuMillicores, initialUsage.permanent.reserved.cpuMillicores,
        initialUsage.permanent.free.cpuMillicores,
      ].map(value => value.toLocaleString("en-US")));
      await capture("node-detail");

      await button(page, "Edit node configuration").click();
      await expect(dialog(page)).toHaveAccessibleName("Edit node configuration");
      await capture("node-edit");
      const before = (await client.getNode({ nodeId })).data;
      await client.editNode({ nodeId, version: before.version, body: { name: "Name changed elsewhere" } });
      await expect(page.locator("main > div h2")).toHaveText("Name changed elsewhere");
      expectedStatus.set("/api/v1/nodes/" + nodeId, 412);
      await page.getByLabel("Permanent CPU (millicores)", { exact: true }).fill("50");
      await submit(page, "Save configuration");
      await expect(dialog(page).getByRole("alert")).toContainText("Reload the latest version");
      await expect(dialog(page).getByRole("button", { name: "Reload" })).toBeFocused();
      await capture("node-conflict");
      await submit(page, "Reload");
      await expect(dialog(page)).toHaveCount(0);
      await expect(button(page, "Edit node configuration")).toBeFocused();
      await button(page, "Edit node configuration").click();
      await page.getByLabel("Permanent CPU (millicores)", { exact: true }).fill("100");
      await submit(page, "Save configuration");
      await expect(dialog(page)).toHaveCount(0);
      await expect(button(page, "Edit node configuration")).toBeFocused();
      await expect.poll(async () => (await client.getNode({ nodeId })).data.cluster.budgets.permanent.cpuMillicores).toBe(100);
      await expect(permanentCpu.getByRole("cell")).toHaveText(["100", "0", "100"]);
      const updatedUsage = (await client.getNodeUsage({ nodeId })).data;
      await expect(capacity.getByText(/Ledger revision/)).toContainText(`Ledger revision ${updatedUsage.ledgerRevision}.`);
      await button(page, "Remove node").click();
      await expect(dialog(page)).toHaveAccessibleDescription(/stop being eligible for placement/);
      await capture("node-remove");
      await cancel(page, "Remove node");

      await go("node-defaults");
      await expect(button(page, "Edit node defaults")).toBeVisible();
      await capture("node-defaults");
      await button(page, "Edit node defaults").click();
      await capture("node-defaults-edit");
      await cancel(page, "Edit node defaults");
      await button(page, "Edit node defaults").click();
      await page.getByLabel("Browser", { exact: true }).check();
      await submit(page, "Save defaults");
      await expect.poll(async () => (await client.getNodeDefaults()).data.roles.host).toContain("browser");
      await expect(button(page, "Edit node defaults")).toBeFocused();

      await go("join-tokens");
      await expect(page.getByText("No join tokens have been issued.")).toBeVisible();
      await capture("join-tokens-empty");
      await button(page, "Create join token").click();
      await expect(dialog(page)).toHaveAccessibleName("Create join token");
      await capture("join-token-create");
      await page.getByLabel("Name (optional)").fill("Integration seat");
      const issued = page.waitForRequest(request => request.method() === "PUT" &&
        new URL(request.url()).pathname.startsWith("/api/v1/join-tokens/"));
      await submit(page, "Create join token");
      await expect(dialog(page)).toHaveAccessibleName("Save your join string");
      const secret = ((await issued).postDataJSON() as Schemas["JoinTokenPut"]).token;
      const material = (await client.getJoinMaterial()).data;
      const offer = composeJoinString(material, secret);
      const shown = dialog(page).locator('code[tabindex="0"]');
      expect((await shown.textContent()) === offer, "The offered bytes match the issued token and advertised material").toBe(true);
      await capture("join-token-offer");
      await submit(page, "Copy credential");
      await expect(dialog(page).getByRole("status")).toHaveText("Copied.");
      await submit(page, "I have copied it");
      await expect(dialog(page)).toHaveCount(0);
      await expect(button(page, "Create join token")).toBeFocused();
      await expect(page.getByRole("heading", { name: "Integration seat" })).toBeVisible();
      await button(page, "Refresh join tokens").click();
      await expect(page.getByRole("heading", { name: "Integration seat" })).toBeVisible();
      await button(page, "Create join token").click();
      expect(await page.locator("body").evaluate((body, secrets) =>
        secrets.every(secret => !body.textContent?.includes(secret)), [secret, offer])).toBe(true);
      expect(await page.evaluate(async () => (await indexedDB.databases()).length === 0 && (await caches.keys()).length === 0)).toBe(true);
      await cancel(page, "Create join token");
      await capture("join-tokens");
      await button(page, "Revoke join token").click();
      await capture("join-token-revoke");
      await cancel(page, "Revoke join token");
      await button(page, "Revoke join token").click();
      await submit(page, "Revoke join token");
      await expect(page.getByText("Revoked", { exact: true })).toBeVisible();
      await expect(button(page, "Revoke join token")).toHaveCount(0);

      await go("placement");
      await expect(button(page, "Explain placement")).toBeVisible();
      await capture("placement");
      await page.getByLabel("Architecture", { exact: true }).fill((await client.getNode({ nodeId })).data.inventory.architecture);
      await button(page, "Explain placement").click();
      await expect(page.locator("li").getByText(nodeId)).toBeVisible();
      await capture("placement-results");

      await go("control-set");
      await expect(page.getByRole("region", { name: "Current voter set" }).getByText(nodeId).first()).toBeVisible();
      await expect(page.getByText("No enrolled hosts are awaiting confirmation.")).toBeVisible();
      await expect(page.getByText("No pending membership change.")).toBeVisible();
      await button(page, "Refresh control set").click();
      await expect(button(page, "Refresh control set")).toBeEnabled();
      await capture("control-set");

      const clusterReads = [
        ["nodes", "/nodes"], ["nodes/" + nodeId, "/nodes/" + nodeId],
        ["join-tokens", "/join-tokens"], ["node-defaults", "/installation/node-defaults"],
        ["nodes/" + nodeId, "/nodes/" + nodeId + "/usage"],
        ["control-set", "/installation/control-set"],
      ] as const;
      for (const [view, endpoint] of clusterReads) {
        const path = "/api/v1" + endpoint;
        expectedStatus.set(path, 503);
        const match = (url: URL) => url.pathname === path;
        let release!: () => void;
        const loading = new Promise<void>(resolve => { release = resolve; });
        await page.route(match, async route => {
          await loading;
          await route.fulfill({ status: 503, contentType: "application/problem+json",
            json: { status: 503, code: "unavailable", title: "Test unavailable", type: "urn:canaveral:problem:unavailable" } });
        });
        const scope = endpoint.endsWith("/usage") ? capacity : page;
        try {
          await go(view);
          await expect(scope.getByRole("status").filter({ hasText: "Loading…" })).toBeVisible();
        } finally {
          release();
        }
        await expect(scope.getByRole("alert")).toContainText("Canaveral could not complete the request.");
        await page.unroute(match);
      }
      await page.route("**/api/v1/nodes?**", route =>
        route.fulfill({ json: { items: [], nextCursor: null, watchCursor: null } }));
      // A route without query parameters is also possible on the first page.
      await page.route("**/api/v1/nodes", route =>
        route.fulfill({ json: { items: [], nextCursor: null, watchCursor: null } }));
      await go("nodes");
      await expect(page.getByText("No nodes have reported inventory yet.")).toBeVisible();
      await capture("nodes-empty");

      const previewMatch = (url: URL) => url.pathname === "/api/v1/placement";
      expectedStatus.set("/api/v1/placement", 503);
      await page.route(previewMatch, route => route.fulfill({ status: 503, contentType: "application/problem+json",
        json: { status: 503, code: "unavailable", title: "Test unavailable", type: "urn:canaveral:problem:unavailable" } }));
      await go("placement");
      await page.getByLabel("Architecture", { exact: true }).fill("x86_64");
      await button(page, "Explain placement").click();
      await expect(page.getByRole("alert")).toBeVisible();
      await page.unroute(previewMatch);
      await page.route(previewMatch, route => route.fulfill({ json: { decision: { kind: "blocked", reason: "no_eligible_node" }, nodes: [] } }));
      await button(page, "Explain placement").click();
      await expect(page.getByText("No candidate nodes.")).toBeVisible();

      const org = (await client.createOrganisation({ body: { name: "Visible tenant" } })).data;
      await client.createOrganisation({ body: { name: "Private tenant" } });
      const invite = generateCredential("setup");
      await client.createOrganisationMember({ organisationId: org.id, body: { role: "member",
        setup: { id: randomUUID(), token: invite, expiresAt: Math.floor(Date.now() / 1000) + 3600 } } });
      const member = (await anonymous.redeemSetup({ body: { displayName: "Cluster visitor", password, token: invite } })).data;
      const memberPage = await tenant.newPage();
      await tenantAudit.watchStorage(memberPage);
      const surfaced: string[] = [];
      memberPage.on("request", request => {
        const path = new URL(request.url()).pathname;
        if (/^\/api\/v1\/(nodes|placement|join-tokens|installation\/(node-defaults|join-material|control-set))(\/|$)/.test(path)) surfaced.push(path);
      });
      await memberPage.goto(origin);
      await signIn(memberPage, member.id, password);
      await expect(button(memberPage, "Open Visible tenant")).toBeVisible();
      for (const path of paths) {
        await memberPage.goto(origin + install + path);
        await expect(memberPage.getByText(accessDenied)).toBeVisible();
        await expect(memberPage.getByRole("navigation", { name: "Cluster" })).toHaveCount(0);
        await expect(memberPage.getByText(nodeId, { exact: true })).toHaveCount(0);
        await expect(memberPage.getByText("Name changed elsewhere", { exact: true })).toHaveCount(0);
        await expect(memberPage.getByText("Private tenant", { exact: true })).toHaveCount(0);
        await expect(memberPage.getByRole("region", { name: "Capacity usage" })).toHaveCount(0);
        await expect(memberPage.getByRole("region", { name: "Control set" })).toHaveCount(0);
        await expect(memberPage.getByRole("button", { name: "Create join token" })).toHaveCount(0);
      }
      expect(surfaced).toEqual([]);
      await operatorAudit.check();
      await tenantAudit.check();
    } finally {
      await Promise.all([operator.close(), tenant.close()]);
    }
  }, "directory", { enrolment: true });
});
