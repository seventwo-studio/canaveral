import { randomUUID } from "node:crypto";
import { expect, test as base } from "@playwright/test";
import type { BrowserContext, Locator, Page } from "@playwright/test";
import { withDaemon } from "./daemon";
import { audit, firstLoad, review } from "./evidence";

const test = base.extend<{ daemon: { origin: string; setup: string } }>({
  daemon: async ({}, use) => { await withDaemon(use); },
});

const unavailable = "This page is unavailable or you no longer have access.";
const button = (page: Page, name: string) => page.getByRole("button", { name, exact: true });
const dialog = (page: Page) => page.getByRole("dialog");
const submit = (page: Page, name: string) => dialog(page).getByRole("button", { name, exact: true }).click();

async function fillSecret(field: Locator, secret: string) {
  try {
    await field.fill(secret);
  } catch {
    throw new Error("Could not fill a credential field.");
  }
}

async function signIn(page: Page, accountId: string, password: string) {
  await page.getByRole("textbox", { name: "Account ID", exact: true }).fill("  " + accountId + "  ");
  await fillSecret(page.getByLabel("Password", { exact: true }), password);
  await button(page, "Sign in").click();
  await expect(page.getByRole("heading", { name: "Account", exact: true })).toBeVisible();
}

async function redeemNew(page: Page, setup: string, displayName: string, password: string, inspect?: () => Promise<void>, inspectCreated?: () => Promise<void>) {
  await button(page, "New account with a setup credential or invitation").click();
  await fillSecret(page.getByLabel("Setup credential"), setup);
  await page.getByLabel("Display name").fill(displayName);
  await fillSecret(page.getByLabel("Password", { exact: true }), password);
  await inspect?.();
  await button(page, "Create account").click();
  const id = await page.getByRole("textbox", { name: "Account ID", exact: true }).inputValue();
  await expect(button(page, "Copy account ID")).toBeVisible();
  await inspectCreated?.();
  await signIn(page, id, password);
  return id;
}

async function confirmCredential(page: Page, opener: string, prefix: string, inspect: () => Promise<void>) {
  const panel = dialog(page);
  await expect(panel.getByText(/^Copy this/)).toBeFocused();
  const credential = (await panel.locator("code").textContent())?.trim();
  expect(credential?.startsWith(prefix)).toBe(true);
  await page.keyboard.press("Escape");
  await expect(panel).toBeVisible();
  await page.mouse.click(1, 1);
  await expect(panel).toBeVisible();
  await inspect();
  await submit(page, "I have copied it");
  await expect(panel).toHaveCount(0);
  // Radix restores focus after the portal is removed. A subsequent Tab can
  // otherwise race that restoration even when the focus guards are gone.
  await expect(button(page, opener)).toBeFocused();
  expect(await page.locator("body").evaluate((body, secret) => body.textContent?.includes(secret), credential!)).toBe(false);
  return credential!;
}

async function assertHiddenApi(page: Page, origin: string, foreign: string, missing: string) {
  const check = async (path: string) => {
    const response = await page.request.get(origin + "/api/v1" + path);
    expect(response.status()).toBe(404);
    const body = await response.text();
    await response.dispose();
    return body;
  };
  expect(await check(foreign) === await check(missing), "Foreign and missing response bodies match").toBe(true);
}

