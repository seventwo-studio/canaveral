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
| Browser end to end | Drive the built dashboard and generated SDK against the real daemon. Test sign-in, tenant selection, a mutation, watch recovery and same-origin assets in a browser. | Add with the core dashboard and SDK |
| Installer | Use a fake root and service manager to verify install, repair, upgrade and rollback, permissions, bootstrap credential delivery and removal. Run the daemon separately to check the contract at the service boundary. | Add with the installer |
| Model checking | Run bounded TLA+ configurations for node and lease protocols. Check invariants for fencing and forced recovery, and keep counterexamples as replayable regressions. | Add with each model. Check small configurations on pull requests and larger ones on the schedule. |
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

Add a bounded, unconditional package job at the marker in `core.yaml`.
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

The checker derives operations and error codes from OpenAPI and lifecycle
states from its state schemas. It reads command and query variants, adapter
trait methods and limit fields from Rust declarations. CLI paths come from
the compiled Clap command tree. Register each new driver's or adapter's
trait declaration and each state model's canonical state source when adding
that interface. Use `feature:` for behavior that has no enumerable source.

The checker builds the Rust test targets using the job's package and feature
arguments and reads their libtest inventories. It runs the registered
JavaScript tests and collects their names from Node's test events. Ignored
Rust tests and skipped or TODO JavaScript tests cannot supply coverage. A
missing capability, missing test, missing or conditional job, or missing
required dependency fails validation. An entry establishes that the named
test runs. Reviewers check that its assertions prove the capability.

Run locally from the repository root.

```sh
npm --prefix script/core ci --ignore-scripts --no-audit --no-fund
node --test script/core/check-coverage.test.mjs script/core/workflow-startup.test.mjs
node script/core/check-coverage.mjs
```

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

## Scoped required CI

`ci-required` is the required pull-request check. The first run of a PR,
ready-for-review runs and retargeted PRs compare the head with its merge base.
Draft pushes use the synchronize event's before and after commits when the
older commit is an ancestor and matches the previous run's checkpoint. A
missing before commit, rewritten history or new merge base uses the whole PR.
The run summary shows mode, areas, selected jobs and carried jobs.

The detector reads prior run and artifact metadata with `actions: read`, plus
the existing `contents: read` for checkout. Every PR run saves its selected-job
checkpoint before scoped work starts. The gate saves any selected job that
failed, skipped unexpectedly, or did not finish with its proof. A later push
carries those jobs until they pass. A superseded run with only a selection
checkpoint carries those selected jobs. If history cannot be read or an
intervening push is missing, the run uses the whole PR and includes the jobs
whose prior result cannot be established.

Ordinary documentation changes run workflow lint, repository lint and the core
coverage inventory. Documentation read by tests is an input to those tests.
Changes to the coverage map select jobs from the modified capability rows.
Changes to `script/core/check-coverage.mjs`, its test file and
`script/core/*.coverage.mjs` inventory modules select jobs that invoke the
checker. Its unit tests run in `validate`. Invoke inventories with
`node script/core/check-coverage.mjs` from the repository root so the planner
can find them. Keep inventory in a separate job when it needs to run
independently of product tests in the same workflow.
Edits to `core.yaml` select its jobs, and reusable workflow edits select their
callers. Changes to `validate.yaml`, the planner, gate, shared parser packages
or tool pins select the full suite. Unknown inputs and unavailable diffs also
select all jobs.

Add the `ci:full` label or dispatch **Validate Canaveral** to force a full run.
A push to `main`, release validation and the nightly soak always select the
full suite. The remote TLS check also needs the explicit controller URL from
manual dispatch. Browser VM boot verification needs its separate dispatch
option. Superseded PR runs are cancelled from the caller, including its
reusable jobs.

