/** Owner PTY support is negotiated independently of provider-local shell metadata. */
export const TERMINAL_PLATFORMS = ['android', 'linux', 'macos'] as const;
export const terminalSelectors = "CASE WHEN json_valid(h.offer) THEN CASE WHEN json_type(h.offer,'$.remoteTerminal')='array' THEN json_extract(h.offer,'$.remoteTerminal') END END";
export const TERMINAL_IDLE_SECONDS = 300;
export const TERMINAL_LIFETIME_SECONDS = 3600;
export const TERMINAL_RECONNECT_SECONDS = 30;
export const TERMINALS_PER_MACHINE = 4;
export const TERMINALS_PER_HOST = 16;

export function offersTerminal(selectors: unknown, image: Record<string, unknown>): boolean {
  const advertised: unknown = typeof selectors === 'string' ? JSON.parse(selectors) : selectors;
  return Array.isArray(advertised) && advertised.includes(image.os) &&
    (image.os === 'android' ? image.mode === 'device' :
      (image.os === 'linux' || image.os === 'macos') && image.guestAccess === true && ['desktop', 'headless'].includes(String(image.mode)));
}
