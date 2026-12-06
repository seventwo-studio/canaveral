import { mkdir, writeFile } from "node:fs/promises";
import { join } from "node:path";
import { expect, test } from "@playwright/test";
import type { BrowserContext, Locator, Page } from "@playwright/test";

const credentialPattern = "cnv_(setup|session|key|join)_[A-Za-z0-9_-]{43}";
const hasCredential = (value: string) => new RegExp(credentialPattern).test(value);
const acceptanceSecretPattern = "cnv_(setup|session|key|join)_[A-Za-z0-9_-]+|Acceptance-[a-f0-9-]{36}";

export function audit(context: BrowserContext, origin: string, password: string, allowed: (url: URL, status: number) => boolean) {
  const unexpected: string[] = [];
  const privateValue = (value: string) => hasCredential(value) || value.includes(password) || value.includes(encodeURIComponent(password));
  const checkUrl = (raw: string) => {
    if (privateValue(raw)) unexpected.push("A credential reached a URL.");
    if (!raw.startsWith(origin + "/") && !raw.startsWith(origin.replace(/^http/, "ws") + "/")) {
      unexpected.push("A request left the loopback daemon origin.");
    }
  };
  context.on("request", request => checkUrl(request.url()));
  context.on("requestfailed", request => {
    const cancellation = request.failure()?.errorText === "net::ERR_ABORTED"
      && request.method() === "GET" && request.url().startsWith(origin + "/");
    if (!cancellation) unexpected.push("Unexpected request failure: " + request.failure()?.errorText);
  });
  context.on("response", response => {
    const url = new URL(response.url());
    if (response.status() >= 400 && !allowed(url, response.status())) {
      unexpected.push("Unexpected HTTP " + response.status() + " for " + response.request().method() + " " + (privateValue(url.pathname) ? "[redacted]" : url.pathname));
    }
  });
  context.on("page", page => {
    page.on("websocket", socket => checkUrl(socket.url()));
    page.on("pageerror", error => unexpected.push("Unexpected page exception: " + error.name));
    page.on("console", message => {
      if (privateValue(message.text())) unexpected.push("A credential reached the console.");
      if (message.type() !== "error") return;
      const status = Number(message.text().match(/server responded with a status of (\d+)/)?.[1]);
      const location = message.location().url;
      if (location && status && allowed(new URL(location), status)) return;
      unexpected.push("Unexpected browser console error.");
    });
  });
  async function watchStorage(page: Page) {
    const session = await context.newCDPSession(page);
    function inspect(storageKey: string, value: string) {
      if (privateValue(storageKey) || privateValue(value)) unexpected.push("A credential reached browser storage.");
    }
    session.on("DOMStorage.domStorageItemAdded", event => inspect(event.key, event.newValue));
    session.on("DOMStorage.domStorageItemUpdated", event => inspect(event.key, event.newValue));
    await session.send("DOMStorage.enable");
  }

  async function check() {
    for (const page of context.pages()) {
      if (page.url() === "about:blank") continue;
      const leaked = await page.evaluate(({ pattern, password }) => {
        const secret = new RegExp(pattern);
        return [localStorage, sessionStorage].some(storage => {
          for (let i = 0; i < storage.length; i++) {
            const key = storage.key(i)!;
            const entry = key + (storage.getItem(key) ?? "");
            if (secret.test(entry) || entry.includes(password)) return true;
          }
          return false;
        });
      }, { pattern: credentialPattern, password });
      expect(leaked, "No credential in browser storage").toBe(false);
    }
    expect(unexpected).toEqual([]);
  }
  return { check, watchStorage };
}

async function checkFocusOrder(page: Page, scope: Locator, trap: boolean) {
  const ordered = await scope.evaluateHandle(root => Array.from(root.querySelectorAll<HTMLElement>(
    "button, input, select, textarea, a[href], summary, [tabindex]",
  )).filter(element => element.tabIndex >= 0 && !element.matches(":disabled") && element.getClientRects().length > 0
    && getComputedStyle(element).visibility !== "hidden"
    && !element.closest('[aria-hidden="true"], [inert], [data-radix-focus-guard]')));
  const previous = await page.evaluateHandle(() => document.activeElement);
  try {
    const count = await ordered.evaluate(items => items.length);
    if (!count) return;
    await ordered.evaluate(items => items[0]!.focus());
    expect(await ordered.evaluate(items => items[0] === document.activeElement),
      "The first visible control receives focus").toBe(true);
    for (let index = 1; index < Math.min(count, 4); index++) {
      await page.keyboard.press("Tab");
      expect(await ordered.evaluate((items, index) => items[index] === document.activeElement, index),
        "Keyboard order matches visible controls").toBe(true);
    }
    if (trap) {
      await ordered.evaluate(items => items.at(-1)!.focus());
      await page.keyboard.press("Tab");
      expect(await ordered.evaluate(items => document.activeElement === items[0]), "Focus wraps inside the dialog").toBe(true);
      await page.keyboard.press("Shift+Tab");
      expect(await ordered.evaluate(items => document.activeElement === items.at(-1)), "Reverse focus wraps inside the dialog").toBe(true);
    }
  } finally {
    await previous.evaluate(element => { if (element instanceof HTMLElement) element.focus(); });
    await previous.dispose();
    await ordered.dispose();
  }
}

