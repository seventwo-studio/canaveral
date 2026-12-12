# Canaveral foundation dashboard

The daemon serves `dashboard/foundation/dist/` at `/`. The dashboard uses
the same origin for `/api/v1` and its WebSocket. The browser never needs a
cross-origin asset, API or font request. Root-relative paths assume the
static files are mounted at the origin root.

From the repository root, use Node.js 24.11.0 to match the `foundation-web`
CI job. The required `foundation-web-portable` job also runs both test suites on
macOS and Windows. Build the local SDK first. Both packages have independent npm lockfiles.

```sh
npm --prefix sdk/typescript ci --ignore-scripts --no-audit --no-fund
npm --prefix sdk/typescript run check:generated
npm --prefix sdk/typescript run typecheck
npm --prefix sdk/typescript test
npm --prefix sdk/typescript run build
npm --prefix dashboard/foundation ci --ignore-scripts --no-audit --no-fund
npm --prefix dashboard/foundation run typecheck
npm --prefix dashboard/foundation test
npm --prefix dashboard/foundation run build
npm --prefix dashboard/foundation run size
```

Package the complete dashboard `dist/` directory. The production build derives `licenses.txt` from the rendered modules and bundled stylesheet assets and checks the licence allowlist. The size check enforces 512 KiB raw and 160 KiB gzip, including notices.
Production JavaScript uses the pinned Terser minifier with two compression passes.
Use `npm --prefix sdk/typescript run docs:api` to generate the separate API
reference in `sdk/typescript/build/api/`.
The dashboard's 0.9 counterparts include the ported Button, Input, Badge
and Dialog primitives (with their source licence), favicon, local Geist Mono
font, colour roles, sticky header, rail and mobile navigation dialog.
React, Radix, Vite and Tailwind match the 0.9 stack.

## Browser acceptance

Build the dashboard as above. The `foundation-browser` CI job installs Chromium
and its system dependencies through the locked Playwright on Ubuntu. The same
job runs the embedded smoke check and browser variants on macOS:

```sh
npm --prefix dashboard/foundation exec --offline -- playwright install --with-deps chromium
```

On other platforms, omit `--with-deps`. With Chromium installed, run the embedded
smoke check and the directory-backed browser suite from the repository root:

```sh
CANAVERAL_DASHBOARD_DIST="$PWD/dashboard/foundation/dist" cargo build -p canaverald --features embedded-dashboard --locked
npm --prefix dashboard/foundation run test:embedded
cargo build -p canaverald --locked
CI=1 npm --prefix dashboard/foundation run test:browser
```

The smoke check starts the daemon without a dashboard directory and checks the
production index and a hashed script, including cache, compression and security
headers. Playwright runs the desktop and mobile layouts in both themes. Each
variant gets a fresh daemon on an ephemeral loopback port. The fixture reads the
first-run credential locally and removes its temporary state on teardown.

Set `CANAVERALD_BIN` to use an alternate binary. For local design review, omit
`CI=1` and set `CANAVERAL_SHOTS_DIR` to save masked screenshots and see first-load
and watch timings. Dialogs use the current viewport. Full-page captures start
at the top with sticky navigation in document flow. In CI the reporter logs only status, timing and source
location. If `CANAVERAL_SHOTS_DIR` is set in CI, it retains the last
credential-checked screenshot for each failed variant. GitHub retains those
PNGs for three days. Traces, video and Playwright's raw diagnostics stay out of
the upload.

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

Operators can replace a pending first-owner invitation from the installation
list or organisation details. Both views use live installation updates to
remove the action when the owner accepts.

Installation links to node inventory, configuration and capacity usage, node
defaults, join-token management, and placement previews. Node state and capacity
refresh after installation watch updates. The capacity view uses one ledger
revision for the configured, reserved and free amounts. The join-token list has
a refresh action because its API does not provide a watch cursor.

Join creation reads the advertised enrolment endpoints and public control
authorities before issuing a token. The browser generates the secret, displays
the join string in a one-time copy dialog, and clears its copy when the dialog
closes. The token list shows metadata.

The operator's Control set view shows the latest report returned by the daemon.
Use “Refresh control set” to check the voters, pending membership intent and
last voter sets confirmed by enrolled hosts. The installation watch closes
the view when it reports access loss.
