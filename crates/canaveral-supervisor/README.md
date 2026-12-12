# Host supervisor

The supervisor owns self-stop for a failover-protected VM when an
installation has at least one other node. A single-machine installation and
an unprotected workload follow their ordinary lifecycle through the host.
They acquire no self-stop timer. This is the host side of the
[architecture's fencing rules](../../docs/architecture.md#fencing) and the
supervisor contract in `models/lease/refinement.md`.

## Authority and execution

`DriverBinding::record_placement_request` stamps an initial placement challenge with the suspend-inclusive
host clock, then durably writes it before returning it to the sender. A slow
write can only make the send stamp earlier than network transmission. The
origin combines the boot clock with a counter incremented and durably saved
before the binding calls the driver or accepts events. Each new challenge
supersedes the one outstanding for that workload. A reply must echo the entire challenge.
After a restart the supervisor starts with no outstanding challenge or usable
authority. An exact replay of the most recent usable envelope returns its
original deadline without persisting an extension, arming again, or starting
the VM. An older response cannot consume a newer challenge.

`PlacementAuthority::from_verified` is a separate placement trust boundary. The control client
must authenticate the issuing authority and bind its reply to the installation,
host, workload, epoch, incarnation, placement generation, exact request and
duration. It must separately establish that the current committed placement
has been applied and that the host is currently admitted for that placement.
The revocation evidence must identify the required position and confirm local
application through the reported applied position in that epoch. A signed
grant by itself supplies neither fact. The constructor accepts these three
verified inputs and the machine checks their scope agrees with the local
target. The type has no wire decoder.

Epoch, node incarnation and placement generation each carry a high-water mark.
Revocation watermarks advance within an epoch. A newer placement fences any
older run and requires another fresh challenge before a new start. A stored
admission denial for the same placement requires fresh proof at a later applied
revocation position before readmission. These are conservative rules for the
independent package. An authenticated message whose purpose is to update only
admission and revocation positions uses
`PlacementAuthority::from_verified_watermarks`. Its candidate window bounds
freshness. Successful updates preserve the arm and its originating request
and confer no start or resume authority. A shorter deadline in a
`PlacementAuthority::from_verified` execution grant is a reduction, and the
supervisor forces stop. Admission denial and incomplete catch-up still fence
running workloads. An equal deadline can reuse a
still-valid arm for the same run and epoch. Once an expiry or stop is observed
or initiated, late replies cannot reopen the run. A subsequent start requires
stop proof, a fresh grant, and a new explicit start request.

```mermaid
stateDiagram-v2
    [*] --> Unknown: recover and observe inventory
    Unknown --> Stopped: prove halt
    Stopped --> LaunchUnknown: persist current authority and the uncertain start, then start paused
    LaunchUnknown --> Paused: the reply names the new run
    LaunchUnknown --> Unknown: an observation names the run, force stop
    Paused --> Running: confirm deadline arm, persist the uncertain resume, then resume
    Running --> Running: persist placement watermarks or arm a verified renewal
    Running --> Paused: prove pause before planned sleep
    Paused --> Paused: wake and invalidate prior authority
    Running --> Unknown: expire or lose trustworthy state, force stop
    Paused --> Unknown: expire or lose trustworthy state, force stop
    Unknown --> Unknown: retry unconfirmed stop or escalate
    Unknown --> Stopped: stale refusal, keep the old run apart, observe the current one
```

A planned sleep must wait for pause or stop proof. Pause invalidates the usable
grant and its challenges. Wake requires a new challenge, current placement and
admission, revocation catch-up, and time remaining before resume. An unannounced
wake forces stop. The native platform has to inhibit vCPU execution before
userspace wakes, including for unexpected sleep. `L` bounds wake detection
and independent stop initiation, and bounds pause confirmation from the
supervisor's request in the fixture. A native unannounced-suspend pause bound is
still unmeasured. Being able to stop within `L` after wake cannot establish
that no instruction executed in the intervening interval.

## Ordinary renewal

The shared `canaveral_supervisor::renewal` module defines canonical compact
UTF-8 JSON with the field order in the version 1 goldens. Decoding re-encodes
the message and requires byte equality. `Message::signing_bytes` prepends
`canaveral/renewal/v1\0` to those bytes. Replies use ECDSA P-256 with SHA-256
and ASN.1 signatures. High-S signatures are accepted. Deduplication uses
request identity and contents. The scripted signer lives in tests.

The authenticated bootstrap roster may have membership position
`(term 0, index 0)`. The supervisor accepts that position when it matches
the independently applied configuration and the durable first-placement pin.
The position identifies the voter roster used to record the request.
A renewal grant still requires the pinned voter's signature, a nonzero
committing term at or above the local term floor, and a commit index above
the pinned roster's index. The supervisor also checks the exact outstanding
request, execution and origin before persisting and arming any later cutoff.

The request binds the workload and host, authoritative placement generation,
driver execution UUID, epoch, incarnation, roster log ID, fixed duration,
and the node's boot/process origin, challenge and original send stamp. Grants
echo it and add the issuer, committed renewal log ID and required applied
revocation position. Refusals echo it with the issuer, term and named reason.
Log positions and term floors are ordinal. Stamps are nanoseconds on the
node's boot-local continuous clock. `LeaseDuration` is a host duration in
nanoseconds. The wire carries no controller time or receipt time.

The authenticated configuration owner obtains the digest in
`ConfigurationInput` from independently verified applied control evidence.
The internal verifier checks the installation, epoch, roster log ID, fixed
duration and exact voter map against that digest before creating
`AppliedRenewalTrust`. The placement owner installs it through
`FirstPlacement::with_renewal_configuration` during durable provisioning. A record
without that pin cannot acquire its first one from configuration delivery.
The supervisor owner holds the binding and supplies current applied trust
through `DriverBinding::apply_renewal_configuration`. Renewal transport receives only
`RenewalClient`, with request and deliver methods. The durable policy includes the
applied roster's log ID and a SHA-256 digest of all voter identities and keys.
The map is hashed in UUID order with the prefix
`canaveral/renewal/voter-keys/v1\0` and each voter's UUID bytes, big-endian
64-bit key length and SEC1 key bytes. The echoed policy is signed with the
reply. Verification retains the trust revision it actually used. The binding
compares that revision with applied trust at delivery. An observed mismatch in
the pinned policy durably disables renewals for the epoch while leaving the
installed deadline in force. Restore applied trust on restart independently
of reply verification.

Use `RenewalClient::record_request` at the five-second heartbeat cadence.
It requires a live armed execution and syncs each new request before sending.
A retry supplies the original challenge and returns the original request.
The journal admits up to 32 simultaneous requests and never evicts a still
eligible request to make room. It expires entries against the continuous
clock. Restart preserves the on-disk journal until recovery fences it.
Restart, reboot, sleep fencing and execution changes invalidate it.

`Event::Renewal` accepts a verified reply for the current execution and
matching persisted request. The local admission proof already applies to the
exact placement. The signed position is the combined admission/revocation
barrier required by contract (c). A grant below the highest accepted term
is refused, and a refusal leaves the installed deadline alone. Following
`OrdinaryRenewal.Receive`, the supervisor keeps the maximum of the installed
deadline and the new send-time deadline. `Timing::deadline` charges lost
elapsed time and timer quantization before arming. Renewal only issues an
arm. A valid same-placement update advances admission and revocation
watermarks without extending a running deadline. Wake admission can resume
a paused execution only within its existing deadline. Phase 3 reconciliation
must call `DriverBinding::allow_reconciler_start` before ordinary driver start.
This is advisory until wired into production.

Expiry initiates stop before writing evidence. An occurrence becomes visible
in `Report::protected_lease_expired` after its own durable write. Until then
the authority record carries the unpublished evidence, and recovery retries
it. The binding refuses a new start while
evidence is pending. `DriverBinding::expiry_evidence` returns up to 32
unacknowledged occurrences, oldest first, including previous boots. API and
dashboard consumers key by execution UUID and acknowledge a processed prefix
through `acknowledge_expiries`. The file store syncs an acknowledgement cursor
before removing consumed sidecars. Retry acknowledgement to finish interrupted
compaction. Production watchdogs must supply generation-bound expiry evidence
through a durable channel independent of the binding. The native drivers
currently lack that channel. Recovering a different boot alone supplies no
proof of its cause.

The control signer must meet these obligations:

1. Recover the epoch, pinned configuration, term, disablement and applied
   authority. Authenticate each request. Verify every echoed field against
   the request and committed state before proposing, including placement,
   admission, the pinned roster and keys, duration equal to `D` and the
   request's term floor. Treat the node's stamp as opaque.
2. Deduplicate identical requests within a term and refuse an ID reused
   with different contents. A retry in a new term requires a new committed
   renewal with the original ID and stamp.
3. Before signing, durably store the exact renewal on the pinned majority
   and locally apply a same-term leadership barrier and renewal. Sign the
   original stamp and committed identifiers. Set `required_revocation` to
   the applied admission/revocation position at commit. Immediately before
   signing, recheck leadership and term and exact equality of effective and
   applied configurations, including learners and snapshot configuration.
4. Persist signing disablement on a configuration mismatch before any
   further reply. Keep it through overwrite and restart and use
   `RenewalMembershipChanged` for the refusal. Serialize loss against renewal
   in the future loss package.
5. Persist each replica's own suspend-counting clock cutoff atomically with
   its applied authority and index. Future loss waits from that cutoff,
   never from the node's stamp. Wait the full `W` after re-anchoring an
   uncertain origin. Keep loss disabled until that anchor is durable.
6. Use the signing key only in the renewal domain. Roll out decoder support
   to nodes before emitting a new version. Unknown versions fail closed
   with `UnsupportedVersion`.

The mesh gate needs a verified mapping from committed revocation positions
to enforced revisions, plus a deadline in the same local boot clock. Mesh
owns packet enforcement.

## Timing and durable ordering

All host instants are integer nanoseconds since the same boot's continuous
clock origin. No wall clock is used. Authority starts at local send time.
The machine subtracts the certified maximum lost host time, then rounds the
absolute due instant down to the timer quantum. Authority whose duration
exceeds the configured maximum, whose window is empty or expired, or whose
arithmetic overflows is refused. A backwards or unreadable clock fences the
workload. An installation without a trustworthy continuous clock or bounded
lost time cannot supervise a protected workload.

| Trial parameter | Units and role |
| --- | --- |
| `a, b` | Lower and upper clock rates relative to real time. The host configuration uses `b` as integer parts per million at or above 1,000,000. |
| `E` | Cumulative forward error over a hold, in controller-clock nanoseconds. |
| `L` | Maximum real nanoseconds from due instant to independent stop initiation, including wake and timer dispatch. The host reports the initiation bound using `ceil(b * L)` with `b` expressed as a ratio. |
| `S` | Maximum host-clock nanoseconds from initiation to physical power-off. The binding requires the driver's declared stop bound to fit this budget. |

The completion bound adds `S` to the initiation bound. Bounds on evidence
round up. Timer admission rounds toward earlier stop. This rounding assumes
timer dispatch latency is included in `L`. Charge the native timer and clock
resolution and any bounded elapsed time lost across sleep.
The architecture's 90-second ordinary lease plus 15-second margin gives the
default controller hold. Those figures and the fixture timings are
illustrative until native trials establish the bounds. Deployments must
calculate an admissible maximum duration with those measured bounds. The
controller reservation and proposal formulas are inputs to that calibration
and remain on the controller side.

Before an arm or extension, the binding must successfully commit the record.
Version 6 has a bounded JSON payload and a SHA-256 checksum in a versioned
header. The local store writes a private temporary file, syncs it, atomically
renames it over the record, and syncs the containing directory. The directory
must be trusted, owner-only, and have one writer. The record carries placement
and admission watermarks, the process counter, outstanding challenge, original
send time and accepted grant, candidate deadline, and last report. Decoding
checks generation identity and timestamp ordering before accepting evidence. A record
of an older version is refused rather than reinterpreted, so it takes the load
failure path below and fences the workload. Version 5 adds the VM supervisor
token, which never changes after provisioning. Version 6 adds transition
receipts and rejects earlier layouts rather than restoring them as authority. A successful
write followed by a crash may leave only the older timer armed. `DriverBinding::recover`
uses the record as a floor and collects inventory before taking any new
authority. All load failures, including a missing record, fence the workload.

First placement issues a VM supervisor token, durably provisions the record
with it, and only then prepares the VM through `Driver::for_supervisor` with
the same token. The driver stores only a SHA-256 verifier of the token with the
instance. Retry preparation with the same token, and keep the supervisor record
outside the VM instance directory. Start, arm and resume always use the token
of a record that passed every check of `load`.

Recovery has an authorized stop for a surviving run. When `load` refuses the
record, the binding still reads the target and token of a checksummed
current-version record through `Store::containment`. It uses that token only
to observe, pause and stop the run, never to start, arm, resume or admit. An
instance prepared before ownership enforcement has no verifier. The driver
accepts an ordinary stop for it, so the binding falls back to an ordinary stop
when it holds no token or the driver reports a token mismatch. A legacy survivor
therefore stops on the first recovery tick, and admission stays closed until
the operator reprovisions the instance as protected. The binding cannot stop a
protected run whose token is lost with every copy of the record: a missing,
torn or older-version record, or a copy for another target. The armed watchdog
and the service-level interlock own fencing in that case, as they do for a
stalled supervisor.
Only the placement path can initialize a record through `FileStore::provision`
with a `FirstPlacement` marker asserting verified first placement. Provisioning
durably claims a separate one-shot receipt before creating the authority file.
Each update first syncs a transition receipt containing the predecessor and next
digests and monotonic authority floors, then the record, then the final receipt.
An interrupted publication recovers those floors while clearing the arm, request
and usable deadline. A restored older record or missing receipt causes fencing.
An interruption outside a verified transition between
those writes fences the workload and requires operator reconciliation. Keep
the receipt current when restoring data. Restoring both files from the same
old snapshot would remove the local rollback protection.
Within an epoch, a save also refuses a lower renewal term, a cleared renewal
disablement or a changed renewal pin.

Removing both files is a deliberate operator reset. Before doing so, prove the
previous placement is stopped, quiesce or contain every supervisor and driver
worker, and reconcile the placement with the control plane. Archive the
expiry sidecars and acknowledgement cursor with the retired placement's
history before reprovisioning.
Reprovision only with a fresh verified placement at a current epoch and
incarnation.

Reports carry the current inventory, the set of displaced generations whose
halt is unproven, and a boot-scoped clock floor. Each inventory carries the
state and evidence for one generation. A pause acknowledgement dates that
pause. Only irreversible halt proof yields a last-execution bound, because
a guest can resume after the pause. A halt proven by the escalation worker
carries no timestamp. A sample older than the saved same-boot floor disables
admission and uses that escalation path.

Before start, arm or resume, the binding persists uncertainty and the
dispatch floor. A start can create a guest before the driver returns its
identity. A resume, pause or stop makes the named generation uncertain.
An arm persists the requested deadline before the driver acknowledges it.
Each arm also names the supervisor process that set it and the request whose
send stamp anchors its deadline.
The binding dispatches start, arm and resume only after the write succeeds.
Pauses and stops can proceed without a preceding write because saved evidence
already admits execution and writes would delay containment. A saved report
can therefore trail live inventory. Recovery observes before taking authority.

The driver contract refuses a stale generation before changing the current
run ([driver contract](../canaveral-vm/README.md)). The binding maps that
refusal of a stop, pause, resume or arm to `StaleRun`, because retrying it can
never succeed, and maps every other driver error to `Failed`, so another
refusal and an unknown outcome take the same path. A worker timeout disables
the binding and starts the escalation worker.

| Operation | Inventory before dispatch | On success | On driver error | On worker timeout | Evidence kept |
| --- | --- | --- | --- | --- | --- |
| Observe | Unchanged. | A named stop is halt proof. A different named generation displaces an unproved current run. An unnamed result cannot clear a named run. | Keep positive stop proof, force-stop a named uncertain run, or wait for the next tick if the run is unnamed. | Uncertain, then escalation. | Same-generation evidence only. |
| `StartPaused` | `LaunchUnknown` without a generation, persisted. | `Paused` for the returned generation. | Observe immediately and contain what the driver finds. | `LaunchUnknown`, then escalation using the late generation if available. | The start's dispatch time follows the returned identity. |
| `Arm` | Persist the unconfirmed deadline. | Confirm the arm. | Fence and force-stop. | Uncertain, then escalation. | Confirmed and unconfirmed deadlines for this generation. Only a confirmed arm drives expiry. |
| `Resume` | `Unknown`, persisted. | `Running`. | Fence and force-stop. | Uncertain, then escalation. | Dispatch history and arms. |
| `Pause` | `Unknown`. | `Paused` with the acknowledgement time. | Fence and force-stop. A failure at expiry is a late pause. | Uncertain, then escalation. | Dispatch history and arms. |
| `ForceStop` | `Unknown`. Record the first stop initiation. | `Stopped` with a completion time that also bounds last execution. | Uncertain. `ExitedUnverified` also leaves halt unproved. | Uncertain, then escalation. | Stop initiation and dispatch history. Clear the arms on halt proof. |
| Emergency stop | Independent worker. | The report names the generation the worker proved halted. The proof carries no sample or completion time. | Keep an unnamed result from displacing a named run. A different named run displaces the prior unproved run. | Uncertain. | Known generation identities and their own dispatch history. |
| Stale refusal | Any named run mutation above. | — | Move the refused run to `superseded` and observe once. A second stale refusal in the same tick records the run and yields to the next tick. | — | Dispatch and arm history of each refused run. |
| Clock loss | — | Disable admission and escalate without a sample time. | — | — | The last usable floor and generation identities. |
| Recovery | — | Restore same-boot uncertain runs and observe first. A reboot resolves the previous boot's displaced runs. | An invalid record fences admission. | — | The durable clock floor, dispatch history and arms of unresolved same-boot runs. |

A superseded run is an unproved generation displaced by a different named
observation, a stale refusal or an escalation that names another generation.
Every such run has its own entry in `superseded`, and any entry prevents a
challenge or start. An unnamed observation, including `Unknown(None)` or
`NotOwned(None)`, provides no halt proof. The binding never dispatches
another mutation to an entry in the set. Only matching halt proof, a reboot,
or a deliberate operator reset can clear it.

| Time stamped on `Inventory` | Source | Why it holds |
| --- | --- | --- |
| Dispatch time | The boot clock sample when the machine issues a mutation. | A floor for later samples about the same generation. It follows a start only when the reply identifies that run. |
| Sample time | The boot clock at an acknowledgement or observation, or at an uncertain transition. | Stale values retain an earlier valid sample when available. Clock loss and untimed escalation supply no fresh sample. |
| Stop initiation | The first force-stop dispatch for this generation. | Dates the request for containment. |
| Pause time | The boot clock at the pause acknowledgement. | Dates that pause. |
| Stop completion and execution bound | The boot clock at a matching stop or stopped observation. | The generation halted at or before this sample. |
| Escalated halt | The escalation worker's generation-matched proof. | The worker supplies no timestamp. |

| Driver error | Mapped to | Why it holds |
| --- | --- | --- |
| Clock read fails, or its worker times out | Clock loss, or driver timeout. | Without a reading no deadline can be checked, so the binding disables itself and escalates. |
| Observe fails | `Failed`, then fence. | The current run is unknown. A named run is stopped; no named run waits for the next tick. |
| Start fails | `Failed`, still `LaunchUnknown`. | Even a refusal is resolved by the immediate observation, which names any run that exists. |
| Stale refusal of a run mutation | `StaleRun`. | The contract guarantees no change was made and that a retry is refused again. |
| Any other run mutation error | `Failed`, then fence, or `Unknown` without proof for a stop. | Another refusal made no change, but execution cannot continue under an unconfirmed mutation; an unknown outcome needs a stop. |
| Arm or resume found too late | `Failed` without a call. | The deadline has passed, so it must not execute. |
| Escalation stop or observe fails | Recorded escalation error, `Unknown`. | A stop without a confirmed generation cannot be halt proof. |

A sampled completion beyond the bound leaves the physical timing unproven.
`ExitedUnverified` is mapped to possible execution. If stop or observation is
unconfirmed, the binding leaves the workload ineligible and retries with a
fresh observation on the next tick. Clock failure and driver timeouts record the
separate escalation result, including unverified exit or an unanswered attempt.
When clock evidence is unavailable, the report carries proof without a
completion timestamp. An unresolved report requires the service
manager or operator to escalate outside this library.

## Process and native admission

Run the binding in a small supervised process separate from the daemon. The
daemon may hand it verified input and request a protected start. Only the
supervisor may hold mutation handles for a protected instance. It owns the
durable record, samples the boot clock, handles sleep and wake, and schedules
ticks at the earliest armed deadline. Use `DriverBinding::spawn` to give
each instance a separate runner thread and keep its stop independent of
another binding's call. A lock inside a shared driver can still time out
multiple instances, so the platform watchdog remains necessary. Each
synchronous driver call has a bounded wait. Expiry of that wait disables further admission on the binding
and starts a separate escalation attempt. Rust cannot cancel a blocked driver
call. Each binding can retain one timed-out driver worker and one escalation worker.
During a save with an armed generation, a scoped worker polls the
suspend-counting clock at a configured interval of at most a quarter of `L`.
It initiates stop only once the installed arm is due, and retries an
uncertain result while the save remains blocked. The runner joins the worker
before it can arm again. The binding retains the total attempt count and the
last 16 results. Native qualification must measure scheduling and dispatch
within `L` and physical completion within `S`. The native watchdog remains
necessary if a driver clock read or stop call itself hangs.
An in-process lease blocks replacement for the same ownership handle while
either worker remains active. A halt result obtained while a mutation is
pending leaves inventory unknown. Once the mutation returns, the binding reads
fresh inventory and stops any late generation before reporting a definitive
stop. The driver must reject late mutations to stopped or superseded generations. Include scheduling, driver calls and worker timeouts
when qualifying the `L` and `S` budgets. Use a dedicated privileged boundary
or service identity and prevent daemon or hypervisor auto-start. Daemon crash
leaves this process, its durable floor, and the independently armed timer in place.
Supervisor crash requires a service-level interlock that inhibits an existing
VM before any replacement supervisor takes requests. The driver does not
supply it: losing driver control neither pauses nor stops a guest. An unarmed
guest keeps running, and an armed one is fenced only by its armed deadline.
The replacement forces
stop on surviving execution and takes fresh authority only after proof. The
driver watchdog or helper is the final enforcement layer if the supervisor
stalls. A supervisor tick also enforces expiration even if that timer is
unresponsive.

| Driver | Execution gate | Native work required |
| --- | --- | --- |
| Protected mutation handles | Prepare through `Driver::for_supervisor` and scope each mutation to the token in the authority record. On a protected instance an ordinary handle cannot start, arm, pause, resume, stop or destroy, and its observation never attaches to a detached helper. | Keep the authority record private to the supervisor process and preserve it across restarts. |
| Linux QEMU | The supervisor owns the paused start, arm and resume sequence. The QEMU watchdog uses a boot-time timer and the VM must run outside any auto-restart unit. | Qualify the generation-bound stop and timer checks at arm and resume, supervise helper and VM containment, and provide pre-wake and supervisor-loss interlocks. A userspace timerfd can react only after an unannounced wake. Test dedicated identity and common-cgroup freeze behavior. |
| Apple Virtualization | The supervisor configures a supervised, unstarted VM, arms it and then resumes it through the helper. Planned sleep pauses an armed guest and wake never resumes it. Only an explicit `resume` continues a paused guest; `start` and attach never do. Detach and reattach leave the guest and its armed deadline as they were. | A dead helper does not prove its separate VM service stopped. Qualify an independently runnable timer and physical power-off path even if the helper's main actor blocks. Lost helper and cross-instance contention can leave driver calls uncertain. |

After an arm whose reply is lost, the driver's timer may hold the later
deadline reported as `arming`, not the confirmed `armed` one. The guest can
therefore execute until that later deadline. The control plane must reserve
the workload through the later deadline, including its initiation and
completion bounds, before it issues a grant that relies on the earlier one or
releases the workload elsewhere. Granting a renewal must count as possibly
armed from the moment the grant is sent.

Tokens protect against incorrect daemon wiring and components holding an
ordinary driver handle. A same-user process with filesystem access can read
the authority record or tamper with local state. A separate service identity
or equivalent process boundary is required against that threat.

The daemon wiring package must quiesce or contain every outstanding driver
worker before replacing its binding. A timeout alone does not establish that
an old driver mutation has finished.

The library and hosted fixtures supply the host state machine and driver
binding. A service entry point, IPC, independent interlocks, and native
timing and physical-containment trials are integration work.

The inventory oracle exhausts 15,788,431 six-step continuations from six
prepared checkpoints: empty, running, paused, awaiting a stop of a replaced
run, after the resume intent is saved, and a legacy survivor recovered without
a token. Every saved record must keep the provisioned token, and a binding
without one may only observe, pause or stop. The enabled actions vary by
checkpoint. They cover lifecycle events, observations of named and unnamed
runs, delivered or lost replies, refusals, failures, timeouts, worker
return, replacement, exit and removal, crash before dispatch or reply, same-boot
restart with a clock below its saved floor, and reboot. Every prefix checks
live and saved evidence against independent generation and execution ledgers.
It checks that unresolved identities survive, admission remains closed when
required, stale mutations are not retried within a tick, and a tick reaches
a return within ten commands. The normal suite also runs four fixed-seed
histories of 2,048 steps each and the separate lease-authority simulator.

The finite model assumes generation-scoped driver proof and trusted boot
identity. A crash can lose an observation before its identity reaches a
checkpoint. A clock fault that still returns samples at or above the saved
floor cannot be detected from the record alone. Native hardware trials
must verify the boot clock, stop evidence and driver timing. The renewal
oracle always prints its effective seed. `CANAVERAL_RENEWAL_SEED` sets it for
replay or soak runs.

Promise carrying, membership activation, recovery and maintenance grants
return `NotSupportedYet` without changing the deadline while the model
remains unaccepted. Loss decisions, returning-node cleanup and readmission,
including detaching obsolete volumes, are later packages. Mesh ingress,
relay expiry and revocation enforcement belong to the mesh layer.
