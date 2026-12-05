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

The Playwright specs target `CANAVERAL_E2E_URL`. Run them only against a
disposable daemon with static files installed. Set `CANAVERAL_E2E_PASSWORD`
and either a fresh `CANAVERAL_E2E_SETUP` or `CANAVERAL_E2E_OPERATOR_ID` in the
process environment from protected inputs. The operator test leaves a disabled
test organisation. Browser tests were enumerated with `npm run test:browser --
--list`. Execution requires an installed browser plus a daemon fixture.

The active organisation's watch and focus-triggered refresh update the account
screen, with a periodic account read to discover membership changes outside
that scope. Installation health treats reports older than 60 seconds as stale
and checks freshness every 15 seconds. Tenant-managed credentials expire in
23 hours to allow for modest clock skew. The grant picker searches display names
across the candidate pages. Duplicate names are unavailable for selection until
the intended member has a distinct display name.

The operator-only diagnostics panel reads the answering node directly. Use
“Refresh diagnostics” to update uptime and local store counters.
