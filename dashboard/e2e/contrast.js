/** WCAG 2.2 AA text contrast for every visible text run on the page, measured against the
 * composited background behind it. Colours are resolved by the browser's own canvas, so any CSS
 * colour syntax (hex, oklch, color-mix) is measured as rendered. Text over images, terminal output
 * and inactive controls are outside the criterion and skipped. */
export async function contrastFailures(page) {
  return page.evaluate(measure, null);
}

/** Contrast of a focused element's outline against the surface around it. */
export async function outlineContrast(locator) {
  return locator.evaluate(measure);
}

function measure(outlined) {
  const context = document
    .createElement("canvas")
    .getContext("2d", { willReadFrequently: true });
  const rgba = (value) => {
    context.clearRect(0, 0, 1, 1);
    context.fillStyle = "#000";
    context.fillStyle = value;
    context.fillRect(0, 0, 1, 1);
    const [r, g, b, a] = context.getImageData(0, 0, 1, 1).data;
    return [r, g, b, a / 255];
  };
  const over = (top, bottom) => {
    const a = top[3];
    return [0, 1, 2].map((i) => top[i] * a + bottom[i] * (1 - a)).concat(1);
  };
  const luminance = ([r, g, b]) =>
    [r, g, b]
      .map((v) => {
        v /= 255;
        return v <= 0.03928 ? v / 12.92 : ((v + 0.055) / 1.055) ** 2.4;
      })
      .reduce((sum, v, i) => sum + v * [0.2126, 0.7152, 0.0722][i], 0);
  const ratio = (a, b) => {
    const [x, y] = [luminance(a), luminance(b)].sort((p, q) => q - p);
    return (x + 0.05) / (y + 0.05);
  };
  const canvas = rgba(getComputedStyle(document.body).backgroundColor);
  const root = rgba(getComputedStyle(document.documentElement).backgroundColor);
  const base = root[3] ? root : canvas[3] ? canvas : [255, 255, 255, 1];
  function background(element) {
    const layers = [];
    for (let node = element; node; node = node.parentElement) {
      const style = getComputedStyle(node);
      if (
        style.backgroundImage !== "none" &&
        !node.matches("[data-slot=native-select]")
      )
        return null;
      const colour = rgba(style.backgroundColor);
      if (colour[3]) layers.push(colour);
      if (colour[3] === 1) break;
    }
    return layers.reduceRight((below, layer) => over(layer, below), base);
  }
  function opacity(element) {
    let value = 1;
    for (let node = element; node; node = node.parentElement)
      value *= Number(getComputedStyle(node).opacity);
    return value;
  }
  if (outlined) {
    const ring = rgba(getComputedStyle(outlined).outlineColor);
    const around = background(outlined.parentElement);
    return ratio(over(ring, around), around);
  }
  const failures = [];
  const walker = document.createTreeWalker(document.body, NodeFilter.SHOW_TEXT);
  const seen = new Set();
  for (let text = walker.nextNode(); text; text = walker.nextNode()) {
    const element = text.parentElement;
    if (!element || seen.has(element) || !text.textContent.trim()) continue;
    seen.add(element);
    if (
      !element.checkVisibility({
        visibilityProperty: true,
        opacityProperty: true,
      }) ||
      element.closest(
        ".xterm, [disabled], [aria-disabled=true], :disabled, [inert], .sr-only, noscript",
      )
    )
      continue;
    const box = element.getBoundingClientRect();
    if (box.width < 1 || box.height < 1) continue;
    const style = getComputedStyle(element);
    const behind = background(element);
    if (!behind) continue;
    const colour = rgba(style.color);
    colour[3] *= opacity(element);
    const value = ratio(over(colour, behind), behind);
    const size = parseFloat(style.fontSize),
      weight = Number(style.fontWeight);
    const large = size >= 24 || (size >= 18.66 && weight >= 700);
    const needed = large ? 3 : 4.5;
    if (value + 0.005 < needed)
      failures.push({
        text: text.textContent.trim().slice(0, 60),
        ratio: Math.round(value * 100) / 100,
        needed,
        colour: style.color,
        background: `rgb(${behind.slice(0, 3).map(Math.round).join(" ")})`,
      });
  }
  return failures;
}
