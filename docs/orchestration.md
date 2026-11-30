# Orchestration contract

The authoritative service is TypeScript on Node.js 24 or later. CLI commands use
`coordination/src/cli.ts` (compiled to `coordination/dist/src/cli.js`); HTTP
controller modules live in `coordination/src/control`. Rust runners and native
Swift/C bridges execute only explicitly supported work. Missing adapters fail
closed; a generated backend definition is not evidence of native execution.

## Controller module boundary

Each module exports `createModule(store: SqliteStore, options: ControlOptions):
ControlModule` using `coordination/src/control/contracts.ts`. Its `handle(req)`
returns `{body, status?}` for an owned route and `undefined` otherwise. The request
contains method, path parts, query, body, token and a current `principal()` resolver.
Modules use `requireScope`, `requireAdmin` and `owns` for current account authority
and ownership; storing a role in an old token is not sufficient authorization.

`coordination/src/sqlite.ts` provides synchronous `BEGIN IMMEDIATE` transactions
through `node:sqlite`; asynchronous work must not escape a transaction callback.
Transaction hooks run when an outer transaction begins and commit hooks just before
it commits. The [event log](events.md) uses a commit hook to stamp and project the
events that triggers wrote during the transaction, so a module that changes a ledger
row needs no event code of its own. A new ledger table needs a trigger in
`coordination/src/events.ts` to appear in the log. Capture triggers read the state
columns of the ledger tables, and SQLite refuses to drop a column that a trigger
reads. Adding a column needs nothing. A migration that drops or rewrites a captured
column must call `dropEventTriggers` first; the control worker reinstalls capture
after every module has migrated.
Credential revalidation, owner checks, idempotent intent comparison and durable
receipt updates belong at the protected effect boundary. Another owner's UUID
must be hidden before comparing its request. New module tables do not imply a
migration of retained accounts, sessions or machines. Back up selected state and
verify schema compatibility before cutover; do not share writable state with an
older controller.

## Placement and reconciliation

Canaveral stores machine placements and capacity reservations. Direct hosts advertise capacity through the host API. Embedded inference shares the capacity ledger; see [inference](inference.md) for its limits.

Native Android/iOS hosts offer [mobile device templates and control](devices.md)
through the same machine scheduler. These provision independent SDK device
instances; commands and durable results travel through host heartbeats.

The central service owns machine intent, host enrollment, placement and resource reservations. A host agent owns local hypervisor operations. Hosts connect outbound to the service; the controller does not need inbound access to each host.

## Identity and admission

The owner initializes separate administrator and enrollment tokens. Enrollment credentials can add hosts but cannot list or control machines. Each agent generates and saves its own UUID and credential before enrolling. Enrollment is idempotent for that pair; another credential cannot replace an existing host. Subsequent heartbeats use the per-host credential. Keep the private agent state directory across restarts and never share or clone it between agents.

Hosts advertise configured capacity and a catalogue of configured templates. The controller separately stores per-host CPU, memory and disk limits, initially set from enrollment capacity and editable through the host overview. Admission uses the smaller of the offered capacity and saved limit for each resource. These values control allocation, not an automatic measurement or hard ceiling on physical resource use. Template ID, revision and architecture identify an immutable contract; the controller rejects conflicting definitions. Retain older revisions on hosts while their VMs exist. Remote creation requests choose catalogue entries; the owner configures recipes, source URLs and image bindings separately through template files. Backend configuration and actual image paths remain local to the agent.