test("phase 0 acceptance against a disposable Canaveral installation", async ({ browser, request, daemon: { origin, setup } }, testInfo) => {
  const password = "Acceptance-" + randomUUID();
  const nameA = "Northstar";
  const nameB = "Far Side";
  const projectName = "Orbital survey";
  const variant = testInfo.project.name;
  const auditors = new Map<BrowserContext, ReturnType<typeof audit>>();
  const contexts: BrowserContext[] = [];
  let leftProject = false;
  let signingOut = false;

  async function newPage(context: BrowserContext) {
    const page = await context.newPage();
    await auditors.get(context)!.watchStorage(page);
    return page;
  }

  async function persona(kind: "operator" | "owner-a" | "owner-b" | "member" | "limited") {
    const context = await browser.newContext({
      viewport: testInfo.project.use.viewport ?? undefined,
      colorScheme: testInfo.project.use.colorScheme ?? undefined,
    });
    context.setDefaultTimeout(testInfo.project.use.actionTimeout ?? 0);
    context.setDefaultNavigationTimeout(testInfo.project.use.navigationTimeout ?? 0);
    contexts.push(context);
    auditors.set(context, audit(context, origin, password, (url, status) => {
      if (url.pathname === "/api/v1/me" && status === 401) return true;
      if (kind === "limited" && /^\/api\/v1\/auth\/sessions\//.test(url.pathname)) {
        return status === 401 || status === 429;
      }
      if (kind === "member" && signingOut && status === 401 && /^\/api\/v1\/organisations\/[^/]+\/projects$/.test(url.pathname)) return true;
      if (kind === "member" && [403, 404].includes(status) &&
          /^\/api\/v1\/organisations\/[^/]+\/projects\/[^/]+(?:\/(members|keys))?$/.test(url.pathname)) {
        return leftProject || /\/(members|keys)$/.test(url.pathname);
      }
      return false;
    }));
    return newPage(context);
  }

  async function navigate(page: Page, name: string) {
    const mobile = button(page, "Open navigation");
    if (await mobile.isVisible()) await mobile.click();
    await button(page, name).click();
  }

  async function invite(page: Page, target: string) {
    await button(page, "Create invitation").click();
    await review(page, variant, "create-invitation-" + target);
    await submit(page, "Create invitation");
    return confirmCredential(page, "Create invitation", "cnv_setup_", () => review(page, variant, "issued-invitation-" + target));
  }

  async function checkConfirmation(page: Page, trigger: string, title: string | RegExp, name: string) {
    await button(page, trigger).click();
    await expect(dialog(page)).toHaveAccessibleName(title);
    await review(page, variant, name);
    await button(page, "Cancel").click();
    await expect(dialog(page)).toHaveCount(0);
    await expect(button(page, trigger)).toBeFocused();
  }

  try {
    const operator = await persona("operator");
    await firstLoad(operator, origin, variant);
    await review(operator, variant, "sign-in");
    const operatorId = await redeemNew(operator, setup, "Installation operator", password, () => review(operator, variant, "first-run-setup"), () => review(operator, variant, "account-id-after-setup"));
    await expect(button(operator, "Copy account ID")).toBeVisible();
    await expect(button(operator, "Organisation")).toHaveCount(0);
    await review(operator, variant, "operator-account");
    if (await button(operator, "Open navigation").isVisible()) {
      await button(operator, "Open navigation").click();
      await review(operator, variant, "mobile-navigation");
      await operator.keyboard.press("Escape");
    }
    await navigate(operator, "Installation");
    await expect(operator.getByRole("heading", { name: "Nodes" })).toBeVisible();
    await expect(operator.getByRole("heading", { name: "Control node diagnostics" })).toBeVisible();
    await expect(operator.getByText("Live updates", { exact: true })).toBeVisible();
    await expect(operator.getByText("CPU", { exact: true })).toBeVisible();
    await review(operator, variant, "installation-inventory");
    if (variant.startsWith("mobile")) {
      expect(await button(operator, "Create organisation").evaluate(button => button.getBoundingClientRect().height)).toBeGreaterThanOrEqual(44);
    }
    const credentials = new Map<string, string>();
    for (const [label, name] of [["a", nameA], ["b", nameB]] as const) {
      await button(operator, "Create organisation").click();
      await operator.getByLabel("Organisation name").fill(name);
      await operator.getByLabel("Make me the first owner").uncheck();
      await review(operator, variant, "create-organisation-" + label);
      await submit(operator, "Create organisation");
      credentials.set(name, await confirmCredential(operator, "Create organisation", "cnv_setup_", () =>
        review(operator, variant, "first-owner-invitation-" + label)));
      const row = operator.getByRole("listitem").filter({ has: operator.getByRole("heading", { name }) });
      await expect(row.getByRole("term")).toHaveText(["ID", "State", "Created", "Members", "Projects"]);
      await expect(row.getByRole("heading", { name })).toBeVisible();
      await expect(row.getByText("Awaiting first owner")).toBeVisible();
      await expect(row.getByRole("button", { name: "Replace first-owner invitation" })).toBeVisible();
    }
    await review(operator, variant, "installation-organisations");
    await button(operator, "Disable " + nameB).click();
    await submit(operator, "Disable organisation");
    await button(operator, "Re-enable " + nameB).click();
    await expect(dialog(operator)).toHaveAccessibleName("Re-enable organisation");
    await review(operator, variant, "re-enable-organisation");
    await submit(operator, "Re-enable organisation");
    await expect(button(operator, "Disable " + nameB)).toBeVisible();

    const otherOperator = await persona("operator");
    await otherOperator.goto(origin);
    expect(await otherOperator.evaluate(() => localStorage.length === 0 && sessionStorage.length === 0)).toBe(true);
    await signIn(otherOperator, operatorId, password);
    await navigate(otherOperator, "Installation");
    await otherOperator.getByRole("link", { name: nameA, exact: true }).click();
    await expect(otherOperator.getByRole("heading", { name: "Organisation details" })).toBeVisible();
    await expect(otherOperator.getByText("Awaiting first owner")).toBeVisible();
    await expect(otherOperator.getByText("Live updates", { exact: true })).toBeVisible();
    await review(otherOperator, variant, "operator-organisation-pending");
    await button(otherOperator, "Replace first-owner invitation").click();
    await expect(dialog(otherOperator)).toHaveAccessibleDescription(/The previous invitation will stop working/);
    await review(otherOperator, variant, "replace-first-owner-invitation");
    await submit(otherOperator, "Replace first-owner invitation");
    const replacement = await confirmCredential(otherOperator, "Replace first-owner invitation", "cnv_setup_", () =>
      review(otherOperator, variant, "replacement-first-owner-credential"));
    const old = await request.put(origin + "/api/v1/auth/setup", {
      headers: { "Operation-Id": randomUUID() },
      data: { token: credentials.get(nameA), displayName: "Former invitee", password },
    });
    expect(old.status()).toBe(401);
    expect((await old.json()).code).toBe("invalid_credentials");
    await old.dispose();

    const ownerA = await persona("owner-a");
    await ownerA.goto(origin);
    await redeemNew(ownerA, replacement, "Casey", password, () => review(ownerA, variant, "owner-a-setup"));
    await expect(button(otherOperator, "Replace first-owner invitation")).toHaveCount(0);
    await expect(otherOperator.getByText("Awaiting first owner")).toHaveCount(0);
    await expect(operator.getByRole("listitem").filter({ has: operator.getByRole("heading", { name: nameA }) })
      .getByRole("button", { name: "Replace first-owner invitation" })).toHaveCount(0);
    await review(otherOperator, variant, "operator-organisation-complete");
    await checkConfirmation(otherOperator, "Disable " + nameA, "Disable organisation", "disable-organisation");
    await review(ownerA, variant, "owner-a-account");
    await ownerA.getByRole("button", { name: "Open " + nameA }).click();
    await expect(ownerA.getByRole("heading", { name: nameA })).toBeVisible();
    await review(ownerA, variant, "owner-a-organisation");
    const orgAPath = new URL(ownerA.url()).pathname;

    const member = await persona("member");
    await member.addInitScript(() => {
      const current = window as Window & { testWatchSocket?: WebSocket };
      window.WebSocket = class extends WebSocket {
        constructor(url: string | URL, protocols?: string | string[]) {
          super(url, protocols);
          if (new URL(url, location.href).pathname === "/api/v1/watch") current.testWatchSocket = this;
        }
      };
    });
    await member.goto(origin);
    await invite(ownerA, "new-member");
    await button(ownerA, "Replace credential").click();
    await ownerA.getByLabel("Note (optional)").fill("For the survey team");
    await review(ownerA, variant, "replace-member-invitation");
    await submit(ownerA, "Replace credential");
    const inviteA = await confirmCredential(ownerA, "Replace credential", "cnv_setup_", () =>
      review(ownerA, variant, "replacement-member-credential"));
    await checkConfirmation(ownerA, "Revoke invitation", "Revoke invitation", "revoke-invitation");
    await ownerA.getByText("Invitation history", { exact: true }).click();
    await expect(ownerA.locator("details[open]").getByText("For the survey team", { exact: true })).toBeVisible();
    const noted = ownerA.locator("details[open]").getByRole("listitem").filter({ hasText: "For the survey team" });
    await expect(noted.getByText("Casey", { exact: true })).toBeVisible();
    await expect(noted.getByText("Not yet redeemed")).toBeVisible();
    await review(ownerA, variant, "invitation-history-note");
    await redeemNew(member, inviteA, "Casey", password, () => review(member, variant, "member-new-account"));
    await review(member, variant, "member-account");
    await member.getByRole("button", { name: "Open " + nameA }).click();
    await expect(member.getByRole("heading", { name: nameA })).toBeVisible();
    await expect(member.getByText("Live updates", { exact: true })).toBeVisible();
    await expect(member.getByText("Ask an owner for access to a project.")).toBeVisible();
    await review(member, variant, "member-organisation");
    await checkConfirmation(ownerA, "Change role", /^Change role for /, "change-organisation-role");
    // Both members share a display name. Select the non-owner row by its available action.
    await checkConfirmation(ownerA, "Remove member", /^Remove member for /, "remove-organisation-member");

    await button(ownerA, "Create project").click();
    await ownerA.getByLabel("Project name").fill(projectName);
    await review(ownerA, variant, "create-project");
    await submit(ownerA, "Create project");
    await checkConfirmation(ownerA, "Delete project", "Delete project", "delete-project-from-list");
    await button(ownerA, "Open " + projectName).click();
    await expect(ownerA.getByRole("heading", { name: projectName })).toBeVisible();
    await review(ownerA, variant, "project-owner");
    const projectPath = new URL(ownerA.url()).pathname;

    await button(ownerA, "Create key").click();
    await ownerA.getByLabel("Key name").fill("Survey automation");
    await review(ownerA, variant, "create-project-key");
    await submit(ownerA, "Create key");
    await confirmCredential(ownerA, "Create key", "cnv_key_", () => review(ownerA, variant, "issued-project-key"));
    await checkConfirmation(ownerA, "Revoke key", "Revoke key", "revoke-project-key");
    await checkConfirmation(ownerA, "Delete project", "Delete project", "delete-project");

    await button(ownerA, "Grant access").click();
    await ownerA.getByRole("searchbox", { name: "Search members" }).fill("Casey");
    const option = ownerA.getByRole("option", { name: /^Casey · [0-9a-f]{8}$/ });
    await expect(option).toBeEnabled();
    await ownerA.getByRole("combobox", { name: "Member", exact: true }).selectOption(await option.getAttribute("value") ?? "");
    await review(ownerA, variant, "grant-same-name-member");
    const grantStarted = performance.now();
    await submit(ownerA, "Grant access");
    await expect(button(member, "Open " + projectName)).toBeVisible();
    const grantMs = Math.round(performance.now() - grantStarted);
    await button(member, "Open " + projectName).click();
    await expect(member.getByRole("heading", { name: projectName })).toBeVisible();
    await expect(member.getByText("Live updates", { exact: true })).toBeVisible();
    const reconnected = member.waitForEvent("websocket", socket =>
      new URL(socket.url()).searchParams.get("scope") === "organisation");
    await member.evaluate(() => {
      const socket = (window as Window & { testWatchSocket?: WebSocket }).testWatchSocket;
      if (socket?.readyState !== WebSocket.OPEN) throw new Error("Organisation watch is not connected");
      socket.close(4000);
    });
    expect(Boolean(new URL((await reconnected).url()).searchParams.get("cursor"))).toBe(true);
    await expect(member.getByText("Live updates", { exact: true })).toBeVisible();
    const crumbs = member.getByRole("navigation", { name: "Breadcrumb" });
    await expect(crumbs.getByRole("link", { name: nameA })).toBeVisible();
    await expect(crumbs.getByText(projectName)).toBeVisible();
    await review(member, variant, "project-member");
    await expect(button(ownerA, "Remove grant")).toBeVisible();
    await checkConfirmation(ownerA, "Change role", /^Change role for /, "change-project-role");
    await expect(ownerA.getByRole("heading", { name: /^Casey · [0-9a-f]{8}$/ })).toHaveCount(2);
    await review(ownerA, variant, "project-configured");

    const ownerB = await persona("owner-b");
    await ownerB.goto(origin);
    await redeemNew(ownerB, credentials.get(nameB)!, "Second owner", password, () => review(ownerB, variant, "owner-b-setup"));
    await review(ownerB, variant, "owner-b-account");
    for (const [label, path] of [["foreign-organisation", orgAPath], ["foreign-project", projectPath], ["missing-organisation", "/organisations/" + randomUUID()]] as const) {
      await ownerB.goto(origin + path);
      await expect(ownerB.getByRole("alert")).toHaveText(unavailable);
      await expect(ownerB.getByRole("heading", { name: path.includes("/projects/") ? "Project not available" : "Organisation not available" })).toBeVisible();
      await expect(button(ownerB, "Reload")).toHaveCount(0);
      await expect(ownerB.getByText(nameA, { exact: true })).toHaveCount(0);
      if (label === "foreign-project") {
        const back = ownerB.getByRole("link", { name: "Back to " + nameB });
        await expect(back).toBeVisible();
        await review(ownerB, variant, label);
        await back.click();
        await expect(ownerB.getByRole("heading", { name: nameB })).toBeVisible();
        continue;
      }
      await expect(ownerB.getByRole("link", { name: "Back to account" })).toBeVisible();
      await review(ownerB, variant, label);
    }
    const missingOrg = "/organisations/" + randomUUID();
    await assertHiddenApi(ownerB, origin, orgAPath, missingOrg);
    await assertHiddenApi(ownerB, origin, projectPath, missingOrg + "/projects/" + randomUUID());
    await ownerB.goto(origin);
    await button(ownerB, "Open " + nameB).click();
    await expect(ownerB.getByRole("heading", { name: nameB })).toBeVisible();
    await review(ownerB, variant, "owner-b-organisation");

    const inviteB = await invite(ownerB, "existing-account");
    const existing = await newPage(member.context());
    await existing.goto(origin);
    await button(existing, "Accept invitation").click();
    await fillSecret(existing.getByLabel("Invitation credential"), inviteB);
    await review(existing, variant, "accept-invitation-existing-account");
    await submit(existing, "Accept invitation");
    await expect(button(existing, "Open " + nameB)).toBeVisible();
    await review(existing, variant, "account-with-two-memberships");
    const grantCollection = origin + "/api/v1" + projectPath + "/members";
    const versionedMemberGrant = async () => {
      const response = await ownerA.request.get(grantCollection);
      expect(response.status()).toBe(200);
      const data: { items: { id: string; role: string; version: number; displayName: string }[] } = await response.json();
      await response.dispose();
      const grants = data.items.filter(grant => grant.role !== "owner");
      expect(grants).toHaveLength(1);
      return grants[0]!;
    };
    const grantBeforeRename = await versionedMemberGrant();
    await button(existing, "Edit profile").click();
    await existing.getByLabel("Display name").fill("Casey Morgan");
    await review(existing, variant, "rename-member");
    await submit(existing, "Save name");
    await expect(ownerA.getByRole("heading", { name: "Casey Morgan", exact: true })).toBeVisible();
    await review(ownerA, variant, "project-after-member-rename");
    const renamedGrant = await versionedMemberGrant();
    expect(renamedGrant.displayName).toBe("Casey Morgan");
    expect(renamedGrant.version).toBeGreaterThan(grantBeforeRename.version);

    await expect(button(ownerA, "Remove grant")).toHaveAttribute("data-variant", "danger-outline");
    await button(ownerA, "Remove grant").click();
    await expect(dialog(ownerA).getByRole("heading", { name: /^Remove grant for Casey Morgan · [0-9a-f]{8}$/ })).toBeVisible();
    await expect(dialog(ownerA).getByText("They will lose access to Orbital survey.")).toBeVisible();
    await review(ownerA, variant, "remove-project-grant");
    leftProject = true;
    const revokeStarted = performance.now();
    const outgoingDelete = ownerA.waitForRequest(request =>
      request.method() === "DELETE" && request.url() === grantCollection + "/" + renamedGrant.id);
    await submit(ownerA, "Remove grant");
    expect((await outgoingDelete).headers()["if-match"]).toBe('"' + renamedGrant.version + '"');
    await expect(member.getByRole("alert")).toContainText(unavailable);
    const revokeMs = Math.round(performance.now() - revokeStarted);
    await review(member, variant, "project-access-removed");

    await expect(member.getByRole("heading", { name: "Project not available" })).toBeVisible();
    await expect(button(member, "Reload")).toHaveCount(0);
    await member.getByRole("link", { name: "Back to " + nameA }).click();
    await expect(member.getByRole("heading", { name: nameA })).toBeVisible();
    await expect(member.getByText("Live updates", { exact: true })).toBeVisible();
    signingOut = true;
    await navigate(existing, "Sign out");
    await expect(button(existing, "Sign in")).toBeVisible();
    await expect(button(member, "Sign in")).toBeVisible();
    await review(member, variant, "session-ended");
    console.log("CANAVERAL_WATCH " + JSON.stringify({ variant, grantMs, revokeMs }));

    const limited = await persona("limited");
    await limited.goto(origin);
    await limited.getByLabel("Account ID").fill(randomUUID());
    await fillSecret(limited.getByLabel("Password", { exact: true }), password);
    for (let attempt = 0; attempt < 6; attempt++) {
      const response = limited.waitForResponse(item => item.request().method() === "PUT" &&
        new URL(item.url()).pathname.startsWith("/api/v1/auth/sessions/"));
      await button(limited, "Sign in").click();
      expect((await response).status()).toBe(attempt < 5 ? 401 : 429);
    }
    await expect(limited.getByRole("alert")).toHaveText(/Too many attempts\. Try again in \d+ seconds\./);
    await review(limited, variant, "sign-in-rate-limited");
    for (const audit of auditors.values()) await audit.check();
  } finally {
    await Promise.all(contexts.map(context => context.close()));
  }
});
