import { test, expect } from "@playwright/test";
import { adminUser } from "./auth-fixture.js";
import { contrastFailures, outlineContrast } from "./contrast.js";

/** The appearance preference and both appearances under the gateway's content security policy,
 * with synthetic API fixtures. No controller, host or device takes part. */
const template = {
  id: "ubuntu-server",
  revision: "2026.11",
  os: "linux",
  arch: "arm64",
  mode: "headless",
  hostId: "h1",
  online: true,
  accepting: true,
  guestAccess: true,
  minimum: { cpu: 1, memoryMiB: 512, diskGiB: 4 },
  defaults: { cpu: 2, memoryMiB: 2048, diskGiB: 16 },
};
const hosts = [
  {
    id: "h1",
    name: "Arctic",
    provider: "libvirt",
    online: true,
    enabled: true,
    capacity: { cpu: 8, memoryMiB: 16384, diskGiB: 256 },
    reserved: { cpu: 6, memoryMiB: 10240, diskGiB: 120 },
  },
  {
    id: "h2",
    name: "Baltic",
    provider: "libvirt",
    online: false,
    enabled: true,
    capacity: { cpu: 8, memoryMiB: 16384, diskGiB: 256 },
    reserved: { cpu: 0, memoryMiB: 0, diskGiB: 0 },
  },
];
const machine = (n, name, observed) => ({
  id: `11111111-2222-4333-8444-55555555555${n}`,
  name,
  hostId: "h1",
  templateId: template.id,
  template,
  resources: template.defaults,
  desired: observed === "stopped" ? "stopped" : "running",
  observed,
  ready: observed === "running",
  preparation: { state: observed === "failed" ? "failed" : "ready" },
  updatedAt: Date.now() / 1000,
});
// Running, stopped, failed, waiting and an unrecognised state each have their own badge.
const machines = [
  machine(1, "Voyager", "running"),
  machine(2, "Pioneer", "stopped"),
  machine(3, "Mariner", "failed"),
  machine(4, "Gemini", "provisioning"),
  machine(5, "Apollo", "unrecognised"),
];

async function fixtures(page, { signedIn = true } = {}) {
  await page.route("**/api/v1/**", async (route) => {
    const path = new URL(route.request().url()).pathname.split("/api/v1/")[1];
    const json = ["auth/status", "auth/session"].includes(path)
      ? { setupRequired: false, ...(signedIn ? { user: adminUser } : {}) }
      : path === "hosts"
        ? { hosts }
        : path === "machines"
          ? { machines }
          : path === "templates"
            ? { templates: [template] }
            : path === "users"
              ? { users: [adminUser] }
              : {};
    await route.fulfill({ json });
  });
}
const isDark = (page) =>
  page.evaluate(() => document.documentElement.classList.contains("dark"));
const canvas = (page) =>
  page.evaluate(() => getComputedStyle(document.body).backgroundColor);
const LIGHT_CANVAS = "rgb(255, 255, 255)";
const DARK_CANVAS = "rgb(21, 20, 19)";

test("follows the system appearance and a live system change", async ({
  page,
}) => {
  await fixtures(page);
  await page.emulateMedia({ colorScheme: "dark" });
  await page.goto("/#machines");
  await expect(page.getByRole("heading", { name: "Machines" })).toBeVisible();
  expect(await isDark(page)).toBe(true);
  expect(await canvas(page)).toBe(DARK_CANVAS);
  expect(
    await page.evaluate(
      () => getComputedStyle(document.documentElement).colorScheme,
    ),
  ).toBe("dark");
  await page.emulateMedia({ colorScheme: "light" });
  await expect.poll(() => isDark(page)).toBe(false);
  expect(await canvas(page)).toBe(LIGHT_CANVAS);
});

test("a chosen appearance applies at once, persists per browser and survives a system change", async ({
  page,
}) => {
  await fixtures(page);
  await page.emulateMedia({ colorScheme: "light" });
  await page.goto("/#account");
  const group = page.getByRole("radiogroup", { name: "Appearance" });
  await expect(group.getByRole("radio", { name: "System" })).toHaveAttribute(
    "aria-checked",
    "true",
  );
  await group.getByRole("radio", { name: "Dark" }).click();
  await expect.poll(() => isDark(page)).toBe(true);
  expect(
    await page.evaluate(() => localStorage.getItem("canaveral.appearance")),
  ).toBe("dark");
  // An explicit choice outranks the device setting.
  await page.emulateMedia({ colorScheme: "light" });
  expect(await isDark(page)).toBe(true);
  await page.reload();
  await expect(group.getByRole("radio", { name: "Dark" })).toHaveAttribute(
    "aria-checked",
    "true",
  );
  expect(await isDark(page)).toBe(true);
  await group.getByRole("radio", { name: "Light" }).click();
  await page.emulateMedia({ colorScheme: "dark" });
  expect(await isDark(page)).toBe(false);
  await group.getByRole("radio", { name: "System" }).click();
  await expect.poll(() => isDark(page)).toBe(true);
  expect(
    await page.evaluate(() => localStorage.getItem("canaveral.appearance")),
  ).toBeNull();
});

