export const CAPABILITY_NAMES = Object.freeze([
  "files", "terminal", "commands", "display", "input", "accessibility", "apps", "network", "lifecycle",
] as const);

export type CapabilityName = typeof CAPABILITY_NAMES[number];