The [area registry](../../script/core/ci-areas.json) records path inputs and
Cargo build roots. Detection asks Cargo for the locked, all-features dependency
graph, including build, dev and target-specific edges, so a change can select
more than one area. Changes confined to the root lockfile use changed package
identities from both graphs and scope only Rust jobs. Workspace membership
changes use the jobs that build the affected members. Other root manifest
changes, such as profile adjustments, run the Rust suite.

| Area | Jobs |
| --- | --- |
| TypeScript and SDK | Coordination shards, legacy validation, dashboard, native compile, conformance and containers |
| Legacy Rust | The workspace Rust matrix for its selected crates and dependencies |
| Core | Foundation matrix and Linux capability probe |
| Mesh and VM | Linux capability probe and package jobs that register these areas |
| Dashboard | Dashboard tests, legacy validation and container builds |
| Swift and native inputs | First coordination shard, native compile and legacy validation |
| Model, runner and satellite | Their conformance jobs |
| Lease model | Lease protocol model and lease proof, projection, mutation and witness jobs, when present |
| Lab | Lab harness tests, when present |
| Linux capability script | Core Linux capability probe |
| Soak script | Scheduled and manually dispatched repeat jobs |
| Images and deployment | Container builds and deployment validation, respectively |
| Browser | ARM64 browser disk build |

New core jobs without conditions run automatically and their results are
included in the required gate. To scope a job on another branch:

1. Register `core/<job-id>` with a nonempty area list in the area registry.
   The registry already declares the lease model and lab jobs as optional until
   their workflows land. Add exact path inputs and Cargo build roots if the
   job needs a new area.
2. Add `if: fromJSON(inputs.jobs)['<job-id>'] == true` to the core job.
   A top-level job instead uses
   `if: fromJSON(needs.detect.outputs.plan).validate['<job-id>'] == true`,
   `needs: detect`, and an entry in the top-level gate's `needs` list.
3. Register the job's commands and capability proofs in the coverage checker
   and map, then run the detector, gate and coverage tests and `actionlint`.

The gate rejects missing results, failures, cancellations and skips of selected
jobs. A skip needs a successful change-detection result that explicitly
excluded the job. Successful coordination shards and the coverage inventory
still publish completion proofs.

### First hosted run checklist

`ci-required` must be a required status check in the target branch protection
rules. When Validate fails to start, it creates no job and posts no
`ci-required` check. A missing required check stays expected and blocks
normal merges. Other workflows can finish green while that check is missing.

- [ ] Confirm GitHub starts **Validate Canaveral** on the current PR head,
  creates its jobs, and posts a completed `ci-required` check on the commit
  evaluated for merging. Confirm the merge box recognizes it as the required
  check. For a startup failure, read the run page annotation. The job API
  can return an empty list.
- [ ] Open the CI branch as a draft. Confirm whole-PR scope and a persisted
  selection checkpoint. Once it is green, push a checker-test-only change.
  Confirm incremental scope, green checker tests and inventory, and planned skips
  for product-only jobs.
- [ ] On the draft, introduce a temporary failure in a selected shard. Push a
  disjoint change while the failure remains. Confirm the shard is carried
  forward and the gate stays red until the shard passes.
- [ ] Supersede one run before the selection checkpoint uploads and another
  afterward. Confirm the first run's successor includes jobs with unknown
  results. Confirm the second carries the previous selection when final results
  are missing. Verify the same whole-PR fallback when the API or artifact
  lookup is unavailable.
- [ ] Mark the draft ready for review, retarget its base, and rewrite its head
  history on a disposable draft. Confirm each falls back to whole-PR scope.
- [ ] Apply `ci:full` to a draft and dispatch **Validate Canaveral** manually.
  Confirm both select the full suite.

The CI branch's own PR can exercise draft open and synchronize, failure
carry-forward, cancellation before and after checkpoint upload, ready for
review, and `ci:full`. Use a disposable draft for base retargets, rewritten
history and deliberately denied API access. Manual dispatch depends on the
workflow being available on the default branch. The lease-model and lab job
selections need a branch that includes those workflows.
