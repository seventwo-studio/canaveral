# Core testing

Every functional pull request adds or extends tests and the
[coverage map](../../script/core/coverage.yaml). Add the smallest test that
exercises the changed behavior and test across a boundary when the contract
crosses one. Include authorization denials, retry and recovery paths where
they apply. The test must run on every pull request on each supported
platform. The foundation daemon and store currently target Linux and macOS.

## Evidence by layer

| Layer | What it proves | Where it runs |
| --- | --- | --- |
| Unit | Pure domain invariants, parsing and validation, credential handling, and adapter limits. Use prepared IDs, inputs and timestamps. | Core foundation, Linux and macOS |
| HTTP contract | The daemon's methods and paths match OpenAPI. Every operation has live response checks for status, headers and schema. Exercise every stable error code, including injected store failures and handshake refusals. The domain contract test also checks every documented problem and event schema with representative values. | Core foundation |
| Tenant and authorization matrix | Drive the OpenAPI actor scopes through domain policy and the running router. Exercise the operator, organisation and project owners, members, viewers, keys, unrelated tenants, anonymous callers and expired or revoked credentials. Compare missing and hidden responses byte for byte. | Core foundation |
| Deterministic simulation | Run the same prepared commands against memory and SQLite with the same logical clock. Assert receipts, changes, retention, role transitions and restart invariants. Extend this layer for mesh and cluster partitions, delayed and reordered messages, and loss of a leader. | Core foundation and future package jobs |
| Multi-process integration | Start the real `canaverald` executable on loopback with an ephemeral port and isolated state. Drive it with the real CLI and prove that acknowledged writes survive kill and restart. Wait for structured readiness and verify the restarted state independently. | Core foundation |
| SDK contract generation | Check the generated OpenAPI bindings for drift and build the API reference. | Core foundation web, Linux |
| SDK and dashboard unit tests | Check SDK request and response schemas, dashboard states and interaction failures. | Core foundation web, Linux, macOS and Windows |
| SDK and browser end to end | Exercise SDK HTTP methods against the real daemon and the built dashboard on desktop and mobile in both themes. Verify watch recovery, text contrast and embedded same-origin assets. | Core foundation browser, Linux and macOS |
| Installer | Use a fake root and service manager to verify install, repair, upgrade and rollback, permissions, bootstrap credential delivery and removal. Run the daemon separately to check the contract at the service boundary. | Add with the installer |
| Model checking | Run bounded TLA+ configurations for node and lease protocols. Check invariants for fencing and forced recovery, and keep counterexamples as replayable regressions. | Core lease protocol model, Linux. Four jobs run the proof, projection, mutation and witness suites. |
| Privileged Linux | Create a disposable network namespace and verify loopback inside it. Add mesh dataplane tests in isolated namespaces and KVM smoke tests on runners where the device is usable. | Core Linux capability job |
| Hardware trials | Record real boot, guest isolation, host loss, suspend and resume, partition, failover timing and storage writer exclusion as specified in the architecture. | Explicit trials on real Linux and Apple hardware, recorded separately from CI coverage |