async function checkContrast(scope: Locator) {
  const failures = await scope.evaluate(root => {
    const canvas = document.createElement("canvas");
    canvas.width = canvas.height = 1;
    const context = canvas.getContext("2d", { willReadFrequently: true })!;
    const paint = (color: string) => {
      context.fillStyle = color;
      context.fillRect(0, 0, 1, 1);
    };
    const luminance = () => {
      const pixel = context.getImageData(0, 0, 1, 1).data;
      const channel = (offset: number) => {
        const value = pixel[offset]! / 255;
        return value <= 0.04045 ? value / 12.92 : ((value + 0.055) / 1.055) ** 2.4;
      };
      return 0.2126 * channel(0) + 0.7152 * channel(1) + 0.0722 * channel(2);
    };
    return [...root.querySelectorAll<HTMLElement>("h1,h2,h3,p,label,button,a,summary,dt")]
      .filter(element => element.getClientRects().length && !element.matches(":disabled")
        && getComputedStyle(element).visibility === "visible" && !element.closest('[aria-hidden="true"]')
        && Boolean(element.textContent?.trim()) && !element.classList.contains("sr-only"))
      .flatMap(element => {
        const styles = [];
        for (let ancestor: HTMLElement | null = element; ancestor; ancestor = ancestor.parentElement) {
          styles.push(getComputedStyle(ancestor));
        }
        paint("#fff");
        for (const style of styles.reverse()) paint(style.backgroundColor);
        const background = luminance();
        const style = getComputedStyle(element);
        paint(style.color);
        const foreground = luminance();
        const ratio = (Math.max(foreground, background) + 0.05) / (Math.min(foreground, background) + 0.05);
        const size = parseFloat(style.fontSize);
        const large = size >= 24 || (size >= 18.67 && Number(style.fontWeight) >= 700);
        // Report style data rather than text that could include an account or credential.
        return ratio < (large ? 3 : 4.5) ? [{ tag: element.tagName, color: style.color, ratio }] : [];
      });
  });
  expect(failures, "Visible headings, copy and controls meet WCAG AA text contrast").toEqual([]);
}

export async function review(page: Page, variant: string, name: string) {
  const dialog = page.getByRole("dialog");
  if (await dialog.count()) {
    // A closing dialog can still have a mounted focus scope while the next one opens.
    await expect(page.locator('[data-slot="dialog-content"]')).toHaveCount(1);
    await expect(dialog).toHaveAccessibleName(/\S/);
    const sizes = await dialog.evaluate(element => Array.from(element.querySelectorAll("label, button, select, input"))
      .filter(control => control.getClientRects().length > 0)
      .map(control => Number.parseFloat(getComputedStyle(control).fontSize)));
    expect(sizes.filter(size => size < 13 || size > 14), "Dialog control font sizes outside 13–14 px").toEqual([]);
    await checkFocusOrder(page, dialog, true);
  } else {
    await expect(page.locator("[data-radix-focus-guard]")).toHaveCount(0);
    await expect(page.getByRole("main")).toBeVisible();
    await expect(page.getByRole("heading", { level: 1 })).toHaveText(/\S/);
    await checkFocusOrder(page, page.locator("body"), false);
  }
  await checkContrast(await dialog.count() ? dialog : page.locator("body"));
  const orphanedControls = await page.evaluate(() => Array.from(document.querySelectorAll("input, select, textarea"))
    .filter((node): node is HTMLInputElement => node instanceof HTMLElement && node.getClientRects().length > 0
      && !node.closest('[aria-hidden="true"]'))
    .filter(node => !node.getAttribute("aria-label") && !node.getAttribute("aria-labelledby") && !node.labels?.length)
    .length);
  expect(orphanedControls, "Visible fields have accessible labels").toBe(0);
  expect(await page.evaluate(() => document.documentElement.scrollWidth)).toBeLessThanOrEqual(page.viewportSize()!.width);
  const output = process.env.CANAVERAL_SHOTS_DIR;
  if (output) {
    const ci = Boolean(process.env.CI);
    const containsSecret = () => page.evaluate(pattern => {
      const values = Array.from(document.querySelectorAll<HTMLInputElement | HTMLTextAreaElement>("input, textarea"),
        field => field.value);
      const secret = new RegExp(pattern);
      return [location.href, document.documentElement.outerHTML, document.body.textContent ?? "", ...values]
        .some(value => secret.test(value));
    }, acceptanceSecretPattern);
    if (ci && (page.frames().length !== 1 || await containsSecret())) return;
    const fullPage = !await dialog.count();
    const scroll = fullPage ? await page.evaluate(() => {
      const position = { top: scrollY, left: scrollX, behavior: "instant" } as const;
      window.scrollTo({ top: 0, left: 0, behavior: "instant" });
      return position;
    }) : undefined;
    const screenshot = await page.screenshot({
      fullPage, animations: "disabled", caret: "hide",
      style: fullPage ? "body header.sticky, body aside.sticky { position: static !important; }" : undefined,
      mask: [page.locator(ci ? 'input, textarea, [contenteditable], code' : 'input[type="password"], [role="dialog"] code')],
      maskColor: "#4b5563",
    }).finally(async () => {
      if (scroll) await page.evaluate(position => window.scrollTo(position), scroll);
    });
    if (ci && (page.frames().length !== 1 || await containsSecret())) return;
    const directory = join(output, variant);
    await mkdir(directory, { recursive: true });
    const suite = test.info().file.endsWith("cluster.spec.ts") ? "cluster" : "foundation";
    await writeFile(join(directory, ci ? suite + "-last-checkpoint.png" : name + ".png"), screenshot);
  }
}

