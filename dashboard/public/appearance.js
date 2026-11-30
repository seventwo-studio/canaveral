// Applies the appearance stored for this browser before the first paint. The gateway's content
// security policy forbids inline scripts, so this runs as a small same-origin, render-blocking
// script. src/lib/appearance.ts keeps the page current after load; keep the two in step.
(function () {
  var choice = "system";
  try {
    var stored = window.localStorage.getItem("canaveral.appearance");
    if (stored === "light" || stored === "dark") choice = stored;
  } catch (error) {
    // Storage can be unavailable; the device setting still applies.
  }
  var dark =
    choice === "dark" ||
    (choice === "system" &&
      typeof window.matchMedia === "function" &&
      window.matchMedia("(prefers-color-scheme: dark)").matches);
  if (dark) document.documentElement.classList.add("dark");
})();
