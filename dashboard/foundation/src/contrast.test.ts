// @vitest-environment node
import { readFileSync } from "node:fs";
import { expect, it } from "vitest";

const css = readFileSync(new URL("./style.css", import.meta.url), "utf8");
const tokens = (declarations = "") => Object.fromEntries([...declarations.matchAll(/--([\w-]+):\s*(#[\da-f]{6});/gi)]
  .map(([, name, value]) => [name!, value!]));
const light = tokens(css.match(/^:root \{([^}]+)}/m)?.[1]);
const dark = { ...light, ...tokens(css.match(/^:root\.dark \{([^}]+)}/m)?.[1]) };
const increased = tokens(css.match(/@media \(prefers-contrast: more\)\s*\{\s*:root\.dark\s*\{([^}]+)}/)?.[1]);

function luminance(hex: string) {
  const values = [1, 3, 5].map(offset => parseInt(hex.slice(offset, offset + 2), 16) / 255)
    .map(value => value <= 0.04045 ? value / 12.92 : ((value + 0.055) / 1.055) ** 2.4);
  return values[0]! * 0.2126 + values[1]! * 0.7152 + values[2]! * 0.0722;
}

function contrast(a: string, b: string) {
  const [low, high] = [luminance(a), luminance(b)].sort((x, y) => x - y);
  return (high! + 0.05) / (low! + 0.05);
}

it("keeps light and dark control boundaries and focus rings at least 3:1", () => {
  expect(light.input).toBe("#858585");
  for (const palette of [light, dark, { ...dark, ...increased }]) {
    const surfaces = ["background", "card", "sheet", "popover", "sidebar"];
    for (const surface of surfaces) {
      const background = palette[surface] ?? palette.background!;
      expect(contrast(palette.input!, background)).toBeGreaterThanOrEqual(3);
      expect(contrast(palette.ring!, background)).toBeGreaterThanOrEqual(3);
    }
  }
});

it("restores the dark increased-contrast overrides and readable text", () => {
  expect(Object.keys(increased).sort()).toEqual(["border", "input", "muted-foreground", "selected-edge"]);
  expect(contrast(increased.input!, dark.popover!)).toBeGreaterThan(contrast(dark.input!, dark.popover!));
  expect(contrast(increased["muted-foreground"]!, dark.card!)).toBeGreaterThanOrEqual(4.5);
});

it("reserves the heading focus ring for focus-visible and enlarges mobile actions", () => {
  expect(css).toMatch(/:is\(h1, h2\)\[tabindex\]:focus\s*\{\s*outline:\s*none/);
  expect(css).toMatch(/:is\(h1, h2\)\[tabindex\]:focus-visible\s*\{\s*outline:\s*2px/);
  expect(css).toMatch(/@media \(width < 48rem\)[\s\S]*?button, select[^\n]*min-height:\s*44px/);
});
