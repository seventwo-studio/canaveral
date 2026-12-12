# Core testing

Every functional pull request adds or extends tests and the
[coverage map](../../script/core/coverage.yaml). Add the smallest test that
exercises the changed behavior and test across a boundary when the contract
crosses one. Include authorization denials, retry and recovery paths where
they apply. The test must run on each supported platform in full validation
and on every pull request whose merge tree changes its inputs; most jobs run
on every ready pull request (see [ready pull requests](#ready-pull-requests)).
The foundation daemon and store currently target Linux and macOS.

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
| Installer | Use a fake root and service manager to verify install, repair, upgrade and rollback, permissions, bootstrap credential delivery and removal. Run the daemon separately to check the contract at the service boundary. | Core installer on Linux and macOS. Windows runs CLI feature gating and unsupported-platform checks. |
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

The [Linux rehearsal lab](lab.md) runs privileged Linux suites in disposable
Lima guests on Apple silicon, including nested KVM when available.

## Required pull request jobs

[Validate Canaveral](../../.github/workflows/validate.yaml) calls the
[core workflow](../../.github/workflows/core.yaml) on every pull request.
`ci-required` requires both `validate` and the `core` caller to succeed.
On Linux and macOS, `core/foundation` tests the domain, store and default
daemon and checks licenses and advisories. In parallel,
`core/foundation-embedded` lints and tests the daemon with the embedded
dashboard fixture. Both jobs build their own test agent because the HTTP
tests expect it beside the test binaries. Both are required on ready PRs
and merge groups. Drafts select them from the same source areas.
The Linux capability job is bounded to 5 minutes. The
`validate` job has 15 minutes, including compilation of test binaries to
list their names. The jobs run in parallel.

The lease protocol model runs proofs, projections, mutations and witnesses
in four required Linux jobs, each with a 15-minute bound. Each job
uses a commit-keyed TLC cache. On a cache miss the runner verifies the
pinned source archive checksum and builds TLC before running its suite.
The coverage checker lists the model checks using the same shell
dispatch as the hosted job, without starting TLC. It rejects missing
configuration files, removed checks, and checks without a coverage
mapping. The runner also rejects a configuration whose specification,
invariants or properties differ from the list pinned in `check.sh`. Mutation and witness runs assert their expected TLC result in
the runner.

Add a bounded package job at the marker in `core.yaml`. Its only condition is
the planner flag, `inputs.jobs == '' || fromJSON(inputs.jobs)['JOB'] == true`,
and it needs a row in [`ci-areas.json`](../../script/core/ci-areas.json) that
names the areas it reads.
Use the supported runner matrix, pinned action commits and cache keys scoped
to the job, runner and dependency lockfiles. Give the workflow read-only
permissions and no secrets. Register its test command and targets in the
[checker](../../script/core/check-coverage.mjs). Continue to use the one
`ci-required` gate when adding jobs inside the reusable workflow.

## Coverage map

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
the tests again. It rejects a file without the matching nonce, a directory
inside the checkout and, on a hosted runner, one outside `$RUNNER_TEMP`. The
registry check requires the evidence step before the test steps, the check
step after them and the evidence wiring on each of them. A Playwright test
target is named `browser-<project>`.

Only an ordinary first-attempt pass earns credit. Vitest tests marked `fails`,
skipped, todo, retried or repeated, and Playwright tests expected to fail or
skip (`test.fail`, `test.fixme`) or with more than one attempt, are reported
as skipped, which fails the check unless quarantined. The reporters record
every attempt, and configured retries above zero for a suite or an acceptance
project fail the check. A checker test also scans the web test sources for
expected-failure markers and retry settings. Commands such as
generated-client drift and embedded smoke checks can also provide evidence
through a check's `commands` when they run unconditionally in a mandatory job.

Rust tests skipped by their registered command and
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
node --test script/core/check-coverage.test.mjs script/core/workflow-startup.test.mjs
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

Paused Tokio time advances only while the runtime is idle. Poll under paused
time with a sleep, never a `yield_now` loop: the loop keeps the runtime busy,
so no timer fires, including the timeout meant to bound it. A long seeded
simulation on paused time also needs a wall-clock bound that reports the seed
and its last progress, as the replication membership liveness test has.

Print every simulation seed before running it and add a small, fixed
regression reproducing a failed seed. A seed reproduces the inputs. A
process crash scheduled relative to a real timer can still land in a
different instruction, so PR tests also park the child at explicit write
boundaries before killing it.

The [scheduled workflow](../../.github/workflows/core-soak.yaml) has a
30-minute limit per Linux or macOS runner. It repeats every store and daemon
test binary three times, runs the extended crash and replication schedules,
and runs the two ignored store measurements. The summary records each run's result and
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
`results` file their reporter writes, the `jobs` that run the command and
`platformJob: true`, and list each job's exact runners in the file's
`runners` export. Each listed job then inventories its own results on every
runner in its matrix, so a test skipped on one platform is never credited
there from another. The per-job check is the only source of credit for these
suites. The central check verifies the job and its commands but credits
nothing, and reports these capabilities separately, so a skipped or cancelled
job earns no coverage. `foundation-web.coverage.mjs` also derives an
`sdk-method` capability for every OpenAPI operation. Until the SDK wraps an
operation, record it under `uncovered` with `package: sdk/typescript` and a
reason.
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

Installer errors, platforms, operations, phases, result variants and the
`Host` and `FixtureDaemon` trait methods are derived from the Rust
declarations in [installer.coverage.mjs](../../script/core/installer.coverage.mjs).
Installer flags come from the compiled Clap tree that the foundation run
reports. The `core/installer` job runs on Linux and macOS and
`core/installer-windows` checks feature gating and the unsupported-platform
errors. Each ends with its own `--job` inventory, so every test mapped to it
must run on each runner in its matrix. Real service-manager changes are
listed under `unhosted`.

## Required CI and draft feedback

Merge queue groups, pushes to main, release validation, nightly validation and
`ci:full` runs execute the full required set on GitHub's checkout for the event.
Required job conditions bypass the planner on these runs. The gate requires job
success, the completion proofs of reusable workflows and the coverage proof. Remote TLS remains an
operator-requested dispatch check.

### Ready pull requests

A ready pull request runs every required job except the ready-scoped jobs
listed in `readyScoped` in `script/core/ci-gate.mjs`, and omits one of those
only when GitHub's merge commit leaves every input in its areas unchanged
against the base it merged onto:

| Ready-scoped job | What it reads | Why its closure is complete |
| --- | --- | --- |
| `browser-vm-image` | `tools/browser-image/`, the browser runtime sources and coordination manifests | Build-only disk image. Its guest boot is dispatch-only. |
| `native-compile` (Linux, macOS) | `VirtualMachines/`, `tools/macos-image/`, coordination and the native build scripts | Build, packaging and a filtered Swift unit test lane. Its scripts and their discovered reads are in the `swift`, `typescript` and `sdk` areas. |
| `container-images` | The Dockerfile stages behind the `orchestrator` and `dashboard` targets | Build-only, cache-only image build. Every file those stages copy selects it. |
| `core/lease-proofs`, `-projection`, `-mutations`, `-witnesses` | `models/lease/` and a checksum-pinned upstream TLC source archive | `check.sh` runs the model checks from `models/lease/` and builds TLC on a cache miss. |

Everything else runs on every ready pull request: formatting, lint, the
boundary and dependency checks, the coverage audit and tooling regressions in
`validate`, `workflow-lint`, every Rust, TypeScript and conformance suite,
every other core job, the freshness check and the gate.

Change detection plans the ready run from the merge commit it checked out. It
requires that commit to be the event's `GITHUB_SHA`, with two parents of which
the second is the event's head, and it compares that tree with its first
parent, so the scope is the exact merge tree against the tested base. The
event's `base.sha` is not used: GitHub remakes the merge commit when the base
moves, and on 2026-12-10 run 48636343415 reported base `7d57a79a` for a merge
commit made on `125f38a2`. The gate compares that first parent with the live
base tip and checks for a merge queue if the base has moved. It reads no earlier
run: no draft proof, checkpoint or carried job stands in for a job. A fork, the
`ci:full` label, a rerun, an unverified merge checkout and any change the
planner cannot classify select every job, as on a draft: a workflow or anything
under `.github/`, the planner, the gate, the area map, the coverage checker, an
unknown path or an undeclared input edge.

The gate accepts a skipped ready-scoped job only on a ready pull request
(`BASE_CHECK`) whose plan lists it as omitted for the merge commit the gate is
running on. A plan for another commit, a draft plan, a job outside the list or
a job that ran and failed is reported as a failure. The tooling suite checks
that each ready-scoped job's scripts, the Dockerfile stages it builds and the
lease runner stay inside its areas.

Omitted jobs run again on the push to `main` after the merge. Without a merge
queue, a ready-scoped job whose inputs the scanner cannot see can therefore
first fail on `main`. Adding a job to `readyScoped` is a policy change and
needs the same evidence.

Draft pull requests post a check named `ci-draft`. A passing draft check cannot
satisfy `ci-required`. Marking a PR ready triggers full CI without a push.
The same check on an older base cannot authorize merging against a newer one.

Adding the `ci:full` label starts a full run in every state. On a draft it
starts a run whose planner selects every job, and every later push to the
draft runs every job while the label stays. That run still reports
`ci-draft`. On a ready PR it starts a new full run for the current head and
cancels the one in progress; that run reports `ci-required`. Removing the
label does not schedule another check.

On a ready pull request, adding any other label or editing the title or body
changes no validation input. That run uses its own concurrency group, so it never
cancels the full run for the same head, and it skips every job. GitHub still
gives it a new check suite for the head commit, and it reads the required
check only from the newest suite of this workflow. A `ci-required` in the
full run's older suite no longer counts. PR #217 could not enter the merge
queue after a body edit landed one second after a push, and PR #221 after an
edit made 42 seconds after its full run had passed. So the run is titled
`Carry forward ci-required (unchanged input)` and its gate reports
`ci-required` with the conclusion of the newest full run of the same pull
request against its current base for the same head.

Every full ready pull request run's gate uploads a `ci-required-proof`
artifact, pass or fail. It records the pull request number, base branch, base
and head commits, run and attempt. The carried gate considers only runs from
the same head repository and branch. It takes the proof, not GitHub's
`pull_requests` list on the run, as the record of whose run it is. That list
is computed live from the open pull requests that share the head, so it names
a stacked pull request's run as this pull request's run, shows an old-base
run under the current base, and is empty once a same-branch pull request
closes. A run whose proof names another pull request or an earlier base is
passed over. A full run without a readable proof, such as one from before
proofs or one past the artifact's 30-day retention, fails closed until a push
or `ci:full` starts a new full run.

The carried gate waits for any run still in progress. A finished run counts
as a full run by its jobs, since every full run runs `validate`. A finished
run with no jobs fails closed, unless it is titled as a carried run that a
newer edit replaced while it was pending; a spoofed title then only passes it
over to an older run, which still needs its own proof. The gate waits up to two
hours, polling once a minute, and allows three polls for GitHub to list a new
run. It fails if there is no full run, if that run's `ci-required` did not
pass, if it reported only `ci-draft`, or if the head moves. After re-running a
failed full run, re-run the carried run's `ci-required` job too, or edit the
PR again: only the newest suite counts. The reverse also holds: a carried
success stays in the newest suite if the full run is later re-run and fails.
Re-run the carried run then as well. The `merge_group` run validates the
change again before it merges.
Changing the base branch is an input change and runs the full set.

A ready pull request's run tests GitHub's merge commit of the head into the
base tip at the time of the event. After every job has finished, the gate
re-reads the pull request and its base branch with `pull-requests: read`.
Nightly and release validation call this workflow, so their calling jobs grant
`contents: read`, `actions: read` and `pull-requests: read`: GitHub refuses
to start a called workflow that requests a permission its caller did not
grant. The tooling suite checks every caller of every local reusable workflow,
at every depth, against the permissions the callee requests.
The gate fails if the head has moved, if the PR now targets another branch,
or if it cannot re-read the tested merge commit, pull request or base tip
after two retries. If the base has moved, the gate reads the target branch's
active rules with the same token and retries. A confirmed merge queue lets
the ready run pass the base freshness check because the full `merge_group`
run validates against the current base. If the queue is absent or the rule
lookup fails, the base-moved error still applies. Re-running the job re-reads
the base but keeps the old merge commit. To test the current base, push,
update the branch, or close and reopen the PR. A base move after the gate
finishes is covered by the repository's up-to-date rule or merge queue.

Each required job and each job inside a reusable workflow it calls must keep
every step. `continue-on-error` is rejected at job and step level. A step may
carry only a condition listed in `stepConditions` in `script/core/ci-gate.mjs`:
a platform branch of a matrix, once-per-group work, or an operator-requested
extra. A failure-only artifact upload is the one exception. Jobs inside a
reusable workflow carry no condition. A top-level job that calls a reusable
workflow must be listed in `proofJobs`. The called workflow has one job, and
that job ends with a `proof` step. Its `completed` output is the workflow's
output, and the gate requires it. The tooling suite enforces these rules on
the checked-in workflows.

Draft detection compares the tested synthetic merge tree with the current PR
base. The area map and Cargo graph select jobs affected by that comparison.
The draft check lists the jobs that ran, the earlier successes it reused,
and the jobs it skipped as unaffected by the PR. Unclassified changes
select the full set, and so does a change to any workflow or anything else
under `.github/`, to the planner, the gate, the area map or the coverage
checker (`script/core/check-coverage.mjs`). A change to a package inventory
(`*.coverage.mjs`) or to the checker's tests selects the jobs that run the
inventory.

A job is selected by its areas, so its areas must cover every file its
commands read. The coverage check enforces this for commands that read a
whole workspace or a glob of files, in workflow steps, in the jobs of a called
workflow and in the `RUN` lines of the Dockerfile a job builds:

- A Cargo command without a package list reads every workspace member. Its
  job needs an area whose Cargo selector is the workspace minus at most the
  packages the command excludes. `cargo fmt --all --check` runs in the
  `validate` job, which runs on every event.
- A Cargo command with `-p` needs an area that covers each named package.
- `cargo deny` reads the whole dependency graph. Its job needs an area in
  `workspaceGraph`, and any change to `Cargo.lock`, the root `Cargo.toml` or
  a crate manifest selects those areas.
- A `node --test` glob, including one in a root npm script, reads every file
  it matches. Each match must be in an area of the job or be unclassified,
  which selects the full set.

The check also follows what a job runs, and fails closed: it reads a fixed
set of forms and reports everything else.

- In shell text (a step, a followed shell script, an npm script, `bash -c`
  code or a here-document fed to `bash`), every command's program must be a
  literal. `cd` to a literal relative path moves the working directory, and
  a step's `working-directory` is its starting point. `node`, `tsx`,
  `bash`, `sh`, `source` and a program given by path run a script, which
  must resolve to a tracked file; it is followed from the caller's working
  directory. `npm run`, `npm test` and installs without `--ignore-scripts`
  expand the scripts of the package in the working directory, or the one
  `--prefix` names, with their `pre` and `post` scripts, and run them in
  that package's directory. `npx`, `env`, `exec`, `sudo`, `timeout` and
  similar wrappers run their operand. Case patterns, conditionals, arithmetic
  and here-document bodies run nothing.
- In a followed JavaScript or TypeScript file, and in `node -e` code, every
  use of a `child_process` function must be a direct call. Its program must
  be a string literal or `process.execPath`, its arguments an array literal
  and its `cwd`, if any, a literal; a file beside the script may be named as
  `new URL('<path>', import.meta.url)`, its `pathname`, or
  `fileURLToPath` of it. The call is then read as the command it runs, with
  computed array elements as unknown words: `node` with a literal script and
  computed script arguments is followed, a computed script is not. Any call
  `f('cargo', [...])` and any string that starts with `cargo ` is read as a
  Cargo command, whatever `f` is.

The check reports a script it cannot resolve to a tracked file, a script run
from a working directory it cannot resolve, a program that is not a literal
(`"$tool"`, `"${command[@]}"`, `eval`), a Cargo command with a computed
package or subcommand, and a `child_process` function passed as a value,
aliased other than by `promisify` or loaded any other way. Nested code (`bash -c`,
a here-document fed to a shell, a followed script) starts in its caller's
working directory, so after a `cd` the check cannot resolve, a relative script
it runs is reported too. A job that runs on
every event needs no area and is not checked.

A file whose unread forms are known to stay within some areas is declared in
`opaqueScripts` of `script/core/ci-areas.json`, with those areas and the
reason, which states what the unread commands start. The check then accepts
that file's unread forms but still reads its literal ones, and every job that
runs the file must have each declared area. A declaration must name a tracked
file and a nonempty list of known areas, give a reason, and cover at least one
unread form; a stale one fails. A script that tests one crate therefore needs a
Cargo area for that crate in its job: `fixtures/migration/verify_lease_guard.mjs`
runs `cargo test -p canaveral-execution-core`, so `legacy-validation` has the
`lease-guard` area, and an edit to that crate or its dependencies selects the
job. The coverage checker (`script/core/check-coverage.mjs`) is not followed;
the registry check proves that each Cargo command its inventory runs is a step
of the same job. Relative imports are not followed, nor are test runners other
than `node --test` (vitest, playwright), nor code that `trap` or `xargs`
runs. Reads other than Cargo inside called scripts rely on the input scanner
below and on the area map.

Only drafts from a branch of this repository are scoped. A draft from a fork
runs the full set, so the plan does not depend on the fork's files or on
artifacts its earlier runs uploaded. Every event other than `pull_request`,
including `pull_request_target`, runs the full set, and the coverage check
rejects any workflow that runs on `pull_request_target` or `workflow_run`.
The full gate requires a result for every core job in the area map, so a core
job cannot pass by being missing from the reusable workflow's results.

The detector reads prior run and checkpoint artifacts with `actions: read`.
For each job, the fingerprint includes its ID and base, Git object hashes
for its declared input paths, the workflow subtree, and the planner and
coverage maps. Affected jobs need a matching successful proof to skip.
An earlier job that failed, was cancelled, or now has different inputs
must run again. A history API error, malformed receipt, or unverified merge
checkout runs every job. Symlinks and submodules cannot supply input proof.

The tooling suite scans every tracked Rust, JavaScript, TypeScript, shell
and Swift source, every workflow, the Dockerfile, and every `package.json`.
It skips `script/core/`, whose files are either policy that selects the full
set or registered in an area, and the generated
dashboard bundle in `canaveral/web/`. In Rust it reads `include!`,
`include_str!`, `include_bytes!`, `#[path]`, `cargo:rerun-if-changed` and
`.join("../…")` literals. In every other file it reads string or bare-word
literals that name an existing tracked file by a path containing `/`, either
from the repository root or relative to the reading file. An edge between two
files of the same crate or top-level directory is not recorded.
`script/core/ci-areas.json` records discovered shared paths. An undeclared
edge fails the tooling suite and widens draft selection. Shared inputs reach
their declared area and the jobs of any discovered readers. Unclassified
inputs in the merge tree contribute to every draft fingerprint.

The scanner does not see paths assembled at run time. That includes template
strings, `join` or `concat!` of separate segments, `env!("CARGO_MANIFEST_DIR")`
prefixes, a bare file name without a directory, and directories or globs such
as a Dockerfile `COPY dir/`. It also misses generated files and network or
package-registry inputs. A file read only that way does not affect a draft's
scope or proofs until it is declared in `sharedInputs` or in an area. Full
validation does not use the scanner. On a ready pull request this limit
reaches only the ready-scoped jobs, which run again on `main` after the merge.

When adding a top-level required job, update `ci-required.needs` and
`requiredJobs` in `script/core/ci-gate.mjs`. A scoped job must use the
planner condition only on drafts and run in full validation; a ready-scoped
job also follows it on ready pull requests. Every job needs
a row in `script/core/ci-areas.json`; the coverage check fails for a job
without one. Only change detection, the `core` caller, `validate`,
`workflow-lint` and the operator-requested remote TLS check are exempt. For a
job in `core.yaml`, use the empty `jobs` input to select it in full
validation and register its draft area. A core job that has not landed yet can
be registered in `optionalJobs`. Register each capability proof in the coverage
map and run the core tooling tests before pushing.

### What the required check establishes

On a pull request, GitHub runs `validate.yaml`, the reusable workflows it
calls, the planner, the gate (`script/core/ci-gate.mjs`) and the coverage
checker from the pull request's own merge commit. A pull request that edits
them therefore defines its own gate. It can drop a job, weaken a check or make
the gate exit successfully, and it still posts a green `ci-required`. That was
already true of the workflow file before draft scoping, and nothing a pull
request changes can alter it.

A green `ci-required` therefore establishes that the candidate passed the gate
as the candidate defines it. When the pull request leaves `.github/` and the
gate tooling in `script/core/` unchanged, that definition is the one on the
base branch. It does not establish that a pull request which edits them
passed the base branch's requirements, and the gate is not a trust boundary
on its own.

Inside the repository, these rules limit the exposure without making the gate
trusted:

- Merge queue groups and pushes to `main` always run every required job,
  whatever the change. Ready pull requests run every job except the
  ready-scoped jobs their merge tree leaves unchanged. On a draft or a ready
  pull request, any change under
  `.github/`, to the planner, the gate, the area map or the coverage checker
  selects the full suite. The planner tests cover each of these paths. A
  candidate can still rewrite these rules for its own run.
- Such a change should receive review from a code owner who reads the
  workflow and gate diff, not only the check result. `.github/CODEOWNERS`
  lists these paths, but nothing enforces that review yet; see below.

Protecting the gate needs a repository or organization ruleset that requires
a workflow from the default branch (a protected source), so that a pull
request cannot replace the workflow or the gate it runs. That is an owner
action in repository settings. It is not configured here.

### Repository settings this depends on

- Apply active protection to the default branch and other merge targets.
  Require a pull request, block direct pushes and force pushes, and avoid
  administrator or automation bypass for this gate.
- Require review from Code Owners for `.github/workflows/**`,
  `.github/actions/**`, `script/core/**` and the CODEOWNERS file itself.
  Include the root Cargo and npm manifests and lockfiles, toolchain pins, and
  license policy. [`.github/CODEOWNERS`](../../.github/CODEOWNERS) sets
  owners for those paths and for the runtime qualification inputs. The file
  alone enforces nothing: GitHub requires these reviews only when the target
  branch's protection or ruleset turns on "Require review from Code Owners",
  and that setting is not enabled yet. Dismiss stale approvals when code
  changes and require approval of the most recent reviewable push from
  someone other than its author.
- To make the gate a trust boundary, use an organization or repository
  ruleset that requires a full validation workflow from the default branch or
  another protected source outside the candidate branch. That workflow and its
  gate must come from the protected source and use the candidate tree only as
  test input. It must not import the candidate's planner, gate implementation
  or policy to decide what must pass. This is not configured. Until it is,
  require the exact `ci-required` check from GitHub Actions and rely on
  code-owner review for changes to the gate's own files.
- Either require branches to be up to date before merging or require the merge
  queue with full validation on `merge_group`. An older green check must not
  satisfy a check for a new merge base. The gate re-reads the base only while
  it runs; this rule covers a base that moves after the gate has finished.
- Do not allow GitHub Actions to create or approve pull requests, and make
  the default workflow token read-only. Otherwise a workflow token could supply
  the required review, or write a check named `ci-required`.

See [ruleset rules](https://docs.github.com/en/repositories/configuring-branches-and-merges-in-your-repository/managing-rulesets/available-rules-for-rulesets)
and [merge queue configuration](https://docs.github.com/en/repositories/configuring-branches-and-merges-in-your-repository/configuring-pull-request-merges/managing-a-merge-queue).

### Replay accounting

The replay figures in this section are a historical projection, measured once
on 2026-12-06 and not re-run. The revisions were PR heads based on `main` at
`f9b410bd`, and the job counts are those of the workflows in `b2239d96`, the
commit that introduced draft scoping. Only the ready-event count after the
table describes the current workflows.

The sample uses PRs 181, 182, 185–212, in the same 30-PR set as the earlier
replay. Read `Validate Canaveral` pull-request runs from 2026-12-06 00:00:00
through 19:50:52 UTC. Group by PR head branch and PR association when
available. Sort by run ID and keep the last record for each consecutive
(head, base) pair. Use the same single-commit fallback for #202. That yields
141 observed revisions plus one fallback.

Compute each base/head merge tree with `git merge-tree --write-tree` and
run the draft planner against that tree and base. Use the Cargo graphs and
discovered readers from those revisions. Count both the detector and gate,
each matrix runner and jobs carried forward. The on-demand TLS job is excluded.
Treat the 17 unavailable snapshots as full runs. Historical job conclusions
stand in for matching workflow job proofs. Cancelled or unobserved work adds
no success proof. Browser image success is never inferred from an older green
run because that job was optional. This replay models draft pushes and adds
one ready event per PR as a separate projection.

| Mode (2026-12-06 projection, workflows at `b2239d96`) | Runner jobs |
| --- | ---: |
| Unscoped across 142 revisions | 3,266 |
| Scoped drafts across the same revisions | 2,457 |
| Full validation added if all 30 PRs are marked ready once | 690 |

In that projection draft scoping saved 809 jobs, about 25%, and reused one
successful job proof. Most of the saving came from skipping jobs unaffected by
the PR. A ready event added 23 runner jobs, the full count of the workflows at
`b2239d96`, so 30 ready events added 690.

A ready event uses no draft proof. With the workflows after `main` at
`7d57a79a` it scheduled 39 runner jobs, counted the same way: each matrix
runner and the jobs of each called workflow, with the detector and the gate,
and without the on-demand TLS job. After `main` at `553cef13` the full set
is 43 runner jobs (the table below plus Firecracker, two capability agent
runners and capability contracts on Windows). A ready pull request whose merge
tree touches no ready-scoped area runs 35 of them.

| Jobs on a ready event | Runner jobs |
| --- | ---: |
| `detect`, `validate`, `workflow-lint`, `ci-required` | 4 |
| Browser image build | 1 |
| TypeScript shards (`coordination-shard.yaml`, 4 callers) | 4 |
| Rust execution (Linux, macOS, Windows) | 3 |
| Core foundation (Linux, macOS) | 2 |
| Core VM driver and mesh control (3 platforms each) | 6 |
| Core Linux capabilities, Linux VM, Linux mesh wire, macOS mesh wire, Apple helper | 5 |
| Core host supervisor (Linux, macOS) | 2 |
| Core lease proofs, projection, mutations and witnesses | 4 |
| Legacy validation, dashboard, model, runner and Apple satellite conformance | 5 |
| Native compile (Linux, macOS) | 2 |
| Container images | 1 |
| Total | 39 |

The 16 runners beyond the projection are the core jobs that landed on `main`
after it: VM driver, Linux VM, mesh control, Linux mesh wire, macOS mesh wire,
Apple helper, host supervisor and the four lease model jobs.

Median job durations from the 69 successful `Validate Canaveral` runs listed
by the Actions API on 2026-12-10 (n is the number of successful runs of that
job), for the jobs a ready pull request can omit:

| Job | Runner | n | Median |
| --- | --- | ---: | ---: |
| Browser image build | `ubuntu-24.04-arm` | 4 | 201 s |
| Native compile | `macos-26` | 69 | 184 s |
| Native compile | `ubuntu-24.04` | 69 | 23 s |
| Container images | `ubuntu-24.04` | 69 | 47 s |
| Lease proofs | `ubuntu-24.04` | 45 | 402 s |
| Lease projection | `ubuntu-24.04` | 45 | 301 s |
| Lease mutations | `ubuntu-24.04` | 45 | 341 s |
| Lease witnesses | `ubuntu-24.04` | 45 | 128 s |

Omitting all eight saves about 27 runner minutes per ready event, three of them
on macOS. None of them is on the critical path: the macOS foundation job has a
median of 480 s. Planning a ready event adds checkout, the planner's npm
install and the plan to `detect`, measured at a 30 s median on drafts, before
the other jobs start.

The `rust` job no longer builds or tests the three capability crates.
`core/capability-agent` (Linux, macOS) and `core/capability-windows` ran the
same `cargo clippy --all-targets` and `cargo test` commands for them on the
same three runner images.

The replay was computed before three later selection changes and has not been
re-run: formatting moved to the always-run `validate` job, every `Cargo.lock`
change selects the `cargo deny` job, and a change to the coverage checker
selects the full suite. The last two can only add jobs, so the scoped total
for the same revisions is at least 2,457. The replay script is not checked in.

### Hosted checklist

- [ ] On a draft, start `Validate Canaveral` and confirm GitHub creates
  `ci-draft` and the job receipts. Confirm a green draft cannot satisfy the
  required merge check.
- [ ] Mark the PR ready and verify `ci-required` runs every required job
  without executing the planner. Check an intentional required-job failure
  and a newer base. Verify `merge_group` on a queue-enabled target.
- [ ] Supersede draft runs before and after the selection upload. Check
  that changed inputs, cancelled work and unavailable history rerun jobs.
- [ ] Verify on the commit evaluated for merge that GitHub posts and
  recognizes the correct required check. If workflow startup fails, GitHub
  posts no `ci-required` check. The missing check stays expected and
  blocks merging. The startup annotation may only appear on the run page.
- [ ] While a ready PR's full run is in progress, edit its body and add a
  label other than `ci:full`. Confirm each starts a carried run that skips
  every job, that a later carried run cancels the earlier one, that the full
  run continues, and that the carried `ci-required` passes once the full run
  passes. Confirm the PR can then enter the merge queue.
- [ ] On a ready PR that changes only dashboard sources, confirm `detect`
  plans the merge commit, the browser image, native compile and lease jobs
  are skipped, and `ci-required` passes and lists them as omitted. Then
  change a file in `models/lease/` and confirm the lease jobs run.
- [ ] Add `ci:full` to a ready PR and confirm it starts a full `ci-required`
  run for the same head. Add it to a draft and confirm the draft run selects
  every job.
- [ ] Confirm the nightly soak and a release dispatch start their validation
  call without a permissions error at startup.
- [ ] Merge another PR into the base while a ready PR's full run is in
  progress. Confirm its gate fails with the moved-base message. Then confirm
  that updating the branch starts a run that passes.
- [ ] Confirm the gate's API reads work with the job token on a fork PR.
