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

const application = "9415f91b-569d-4d93-a09d-8f7f903a8463";
const lease = "b7682a27-b32e-472a-8a4d-f54a98a6d962";
const at = (seconds) => new Date(Date.now() + seconds * 1000).toISOString();
const responses = {
  hosts: () => ({ hosts }),
  machines: () => ({ machines }),
  templates: () => ({ templates: [template] }),
  users: () => ({ users: [adminUser] }),
  "auth/claim/info": () => ({
    kind: "invite",
    username: "casey",
    expiresAt: Date.now() / 1000 + 3600,
  }),
  "admin/queue": () => ({
    observedAt: at(0),
    limit: 500,
    waitingTotal: 1,
    activeTotal: 1,
    requests: [
      {
        id: "3d0c0a0e-6d3b-4d8a-9a51-0e6a3f0f6f11",
        applicationId: application,
        applicationName: "Build agent",
        kind: "linux-lease",
        position: 1,
        reason: "capacity_unavailable",
        priority: 0,
        createdAt: at(-90),
        deadline: null,
        template: { id: "workspace", revision: "2", arch: "arm64" },
        platform: "linux",
      },
    ],
    leases: [],
  }),
  "admin/system": () => ({
    applications: [],
    requests: [],
    jobs: [],
    operations: [],
    sessions: [],
    leases: [
      {
        id: lease,
        family: "linux",
        applicationId: application,
        state: "ready",
        runtimeState: "running",
        cleanup: "notRequested",
        reservationHeld: true,
      },
    ],
  }),
  "admin/events/kinds": () => ({
    kinds: [
      {
        kind: "lease.failed",
        summary: "A lease failed.",
        routine: false,
        attention: true,
      },
    ],
  }),
  "admin/events": () => ({
    events: [
      {
        sequence: 7,
        at: at(-5),
        kind: "lease.failed",
        applicationId: application,
        leaseId: lease,
        data: { reason: "runtime_error" },
      },
    ],
    cursor: 7,
    more: false,
    truncated: false,
    oldestSequence: 1,
    latestSequence: 7,
  }),
};

