/** WCAG 2.2 AA contrast for the page as rendered. Colours are resolved by the browser's own canvas,
 * so any CSS colour syntax (hex, oklch, color-mix) is measured as painted.
 *
 * Always checked: every visible text run (4.5:1, or 3:1 when large) and every placeholder (4.5:1)
 * against the composited background behind it. With `nonText`, also the boundary of each input,
 * select and textarea against the surface around it, and the indicator of each selected segment or
 * radio option against its track (3:1, WCAG 1.4.11).
 *
 * Outside the criterion and skipped: text over images, inactive (disabled) controls, which WCAG
 * exempts, and terminal output, whose colours the remote program chooses. Native checkboxes are
 * drawn by the browser and are measured from pixels in the spec instead. */
export async function contrastFailures(page, { nonText = false } = {}) {
  // Wait for finite transitions and animations without waiting on looping indicators.
  await page.waitForFunction(() =>
    document
      .getAnimations()
      .every(
        (animation) =>
          (!animation.pending && animation.playState !== "running") ||
          !Number.isFinite(animation.effect?.getComputedTiming().endTime),
      ),
  );
  return page.evaluate(measure, { nonText });
}

/** Contrast of a focused element's outline against the surface around it. */
export async function outlineContrast(locator) {
  return locator.evaluate(measure);
}

function measure(target) {
  const outlined = target instanceof Element ? target : null;
  const nonText = !outlined && Boolean(target?.nonText);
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
  const inactive = "[disabled], [aria-disabled=true], :disabled, [inert]";
  const shown = (element) =>
    element.checkVisibility({
      visibilityProperty: true,
      opacityProperty: true,
    }) && !element.closest(inactive);
  const label = (element) =>
    element.getAttribute("aria-label") ||
    element.getAttribute("placeholder") ||
    element.textContent.trim().slice(0, 40) ||
    element.outerHTML.slice(0, 60);
  const fields =
    "input:not([type=checkbox], [type=radio], [type=hidden], [type=file], [type=range]), textarea";
  for (const element of document.querySelectorAll(fields)) {
    if (!shown(element) || !element.placeholder || element.value) continue;
    const behind = background(element);
    if (!behind) continue;
    const colour = rgba(getComputedStyle(element, "::placeholder").color);
    const value = ratio(over(colour, behind), behind);
    if (value + 0.005 < 4.5)
      failures.push({
        placeholder: element.placeholder,
        ratio: Math.round(value * 100) / 100,
        needed: 4.5,
      });
  }
  if (!nonText) return failures;
  // The visible edge of a control: its border where it has one, otherwise its fill, and any inset
  // or outer box-shadow edge, whichever stands out most from the surface around it.
  function edge(element, around) {
    const style = getComputedStyle(element);
    const candidates = [rgba(style.backgroundColor)];
    if (parseFloat(style.borderTopWidth) > 0)
      candidates.push(rgba(style.borderTopColor));
    for (const match of style.boxShadow.matchAll(
      /(rgba?|oklch|oklab|color|hsla?|lab|lch)\([^)]*\)/g,
    ))
      candidates.push(rgba(match[0]));
    return Math.max(
      ...candidates.map((colour) => ratio(over(colour, around), around)),
    );
  }
  const controls = [
    ...document.querySelectorAll(
      fields + ", select, [data-slot=select-trigger], [data-slot=input-group]",
    ),
  ].filter((element) => !element.matches("[data-slot=input-group-control]"));
  for (const element of controls) {
    if (!shown(element)) continue;
    // Radix keeps a visually hidden native select for form submission; it is not a control anyone sees.
    const box = element.getBoundingClientRect();
    if (
      box.width < 8 ||
      box.height < 8 ||
      element.closest("[aria-hidden=true]")
    )
      continue;
    const around = background(element.parentElement);
    if (!around) continue;
    const value = edge(element, around);
    if (value + 0.005 < 3)
      failures.push({
        control: label(element),
        ratio: Math.round(value * 100) / 100,
        needed: 3,
      });
  }
  const selected = document.querySelectorAll(
    "[role=radiogroup] [role=radio][aria-checked=true], [data-slot=toggle-group] [data-state=on], [role=group] > [aria-pressed=true]",
  );
  for (const element of selected) {
    if (!shown(element)) continue;
    const track = background(element.parentElement);
    if (!track) continue;
    const value = edge(element, track);
    if (value + 0.005 < 3)
      failures.push({
        selected: label(element),
        ratio: Math.round(value * 100) / 100,
        needed: 3,
      });
  }
  return failures;
}