test("another tab's choice applies without a reload", async ({ context }) => {
  const first = await context.newPage(),
    second = await context.newPage();
  for (const page of [first, second]) {
    await fixtures(page);
    await page.emulateMedia({ colorScheme: "light" });
    await page.goto("/#account");
  }
  await first
    .getByRole("radiogroup", { name: "Appearance" })
    .getByRole("radio", { name: "Dark" })
    .click();
  await expect.poll(() => isDark(second)).toBe(true);
});

for (const [stored, system, dark] of [
  ["dark", "light", true],
  ["light", "dark", false],
  [null, "dark", true],
])
  test(`the first paint is ${dark ? "dark" : "light"} for a ${stored ?? "system"} choice on a ${system} device, before the app script runs`, async ({
    page,
  }) => {
    await fixtures(page, { signedIn: false });
    await page.emulateMedia({ colorScheme: system });
    await page.goto("/");
    await page.evaluate(
      (value) =>
        value === null
          ? localStorage.removeItem("canaveral.appearance")
          : localStorage.setItem("canaveral.appearance", value),
      stored,
    );
    // Without the application bundle only the pre-paint script and the stylesheet can act.
    await page.route("**/app.js", (route) => route.abort());
    // Record the appearance at the first frame the browser renders.
    await page.addInitScript(() => {
      requestAnimationFrame(() => {
        window.firstFrame = {
          dark: document.documentElement.classList.contains("dark"),
          canvas: getComputedStyle(document.documentElement).colorScheme,
        };
      });
    });
    await page.reload();
    await page.waitForFunction(() => window.firstFrame);
    expect(await page.evaluate(() => window.firstFrame)).toEqual({
      dark,
      canvas: dark ? "dark" : "light",
    });
    expect(await canvas(page)).toBe(dark ? DARK_CANVAS : LIGHT_CANVAS);
  });

test("the sign-in and claim pages open in the stored appearance", async ({
  page,
}) => {
  await fixtures(page, { signedIn: false });
  await page.emulateMedia({ colorScheme: "light" });
  await page.goto("/");
  await page.evaluate(() =>
    localStorage.setItem("canaveral.appearance", "dark"),
  );
  await page.reload();
  await expect(page.getByRole("button", { name: "Sign in" })).toBeVisible();
  expect(await canvas(page)).toBe(DARK_CANVAS);
  await page.goto("/#claim=fixture-token");
  await page.reload();
  expect(await isDark(page)).toBe(true);
  expect(await canvas(page)).toBe(DARK_CANVAS);
});

for (const scheme of ["light", "dark"])
  test(`text meets WCAG AA contrast and focus stays visible in ${scheme}`, async ({
    page,
  }) => {
    test.setTimeout(60_000);
    await page.setViewportSize({ width: 1440, height: 1000 });
    await page.emulateMedia({ colorScheme: scheme });
    await fixtures(page, { signedIn: false });
    await page.goto("/");
    await expect(page.getByRole("button", { name: "Sign in" })).toBeVisible();
    const report = { login: await contrastFailures(page) };
    await page.unrouteAll({ behavior: "ignoreErrors" });
    await fixtures(page);
    for (const [hash, heading] of [
      ["admin", "Overview"],
      ["machines", "Machines"],
      ["account", "Account"],
      ["queue", "Queue"],
      ["system", "System"],
    ]) {
      await page.goto("/#" + hash);
      await page.reload();
      await expect(
        page.getByRole("heading", { name: heading }).first(),
      ).toBeVisible();
      await page.waitForTimeout(300);
      report[hash] = await contrastFailures(page);
    }
    expect(
      Object.fromEntries(
        Object.entries(report).filter(([, failures]) => failures.length),
      ),
    ).toEqual({});
    // A keyboard-focused control's outline reaches 3:1 against the surface around it.
    await page.goto("/#machines");
    await page.reload();
    const create = page.getByRole("button", { name: "Create machine" }).first();
    await create.focus();
    await page.keyboard.press("Shift+Tab");
    await page.keyboard.press("Tab");
    await expect(create).toHaveCSS("outline-width", "2px");
    expect(await outlineContrast(create)).toBeGreaterThanOrEqual(3);
  });
