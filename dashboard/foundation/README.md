# Canaveral foundation dashboard

The daemon serves `dashboard/foundation/dist/` at `/`. The dashboard uses
the same origin for `/api/v1` and its WebSocket. The browser never needs a
cross-origin asset, API or font request. Root-relative paths assume the
static files are mounted at the origin root.

From the repository root, build the local SDK first. Both packages have
independent npm lockfiles.

```sh
npm --prefix sdk/typescript ci --ignore-scripts --no-audit --no-fund
npm --prefix sdk/typescript run check:generated
npm --prefix sdk/typescript run typecheck
npm --prefix sdk/typescript test
npm --prefix sdk/typescript run build
npm --prefix sdk/typescript run docs:api
npm --prefix dashboard/foundation ci --ignore-scripts --no-audit --no-fund
npm --prefix dashboard/foundation run typecheck
npm --prefix dashboard/foundation test
npm --prefix dashboard/foundation run build
npm --prefix dashboard/foundation run size
```

Package the complete dashboard `dist/` directory. The production build derives `licenses.txt` from the rendered modules and bundled stylesheet assets and checks the licence allowlist. The size check enforces 512 KiB raw and 160 KiB gzip, including notices.
Reference documentation is a separate build output in `sdk/typescript/build/api/`.
The dashboard's 0.9 counterparts include the ported Button, Input, Badge
and Dialog primitives (with their source licence), favicon, local Geist Mono
font, colour roles, sticky header, rail and mobile navigation dialog.
React, Radix, Vite and Tailwind match the 0.9 stack.

## Browser acceptance

Build the dashboard as above and build the daemon from the repository root:

```sh
CARGO_BUILD_JOBS=6 cargo build -p canaverald --locked --offline
npm --prefix dashboard/foundation run test:browser
```

Playwright uses its installed Chromium revision. Each viewport and theme gets
a fresh daemon on an ephemeral loopback port, reads its local first-run
credential, and removes the daemon's temporary state during fixture teardown.
Set `CANAVERALD_BIN` to an alternate binary or `CANAVERAL_SHOTS_DIR` to save
full-page review screenshots. The suite masks password fields and the
credential confirmation. It prints first-load and watch timings without
credential material.

The dashboard accepts direct organisation and project URLs by IDs. An
unavailable scope displays the same message for missing and foreign resources.

The active organisation's watch and focus-triggered refresh update the account
screen, with a periodic account read to discover membership changes outside
that scope. Installation health treats reports older than 60 seconds as stale
and checks freshness every 15 seconds. Tenant-managed credentials expire in
23 hours to allow for modest clock skew. The grant picker searches display names
across the candidate pages. When names collide, the picker adds the first
eight characters of each membership ID.

The operator-only diagnostics panel reads the answering node directly. Use
“Refresh diagnostics” to update uptime and local store counters.

## Known design gaps

The inherited outlined cards, dashed empty boxes and generic empty-state icon
are still in place. The tonal surfaces and product illustration come later.

The installation screen remembers first-owner invitation metadata for the
current operator and browser tab. It stores the membership ID and expiry,
never the credential. The operator listing has no redemption status. The
server checks whether a replacement is still possible.