Creation uses a caller-provided UUID as an idempotency key. The controller atomically chooses a fresh, accepting host with the matching template and architecture and enough reserved capacity. Placement minimizes the highest CPU, memory or disk reservation fraction after adding the request, using the smaller of physical capacity and configured limits. Total reservation fractions and then stable host IDs break ties. This ranks reservations rather than measured live utilization; it does not establish fair queueing between applications. Hosts report [memory and disk pressure](mobile-host-upkeep.md#memory-and-disk-pressure), which by default is shown and affects no placement. A host whose operator set `pressure.gatePlacement` is skipped while it is pressured or its pressure sample is stale or unreadable; when only such hosts fit, creation is refused with `host_pressure` or `host_pressure_unknown` instead of the capacity refusal. Minimum resources and memory granularity come from the template. Explicit host pinning is supported. The same UUID and specification returns the existing placement; a different specification with that UUID is rejected.

Compute remains reserved until the requested state is stopped and the host confirms it is stopped. Disks stay reserved while the computer exists. A shutdown request alone does not release resources. Restart checks the original host's current availability and remaining capacity, and its pressure only where the operator set `pressure.gateRestart`. Draining a host prevents new placement/restarts while continuing to deliver existing assignments; it does not evict VMs. A pressure gate likewise withholds only the new placements or restarts it names.

## Reconciliation and failures

An agent polls every five seconds. A separate reconciliation thread operates its local backend so long provisioning does not suppress heartbeats. The controller treats an offer as stale after 30 seconds. Agents stop beginning reconciliation when they have not contacted the controller for 20 seconds; already running VMs continue. This is a single-controller service with durable SQLite state and transactional admission; run one orchestrator replica against local persistent storage, not multiple replicas against a network filesystem.

On macOS and Linux, the runner's contact timeout includes host sleep. It measures
age from dispatch of the last successful heartbeat, including network latency and
local response processing. A stale contact cannot start new machine, device, image
or inference work. Lease execution deadlines remain a separate bound; fresh
contact cannot revive an expired lease. Suspend behavior has clock-fixture
coverage; actual host-suspend acceptance remains open.

Placements are durable and remain pinned when a host disappears. Observed state becomes unknown and reservations remain held. Automatic reassignment or live migration would require positive fencing of the old runtime and coordinated storage; neither is implemented. Existing hosts can reconnect with their saved identity after controller or worker restarts.

Each adapter uses a deterministic VM name derived from the assignment UUID and checks ownership before controlling an existing resource. Local disks have owner records and are not overwritten. Partial disk creation, uncertain Apple runner launches and unsupported states surface an error/unknown state for inspection rather than creating another computer. A native agent uses an exclusive state-directory lock.

Templates can start from bootable base disks and prepare the guest after boot. Linux uses cloud-init NoCloud media, compatible Windows images use Cloudbase-Init ConfigDrive, and SSH preparation supports guests with configured remote access. Native sources can be cached by verified SHA-256. macOS clones retain independent disk/platform files and run a preparation recipe over verified SSH. The [template contract](templates.md) documents sources, commands and readiness. A shared image build/import service, remote console proxying, deletion, snapshots and migration remain future work.

The machine response includes separate runtime state, preparation state and a `ready` flag. Prepared images without a recipe report `notRequired`; configured recipes remain pending/failed until a positive guest or SSH receipt is recorded. Guest callbacks use a per-machine credential registered by the assigned host, whose hash is stored in the controller. That credential cannot create computers, read inventory or prepare another machine. Successful receipts survive retries, stale pending heartbeats and controller restarts. Preparation completion confirms the configured recipe; add workload checks to the recipe when readiness depends on a service or login path.

Headless guests use serial or configured SSH access. Desktop guests expose the backend's console facilities or guest remote access: loopback-only VNC with libvirt, VMConnect with Hyper-V, and configured guest services or Canaveral guest helpers with the Apple runner. Running a desktop OS does not imply that Canaveral currently tunnels its display to the CLI client.

## HTTP API

All bodies and responses are JSON. Administrative paths require the admin bearer token. Host enrollment uses the enrollment bearer token; heartbeat uses the matching host token. Browser-origin requests are rejected and the CLI does not follow redirects with credentials. Remote clients require HTTPS unless explicitly configured for a trusted private HTTP network. Terminate TLS in front of the service for remote use; the embedded server listens on HTTP.

Administrator account sessions can also authorize inventory and lifecycle paths. Accounts, password hashes, session hashes and the login-attempt budget persist in the controller database. The optional dashboard does not own identity storage. The original operator credential still controls first-admin setup and the existing CLI; enrollment, host and guest-preparation roles remain separate.

| Method and path | Purpose |
| --- | --- |
| `GET /healthz` | Unauthenticated liveness |
| `GET /v1/auth/status` | Report whether first-admin setup is required |
| `POST /v1/auth/setup` | Atomically create the first admin; requires operator bearer credential |
| `POST /v1/auth/login` | Verify username/password and issue an expiring session |
| `POST /v1/auth/logout` | Revoke the presented session |
| `POST /v1/hosts/enroll` | Register UUID, credential and capacity/template offer |
| `POST /v1/hosts/{id}/heartbeat` | Update offer and owned machine reports; receive assignments, cold storage work and the capture recovery challenge |
| `POST /v1/hosts/{id}/capture-recovery/clear` | Administrator action to clear a capture recovery mark, pending a clean runner report |
| `POST /v1/hosts/{id}/video-sessions/{id}/dispatch` | Authorize native capture after preflight with the assigned host credential and capture generation |
| `POST /v1/hosts/{id}/video-sessions/{id}/finish` | Accept assigned host cleanup proof or stage a journaled recording finish for broker acceptance |
| `GET /v1/hosts/{host}/maintenance` | Read current or latest drain status |
| `POST /v1/hosts/{host}/maintenance` | Begin a drain with id and optional reason |
| `POST /v1/hosts/{host}/maintenance/{drainId}/resume` | Resume the drain with a requestId |
| `GET /v1/hosts` | List offers, accepting state, freshness and reserved resources |
| `POST /v1/hosts/{id}/accepting` | Set `enabled` to true/false |
| `POST /v1/machines` | Reserve and place a computer |
| `GET /v1/machines`, `GET /v1/machines/{id}` | Read desired and observed state, placement, and cold storage state |
| `GET /v1/cold-storage` | Discover the controller's cold storage protocol |
| `POST /v1/machines/{id}/cold-storage/{action}` | Park, restore, delete, abort or abandon. See [request bodies and scopes](consumer-api.md#account-machine-cold-storage) |
| `GET /v1/machines/{id}/cold-storage/requests/{requestId}` | Inspect an accepted cold storage operation |
| `GET /v1/templates` | List offered template contracts and defaults |
| `POST /v1/machines/{id}/prepared` | Receive a ready receipt using that machine's preparation credential |
| `POST /v1/machines/{id}/desired` | Request `running` or `stopped` |
| `POST /v1/machines/{id}/operations` | Queue a mobile device control action with a stable UUID |
| `GET /v1/operations/{id}` | Read a durable device action receipt and result |
| `POST /v1/hosts/{host}/operations` | Queue a mobile [host operation](mobile-host-upkeep.md#host-operations): runtime list, install or remove, storage inspect or purge |
| `GET /v1/hosts/{host}/operations`, `GET /v1/host-operations/{id}` | List a host's operations; read one receipt |
| `POST /v1/host-operations/{id}/resolve` | Record an administrator's [decision](mobile-host-upkeep.md#settling-an-unknown-change) on a host operation that ended `unknown` |
| `GET /v1/hosts/{host}/runtimes`, `GET /v1/hosts/{host}/upkeep` | Runtime inventory with its users; idle-stop and orphan dry run |
| `GET /v1/admin/events`, `/v1/admin/events/stream` | Read or follow the durable [event log](events.md) |
| `GET /v1/admin/usage` | [Usage](usage.md) over a time range, JSON or CSV |
| `GET`/`POST /v1/admin/alerts/destinations` | Manage [alert](alerts.md) destinations |
| `GET /v1/admin/diagnosis` | Read-only findings for [`canaveral doctor`](doctor.md) |

Creation fields are `id`, `name`, `templateId`, optional resource overrides (`cpu`, `memoryMiB`, `diskGiB`), and optional `templateRevision`/`arch`/`hostId`. Defaults come from the selected template and are pinned on first creation. Choose a revision explicitly when multiple revisions can be placed. The returned machine includes its pinned template definition, host and desired/observed state. A heartbeat sends `offer` plus `reports`, a map from assignment UUID to `state`, optional `detail` and preparation receipt state. A host cannot report another host's assignment. The API never returns host or guest-preparation credential hashes.

Each host response includes `reserved` with `cpu`, `memoryMiB` and `diskGiB`, calculated from the same admission rules used by the scheduler. These are configured reservations, not live hypervisor utilization. The [optional dashboard](dashboard.md) uses a separate authenticated gateway; the orchestrator's direct browser-origin rejection remains in force.

Host inventory includes `captureRecovery` when capture is blocked. It lists the
recovery ID, state (`needs_recovery` or `awaiting_report`), time of the mark and
affected journal or session IDs and reasons. An operator clear takes `{recoveryId}` and
returns `{captureRecovery}`, with the operator identity and time when it awaits
confirmation. A repeat clear of the same ID leaves later marks in place. The runner sends `captureJournals` on its authenticated
heartbeat and echoes an optional confirmation challenge from `captureRecovery`
in the reply. All capture dispatch and finish requests identify the immutable
session generation. A successful recording first stages its saved cleanup
proof with `{generation, cleaned: true, prepareFinish: true}`; the broker
accepts the cleanup proof when authorizing the finish control and keeps the
session available for acknowledgement and the final receipt. See the
[capture recovery schema](../canaveral/schemas/capture-recovery.schema.json)
and the [operator procedure](mobile-control.md#live-capture-reservations-and-cleanup-proof).

Persist the controller database, credentials, host identities and template disks separately from disposable processes. Back up the SQLite database consistently with normal SQLite backup tooling. A fresh database is a new controller, not a discovery/import of arbitrary existing VMs. Do not point multiple controllers at the same host state or restore only the database while reusing conflicting identities.

## Backend sources

The adapters follow the [libvirt domain format](https://libvirt.org/formatdomain.html) and [Hyper-V PowerShell interface](https://learn.microsoft.com/en-us/powershell/module/hyper-v/). The existing Apple runtime uses Apple's Virtualization framework. Actual images, firmware and installed hypervisor versions need acceptance on each target host.

## Manual maintenance drain

Administrators begin a drain with a UUID and an optional reason of up to 500 characters. Identical retries return the existing record. Admission closes where new work is committed. Work already committed continues to be delivered. Drain preserves desired state and reservations.

Status returns the active drain, the latest resumed drain, or null. A direct host needs fresh runner confirmation matching the current controller run and inventory, and no blockers, for a positive power-off verdict. A proof expires 20 seconds after the controller issued its challenge. Completing an update that overlapped the drain requires a fresh proof.

Backed assignments require positive storage evidence for power-off. A provider can report `storage: "notMaterialized"` when inspection finds no backing resources and no creation history. This value does not add a storage blocker. Libvirt still reports an unknown execution state when its execution history is missing. A provider that cannot inspect backing storage reports `storage: "unsupported"`, which blocks power-off only. A confirmed absence or inspection error for a materialized assignment blocks resume, as does unassigned storage found under an enumerable provider root. Upgrade the controller before sending the added storage values from runners.

Uploaded app installs remain blockers while their cleanup is unconfirmed, including after a terminal install receipt. The existing install resolution endpoint remains available during a drain. A cleanup resolution changes the ledger and requires fresh runner confirmation. An unknown install outcome remains a separate blocker. A new runner inspection uses the device operation queue and must be submitted before the drain. Mobile deletion remains available during a drain and requires its normal ownership and cleanup receipts.

Resume checks its own blockers again in the write transaction. A blocked resume returns HTTP 409 with code `maintenance_blocked` and current status. See the [operator procedure and CLI commands](infrastructure.md#planned-host-maintenance).
