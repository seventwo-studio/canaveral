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

## Required CI and draft feedback

Ready pull requests, merge queue groups, pushes to main, release validation and
nightly validation run the full required set on GitHub's checkout for the event.
Required job conditions bypass the planner on these runs. The gate requires job
success and the shard and coverage proofs. Remote TLS remains an
operator-requested dispatch check.

Draft pull requests post a check named `ci-draft`. A passing draft check cannot
satisfy `ci-required`. Adding `ci:full` widens draft validation. Removing the
label does not schedule another check. Marking a PR ready triggers full CI.
The same check on an older base cannot authorize merging against a newer one.

Draft detection compares the tested synthetic merge tree with the current PR
base. The area map and Cargo graph select jobs affected by that comparison.
The draft check lists the jobs that ran, the earlier successes it reused,
and the jobs it skipped as unaffected by the PR. Unclassified changes
select the full set.

The detector reads prior run and checkpoint artifacts with `actions: read`.
For each job, the fingerprint includes its ID and base, Git object hashes
for its declared input paths, the workflow subtree, and the planner and
coverage maps. Affected jobs need a matching successful proof to skip.
An earlier job that failed, was cancelled, or now has different inputs
must run again. A history API error, malformed receipt, or unverified merge
checkout runs every job. Symlinks and submodules cannot supply input proof.

The tooling suite discovers cross-area literal Rust includes, path attributes,
build-script inputs, and repository file references in scripts and workflows.
`script/core/ci-areas.json` records discovered shared paths. An undeclared
literal edge fails the tooling suite and widens draft selection. Shared
inputs reach their declared area and the jobs of any discovered readers.
Unclassified inputs in the merge tree contribute to every draft fingerprint.
The scanner cannot establish complete coverage of dynamic reads or generated
inputs. Full merge validation continues to run independently of it.

When adding a top-level required job, update `ci-required.needs` and
`requiredJobs` in `script/core/ci-gate.mjs`. A scoped job must use the
planner condition only on drafts and run in full validation. For a job in
`core.yaml`, use the empty `jobs` input to select it in full validation
and register its draft area. Register each capability proof in the coverage
map and run the core tooling tests before pushing.

### Repository settings this depends on

- Apply active protection to the default branch and other merge targets.
  Require a pull request, block direct pushes and force pushes, and avoid
  administrator or automation bypass for this gate.
- Require review from Code Owners for `.github/workflows/**`,
  `.github/actions/**`, `script/core/**` and the CODEOWNERS file itself. Include the root Cargo and npm manifests
  and lockfiles, toolchain pins, and license policy. Set
  owners for those paths in the protected base branch's `.github/CODEOWNERS`.
  Dismiss stale approvals when code changes and require approval of the most
  recent reviewable push from someone other than its author.
- Use an organization or repository ruleset that requires a full validation
  workflow from a protected source outside the candidate branch. The trusted
  workflow and its gate must be controlled by the protected source and use the
  candidate tree as test input. It must not import the candidate's planner,
  gate implementation or policy to decide what must pass. Require the exact
  `ci-required` check from GitHub Actions. A workflow in the candidate branch
  cannot establish its own trust boundary.
- Either require branches to be up to date before merging or require the merge
  queue with full validation on `merge_group`. An older green check must not
  satisfy a check for a new merge base.

See [ruleset rules](https://docs.github.com/en/repositories/configuring-branches-and-merges-in-your-repository/managing-rulesets/available-rules-for-rulesets)
and [merge queue configuration](https://docs.github.com/en/repositories/configuring-branches-and-merges-in-your-repository/configuring-pull-request-merges/managing-a-merge-queue).

### Replay accounting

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

| Mode | Runner jobs |
| --- | ---: |
| Unscoped across 142 revisions | 3,266 |
| Scoped drafts across the same revisions | 2,457 |
| Full validation added if all 30 PRs are marked ready once | 690 |

Draft scoping saves 809 jobs. The replay reused one successful job proof.
Most of the saving comes from skipping jobs unaffected by the PR.
A ready event adds 23 runner jobs and uses no draft proof.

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
