import { once } from "node:events";
import { GuestAccess } from "../../../src/guest/access.ts";
import { createGuestServer } from "../../../src/guest/server.ts";
import type { GuestServerServices } from "../../../src/guest/server.ts";

export async function guestFixture(services: GuestServerServices) {
  const credential = "guest-fixture".repeat(4);
  const server = createGuestServer({ mode: "desktop", token: credential, services });
  server.listen(0, "127.0.0.1");
  try { await once(server, "listening"); }
  catch (error) { await services.close?.(); throw error; }
  const address = server.address();
  if (!address || typeof address === "string") throw new Error("Missing guest test listener.");
  const guest = new GuestAccess(async () => ({ port: address.port, credential, authorized: () => true, async close() {} }));
  return {
    guest,
    async close() {
      server.closeAllConnections();
      await new Promise<void>(resolve => server.close(() => resolve()));
      await guest.close();
      await services.close?.();
    },
  };
}
