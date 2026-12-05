import { randomUUID } from "node:crypto";
import { expect, test } from "@playwright/test";
import type { Page } from "@playwright/test";

async function signIn(page: Page, accountId: string, password: string) {
  await page.getByLabel("Account ID").fill(accountId);
  await page.getByLabel("Password", { exact: true }).fill(password);
  await page.getByRole("button", { name: "Sign in", exact: true }).click();
  await expect(page.getByRole("heading", { name: "Account", exact: true })).toBeVisible();
}

async function submitDialog(page: Page, action: string) {
  await page.getByRole("dialog").getByRole("button", { name: action, exact: true }).click();
}

test("redeems the first operator setup and signs out at 360px", async ({ page }) => {
  const credential = process.env.CANAVERAL_E2E_SETUP;
  const password = process.env.CANAVERAL_E2E_PASSWORD;
  test.skip(!credential || !password, "Requires a fresh daemon state and setup credential.");
  await page.setViewportSize({ width: 360, height: 800 });
  await page.goto("/");
  await page.getByRole("button", { name: "New account with a setup credential or invitation" }).click();
  await page.getByLabel("Setup credential").fill(credential!);
  await page.getByLabel("Display name").fill("Test operator");
  await page.getByLabel("Password", { exact: true }).fill(password!);
  await page.getByRole("button", { name: "Create account" }).click();
  await expect(page.getByLabel("Account ID")).toBeVisible();
  await signIn(page, await page.getByLabel("Account ID").inputValue(), password!);
  expect(await page.evaluate(() => document.documentElement.scrollWidth)).toBeLessThanOrEqual(360);
  await page.getByRole("button", { name: "Open navigation" }).click();
  await expect(page.getByRole("dialog")).toBeVisible();
  await page.getByRole("button", { name: "Sign out" }).click();
  await expect(page.getByRole("heading", { name: "Sign in" })).toBeVisible();
});

test("manages an organisation, project and key using the installed daemon", async ({ page, baseURL }) => {
  const accountId = process.env.CANAVERAL_E2E_OPERATOR_ID;
  const password = process.env.CANAVERAL_E2E_PASSWORD;
  test.skip(!accountId || !password, "Requires an operator on a disposable daemon.");
  const name = `Test organisation ${randomUUID().slice(0, 8)}`;
  const thirdParty = new Set<string>();
  page.on("request", request => {
    const origin = new URL(request.url()).origin;
    if (origin !== new URL(baseURL!).origin) thirdParty.add(origin);
  });
  await page.goto("/");
  await signIn(page, accountId!, password!);
  await page.getByRole("button", { name: "Installation" }).click();
  await expect(page.getByRole("heading", { name: "Nodes" })).toBeVisible();
  await expect(page.getByText("Live", { exact: true })).toBeVisible();
  await page.getByRole("button", { name: "Create organisation" }).click();
  await page.getByLabel("Organisation name").fill(name);
  await submitDialog(page, "Create organisation");
  await expect(page.getByRole("heading", { name })).toBeVisible();
  await page.getByRole("button", { name: "Account", exact: true }).click();
  await page.getByRole("button", { name: `Open ${name}` }).click();
  await page.getByRole("button", { name: "Create project" }).click();
  await page.getByLabel("Project name").fill("Test project");
  await submitDialog(page, "Create project");
  await page.getByRole("button", { name: "Open Test project" }).click();
  await page.getByRole("button", { name: "Create key" }).click();
  await page.getByLabel("Key name").fill("Test key");
  await submitDialog(page, "Create key");
  // Check visibility without pulling credential material into test output.
  await expect(page.getByText("Copy this project key now.", { exact: false })).toBeVisible();
  await submitDialog(page, "I have copied it");
  await expect(page.getByText("Copy this project key now.", { exact: false })).toHaveCount(0);
  await page.getByRole("button", { name: "Revoke key" }).click();
  await submitDialog(page, "Revoke key");
  await expect(page.getByText("No project keys.")).toBeVisible();
  await page.getByRole("button", { name: "Delete project" }).click();
  await submitDialog(page, "Delete project");
  await expect(page.getByText("No visible projects.")).toBeVisible();
  await page.getByRole("button", { name: "Installation" }).click();
  await page.getByRole("button", { name: `Disable ${name}` }).click();
  await submitDialog(page, "Disable organisation");
  await expect(page.getByRole("button", { name: `Re-enable ${name}` })).toBeVisible();
  expect(thirdParty.size).toBe(0);
});