async function fixtures(page, { signedIn = true } = {}) {
  await page.route("**/api/v1/**", async (route) => {
    const path = new URL(route.request().url()).pathname.split("/api/v1/")[1];
    const json = ["auth/status", "auth/session"].includes(path)
      ? { setupRequired: false, ...(signedIn ? { user: adminUser } : {}) }
      : (responses[path]?.() ?? {});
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
  await expect(
    page.getByRole("heading", { name: "Choose your Canaveral password" }),
  ).toBeVisible();
  await expect(page.getByText("Account: casey")).toBeVisible();
  await expect(page.getByLabel("New password")).toBeEnabled();
  expect(await isDark(page)).toBe(true);
  expect(await canvas(page)).toBe(DARK_CANVAS);
  expect(await contrastFailures(page, { nonText: true })).toEqual([]);
});

/** Each page is measured only once its fixture content has rendered, never in a loading state. */
const audited = [
  ["admin", (page) => page.getByText("Mariner").first()],
  ["machines", (page) => page.getByText("Voyager").first()],
  ["account", (page) => page.getByRole("radiogroup", { name: "Appearance" })],
  ["queue", (page) => page.getByText("Build agent").first()],
  [
    "system",
    (page) => page.getByRole("button", { name: "Release lease" }).first(),
  ],
  ["activity", (page) => page.getByLabel("Needs attention only")],
];

for (const scheme of ["light", "dark"])
  test(`text, placeholders and focus meet WCAG AA in ${scheme}${scheme === "dark" ? ", with control boundaries and selection at 3:1" : ""}`, async ({
    page,
  }) => {
    test.setTimeout(60_000);
    // Light keeps its original control boundaries (about 1.6:1) and tonal selected segment; they
    // predate the dark appearance and are documented in the design guide, so non-text contrast is
    // enforced for dark only.
    const nonText = scheme === "dark";
    await page.setViewportSize({ width: 1440, height: 1000 });
    await page.emulateMedia({ colorScheme: scheme });
    await fixtures(page, { signedIn: false });
    await page.goto("/");
    await expect(page.getByRole("button", { name: "Sign in" })).toBeEnabled();
    const report = { login: await contrastFailures(page, { nonText }) };
    await page.unrouteAll({ behavior: "ignoreErrors" });
    await fixtures(page);
    for (const [hash, loaded] of audited) {
      await page.goto("/#" + hash);
      await page.reload();
      await expect(loaded(page)).toBeVisible();
      report[hash] = await contrastFailures(page, { nonText });
    }
    await page.goto("/#machines");
    await page.reload();
    await page.getByRole("button", { name: "Create machine" }).first().click();
    await expect(page.getByLabel("Machine name")).toBeVisible();
    report.create = await contrastFailures(page, { nonText });
    expect(
      Object.fromEntries(
        Object.entries(report).filter(([, failures]) => failures.length),
      ),
    ).toEqual({});
    await page.keyboard.press("Escape");
    // A keyboard-focused control's outline reaches 3:1 against the surface around it.
    const create = page.getByRole("button", { name: "Create machine" }).first();
    await create.focus();
    await page.keyboard.press("Shift+Tab");
    await page.keyboard.press("Tab");
    await expect(create).toHaveCSS("outline-width", "2px");
    expect(await outlineContrast(create)).toBeGreaterThanOrEqual(3);
  });

test("the non-text audit fails dark controls drawn with the earlier, too quiet values", async ({
  page,
}) => {
  await page.emulateMedia({ colorScheme: "dark" });
  await fixtures(page);
  await page.goto("/#account");
  await expect(
    page.getByRole("radiogroup", { name: "Appearance" }),
  ).toBeVisible();
  expect(await contrastFailures(page, { nonText: true })).toEqual([]);
  // Restore the values from before this fix, with transitions off so the probe reads them at once.
  await page.evaluate(() => {
    document.documentElement.setAttribute("data-appearance-switching", "");
    document.documentElement.style.setProperty("--input", "#504d49");
    document.documentElement.style.setProperty(
      "--selected-edge",
      "transparent",
    );
  });
  const failures = await contrastFailures(page, { nonText: true });
  expect(failures.some((failure) => failure.control)).toBe(true);
  expect(failures.some((failure) => failure.selected === "System")).toBe(true);
});

test("a native checkbox stays distinguishable in dark", async ({ page }) => {
  await page.emulateMedia({ colorScheme: "dark" });
  await fixtures(page);
  await page.goto("/#activity");
  const box = page.getByLabel("Needs attention only");
  await expect(box).toBeEnabled();
  // The browser draws the checkbox, so measure its rendered pixels against the canvas.
  const image = await box.screenshot({ animations: "disabled" });
  const ratio = await page.evaluate(async (bytes) => {
    const bitmap = await createImageBitmap(
      new Blob([new Uint8Array(bytes)], { type: "image/png" }),
    );
    const canvas = new OffscreenCanvas(bitmap.width, bitmap.height);
    const context = canvas.getContext("2d");
    context.drawImage(bitmap, 0, 0);
    const { data } = context.getImageData(0, 0, bitmap.width, bitmap.height);
    const luminance = (r, g, b) =>
      [r, g, b]
        .map((v) => {
          v /= 255;
          return v <= 0.03928 ? v / 12.92 : ((v + 0.055) / 1.055) ** 2.4;
        })
        .reduce((sum, v, i) => sum + v * [0.2126, 0.7152, 0.0722][i], 0);
    const page = luminance(21, 20, 19);
    let best = 1;
    for (let i = 0; i < data.length; i += 4) {
      const value = luminance(data[i], data[i + 1], data[i + 2]);
      const [high, low] = [value, page].sort((a, b) => b - a);
      best = Math.max(best, (high + 0.05) / (low + 0.05));
    }
    return best;
  }, Array.from(image));
  expect(ratio).toBeGreaterThanOrEqual(3);
});