const headerNames = ["content-type", "content-encoding", "cache-control", "etag", "last-modified",
  "content-security-policy", "x-content-type-options", "referrer-policy", "x-frame-options"];

export async function firstLoad(page: Page, origin: string, variant: string) {
  const wire = await page.context().newCDPSession(page);
  await wire.send("Network.enable");
  let httpResponseBytes = 0;
  wire.on("Network.loadingFinished", event => { httpResponseBytes += event.encodedDataLength; });
  const resources: { path: string; headers: Record<string, string> }[] = [];
  page.on("response", response => {
    const { pathname } = new URL(response.url());
    if (pathname === "/" || pathname.startsWith("/assets/") || pathname === "/appearance.js") {
      const headers = response.headers();
      resources.push({ path: pathname, headers: Object.fromEntries(headerNames.flatMap(name =>
        headers[name] == null ? [] : [[name, headers[name]!]],
      )) });
    }
  });
  await page.goto(origin);
  await expect(page.getByRole("button", { name: "Sign in", exact: true })).toBeEnabled();
  const measured = await page.evaluate(async () => {
    const interactiveMs = Math.round(performance.now());
    await document.fonts.ready;
    const entries = [
      ...performance.getEntriesByType("navigation"), ...performance.getEntriesByType("resource"),
    ] as PerformanceResourceTiming[];
    return {
      interactiveMs,
      entries: entries.map(entry => ({
        path: /cnv_(setup|session|key|join)_[A-Za-z0-9_-]{43}/.test(entry.name) ? "[redacted]" : new URL(entry.name).pathname,
        transfer: entry.transferSize, encoded: entry.encodedBodySize, decoded: entry.decodedBodySize,
      })),
    };
  });
  await wire.detach();
  const csp = resources.find(asset => asset.path === "/")?.headers["content-security-policy"];
  expect(csp, "Daemon enforces the dashboard CSP").toContain("style-src-attr 'none'");
  const script = resources.find(asset => /^\/assets\/.*\.js$/.test(asset.path));
  let conditionalStatus: number | undefined;
  const etag = script?.headers.etag;
  const lastModified = script?.headers["last-modified"];
  if (script && (etag || lastModified)) {
    const headers: Record<string, string> = etag ? { "If-None-Match": etag } : { "If-Modified-Since": lastModified! };
    const conditional = await page.request.get(origin + script.path, { headers });
    conditionalStatus = conditional.status();
    await conditional.dispose();
  }
  const totals = measured.entries.reduce((size, entry) => ({
    transfer: size.transfer + entry.transfer,
    encoded: size.encoded + entry.encoded,
    decoded: size.decoded + entry.decoded,
  }), { transfer: 0, encoded: 0, decoded: 0 });
  console.log("CANAVERAL_MEASUREMENT " + JSON.stringify({ variant, interactiveMs: measured.interactiveMs,
    httpResponseBytes, totals, entries: measured.entries, conditionalStatus, headers: resources }));
}
