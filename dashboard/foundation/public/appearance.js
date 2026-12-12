const systemAppearance = matchMedia("(prefers-color-scheme: dark)");
function applySystemAppearance() {
  document.documentElement.classList.toggle("dark", systemAppearance.matches);
  document.documentElement.classList.toggle("light", !systemAppearance.matches);
}
applySystemAppearance();
systemAppearance.addEventListener("change", applySystemAppearance);