Standard fully virtualized `ubuntu-24.04` runners provide passwordless
`sudo` and the namespace tooling. Nested virtualization on GitHub-hosted
runners is experimental and GitHub provides no availability or stability
guarantee. The Linux capability job tries the namespace operation and reports
whether `/dev/kvm` is absent, opens read-write with runner `sudo`, or is
present but unusable. The probe records runner capabilities. A future KVM
smoke test must report an explicit skip when the device is absent and fail
when an available device cannot run the test. [GitHub-hosted runner support](https://docs.github.com/en/actions/concepts/runners/github-hosted-runners)
and [Ubuntu 24.04 runner image](https://github.com/actions/runner-images/blob/main/images/ubuntu/Ubuntu2404-Readme.md).

## Required pull request jobs

[Validate Canaveral](../../.github/workflows/validate.yaml) calls the
[core workflow](../../.github/workflows/core.yaml) on every pull request.
`ci-required` requires both `validate` and the `core` caller to succeed.
The foundation group's fixture tests and license/advisory checks keep their
30-minute bound. The Linux capability job is bounded to 5 minutes. The
`validate` job has 15 minutes, including compilation of test binaries to
list their names. The jobs run in parallel.

The lease protocol model runs proofs, projections, mutations and witnesses
in four required Linux jobs, each with a 15-minute bound. Each job
verifies the checksum of the cached TLC artifact before running its
suite.
The coverage checker lists the model checks using the same shell
dispatch as the hosted job, without starting TLC. It rejects missing
configuration files, removed checks, and checks without a coverage
mapping. The runner also rejects a configuration whose specification,
invariants or properties differ from the list pinned in `check.sh`. Mutation and witness runs assert their expected TLC result in
the runner.

Add a bounded, unconditional package job at the marker in `core.yaml`.
Use the supported runner matrix, pinned action commits and cache keys scoped
to the job, runner and dependency lockfiles. Give the workflow read-only
permissions and no secrets. Register its test command and targets in the
[checker](../../script/core/check-coverage.mjs). Continue to use the one
`ci-required` gate when adding jobs inside the reusable workflow.

## Coverage map

The checker keeps one invariant: coverage is credited to a (test, runner) pair
only from evidence that this test ran and passed on that runner in a step that
fails the job when the test fails.

A group assigns one or more capability IDs to one or more hosted proofs.
Qualified test names have the form `target::test_name`. A Rust library
target uses its crate name, and a binary target uses a `-bin` suffix.
The `-embedded` suffix selects the dashboard feature build. The job
`core/foundation` is the foundation job inside the required `core` caller.

| Capability ID | Hosted job | Example evidence |
| --- | --- | --- |
| `api:issueFirstOwnerSetup` | `core/foundation` | `http::tenant_matrix` |
| `command:RefreshOperatorSetup` | `core/foundation` | `canaveral_store::tests::operator_setup_rotation_is_durable_and_single_use` |
| `config-limit:watch_ping_seconds` | `core/foundation` | `durable::daemon_configuration_applies_transport_limits` |

The checker derives API operations, SDK methods and error codes from OpenAPI and lifecycle
states from its state schemas. It reads command and query variants, adapter
trait methods and limit fields from Rust declarations. CLI paths come from
the compiled Clap command tree. Register each new driver's or adapter's
trait declaration and each state model's canonical state source when adding
that interface. Use `feature:` for behavior that has no enumerable source.

For a contract route whose server belongs to a later package, add an
`uncovered` entry with its `api:` capability, owning `package` and `reason`.
The checker reports these entries separately from covered capabilities.
HTTP route parity checks that each one remains absent from the daemon.
When the server lands, replace the entry with checks that drive the route.

The checker builds the Rust test targets using the job's package and feature
arguments and reads their libtest inventories. It runs the registered
JavaScript tests and collects their names from Node's test events.

Vitest and Playwright suites earn credit only from the required test step
itself, on that runner, in that job run. The job's evidence step,
`node script/core/web-evidence.mjs` with an `id`, creates a fresh directory
under `$RUNNER_TEMP` and a random nonce. Each registered test step and the
per-job check step receive both as `CANAVERAL_EVIDENCE_DIR` and
`CANAVERAL_EVIDENCE_NONCE` from that step's outputs. The Vitest evidence
reporter and the Playwright safe reporter write their results there with the
nonce. Each suite runs once per nonce: before any test runs, the reporter
records an attempt under a random invocation identity and creates the suite's
start record exclusively, and it writes the result exclusively with the same
identity. No record is ever replaced or removed, so a second invocation, such
as `vitest run || vitest run` inside a package script, fails to start. The
check rejects a suite with more than one attempt or whose result and start
record name different invocations. The check reads those files and never runs
the tests again. It rejects
a file without the matching nonce, a directory inside the checkout and, on a
hosted runner, one outside `$RUNNER_TEMP`. The registry check requires the
evidence step before the test steps, the check step after them and the
evidence wiring on each of them. A Playwright test target is named
`browser-<project>`.

Only an ordinary first-attempt pass earns credit. Vitest tests marked `fails`,
skipped, todo, retried or repeated, and Playwright tests expected to fail or
skip (`test.fail`, `test.fixme`) or with more than one attempt, are reported
as skipped, which fails the check unless quarantined. The reporters record
every attempt, and configured retries above zero for a suite or an acceptance
project fail the check. A checker test also scans the web test sources for
expected-failure markers and retry settings.
Commands such as generated-client drift and embedded smoke checks can also
provide evidence through a check's `commands` when they run unconditionally
in a mandatory job. A registered test command or proof command counts only
as a whole workflow step of its own, in the registered working directory.
The step has no `if:` or `continue-on-error`, uses the default shell, `bash`
or `sh`, and its command has no lists, pipes, conditionals, substitutions,
subshells, redirections or comments. Single quotes may hold such characters
as data. A command inside a multi-line script does not count, because a
guard or `||` around it could hide its failure. The checker resolves a step's
shell and working directory from the step, then the job's `defaults.run`, then
the workflow's `defaults.run`, so an inherited `bash -n {0}` or directory is
seen. Rust tests skipped by their registered command and
skipped or TODO JavaScript tests cannot supply coverage. A
missing capability, missing test, missing or conditional job, or missing
required dependency fails validation. An entry establishes that the named
test runs. Reviewers check that its assertions prove the capability.

Record a gated feature under `uncovered` with its `capability` ID and
a `reason` explaining the missing evidence. These entries are reported
separately and do not count as hosted coverage.

Run locally from the repository root.

```sh
npm --prefix script/core ci --ignore-scripts --no-audit --no-fund
node --test script/core/check-coverage.test.mjs
node script/core/check-coverage.mjs
```

To check a web job's inventory, create the evidence directory and nonce, run
that job's install, build and test commands in the same shell, then run the
check, for example:

```sh
eval "$(node script/core/web-evidence.mjs)"
npm --prefix sdk/typescript test
npm --prefix sdk/typescript run build
npm --prefix dashboard/foundation test
node script/core/check-coverage.mjs --job core/foundation-web
```

For the browser job, run `CI=true npm --prefix dashboard/foundation run test:browser`
in that shell so the safe reporter records the results.

## Time, seeds and flakes

Use logical or injected clocks for expiry, backoff and retries. For
multi-process tests, wait for a readiness line, acknowledgement, socket
frame or other observable transition. If no event is available, poll the
specific condition with a monotonic deadline and a diagnostic on failure.
Keep retry loops, subprocess waits and network reads bounded. Use temporary
roots and OS-assigned ports. Do not retry a failed assertion to get green CI.

Print every simulation seed before running it and add a small, fixed
regression reproducing a failed seed. A seed reproduces the inputs. A
process crash scheduled relative to a real timer can still land in a
different instruction, so PR tests also park the child at explicit write
boundaries before killing it.

The [scheduled workflow](../../.github/workflows/core-soak.yaml) has a
30-minute limit per Linux or macOS runner. It repeats every store and daemon
test binary three times, runs the extended seeded crash soak and runs the
two ignored store measurements. The summary records each run's result and
seed. A measurement is diagnostic and has no shared-runner throughput gate.
Reproduce with `CANAVERAL_TEST_SEED=1729 bash script/core/repeat-tests.sh`.

The scheduled Linux lease job checks the repeated-carry safety invariant
with every independent per-tick clock-rate choice of 1 or 2, within that
model's bounds of two voters and one target. The required pull-request
suite checks the same invariant with the host fixed at the slower rate
and the controller and voters at the faster rate.
Run the scheduled check locally with `models/lease/check.sh soak`.

Fix a flaky test by finding the missing synchronization or product defect.
If a temporary quarantine is necessary, list the qualified test ID, owner,
issue and expiry date in [quarantine.yaml](../../script/core/quarantine.yaml)
and keep another passing proof for the capability. Validation prints the
inventory and rejects undeclared skips, stale entries and expired quarantines. Track investigation and restoration on the
existing issue. Scheduled measurements and intentionally longer soaks are
listed in the schedule and provide additional evidence.

### Foundation timing inventory

| Location | Current dependency | Event-driven or clock-controlled form |
| --- | --- | --- |
| HTTP connection cap | Checkpoints confirm that two accepted sockets hold their permits before a third connects. | Kept separate from header deadlines to avoid relying on idle sockets or a fixed permit-drain sleep. |
| HTTP unanswered pings and close | Bounded polling waits for stream-slot release, then reads buffered Ping and Close frames. The client stays silent until release. | Expose a slot-release event from the test listener and drive heartbeat deadlines with an injected clock. |
| HTTP idle watch budget | A 400 ms observation checks that idle streams cause no store reads. The process CPU sample is informational. | Advance a test clock past several heartbeat ticks while a transport barrier confirms each tick ran, then inspect read counts. |
| HTTP partial headers and bodies | A real incomplete request waits on EOF or 408. The two-second observer timeout bounds the test. | Keep the socket test with a generous observer deadline. Test request, body and header timer policy with paused time separately. |
| HTTP fixture clocks and authentication pacing | API expiry and rate limits read wall time. The sign-in unit test expects the fixture to stay in one window and verifies a monotonic minimum delay. | Inject time for account and source windows, use a manual pacing permit, and advance wall-time fixtures through prepared commands. |
| HTTP and daemon latency measurements | Ignored measurements use monotonic elapsed time. | Keep in benchmarks. Assert ordering and outcomes in portable tests. |
| Durable daemon readiness and cleanup | Structured listener readiness, process exit and bounded polling of status, health and credential-file removal. | Preserve explicit lifecycle events. Use a status update notification for the polling assertions if the daemon exposes one. |
| SQLite failed apply recovery | Bounded polling waits for OpenRaft to report the core stopped. | Await an OpenRaft metrics change or shutdown completion once the test observes that signal. |
| SQLite crash window sampling | Seed-derived delay follows the child's `GO` marker. Fixed crash points already park on explicit events. | Keep seeded sampling for scheduler interleavings. Convert any reproducible failure to a parked boundary test. |
| Listener accept backoff | The unit test verifies a monotonic minimum delay inside a two-second outer timeout. | Drive the retry timer with paused Tokio time and assert the retry sequence. |
| Browser dialog dismissal | Radix restores focus after the portal and focus guards disappear. | Wait for the opening control to regain focus before checking the page's Tab order. |

### Package-specific inventories

Register package-specific sources and suites in a file ending in
`.coverage.mjs` next to the checker. A registration that sets
`platformJob: true` must run `node script/core/check-coverage.mjs --job core/JOB`
after its tests. The central check verifies that the required job has both
commands. The job inventories its own tests on each runner in its matrix.
Register a command's checkout-relative `cwd` if it runs below the root.
Register Vitest and Playwright suites as `webRuns` with a `format`, the
`results` file their reporter writes, the
`jobs` that run the command, the `runners` of each job and
`platformJob: true`. The checker expands each job's matrix after `include` and
`exclude` and fails when the runners differ from the registration, so dropping
a runner cannot keep its credit. Each listed job then inventories its own
results on every runner in its matrix, so a test skipped on one platform is
never credited there from another. The per-job check is the only source of
credit for these suites. The central check verifies the job and its commands
but credits nothing, and reports these capabilities separately, so a skipped
or cancelled job earns no coverage. `foundation-web.coverage.mjs` also
derives an `sdk-method` capability for every OpenAPI operation.
Custom Rust harnesses list their executed cases with `--list --format terse`
and a `: test` suffix on each name.
On macOS, the Apple helper job inventories the built XCTest package with
`swift test list --skip-build` and uses the same filter as its test step.
Swift coverage IDs use `Target::Suite.testMethod`.
For a privileged libtest harness, gate its entry points behind a dedicated
Cargo feature and explicitly launch them in the hosted script. Register the
script as the job command, the feature build as `inventoryCommand`, and the
exact launched test names as `explicitIgnored`. Only those names count
toward that job's coverage.

Record hardware evidence outside CI in the map's `unhosted` list with a
`capability` and `reason`. These entries are excluded from coverage totals.
An ignored libtest native trial also belongs in the quarantine file's
`extended` list, with its platform job if the central inventory cannot see it.
