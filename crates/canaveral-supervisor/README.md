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
    Stopped --> Paused: persist current authority, then start paused
    Paused --> Running: confirm deadline arm, then resume
    Running --> Running: persist placement watermarks or arm a verified renewal
    Running --> Paused: prove pause before planned sleep
    Paused --> Paused: wake and invalidate prior authority
    Running --> Unknown: expire or lose trustworthy state, force stop
    Paused --> Unknown: expire or lose trustworthy state, force stop
    Unknown --> Unknown: retry unconfirmed stop or escalate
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
in `Report::protected_lease_expired` after its own durable write. On failure,
the authority record and its transition receipt carry the unpublished
evidence for retry on recovery. The binding refuses a new start while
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
Version 3 has a bounded JSON payload and a SHA-256 checksum in a versioned
header. The decoder recognizes version 2, but its original empty placement
receipt makes `FileStore::load` return `ReceiptMismatch`. Admission stays
blocked. Operators must follow the reset and reprovisioning procedure below.
The local store writes a private temporary file, syncs it, atomically
renames it over the record, and syncs the containing directory. The directory
must be trusted, owner-only, and have one writer. The record carries placement
and admission watermarks, the process counter, outstanding challenge, original
send time and accepted grant, candidate deadline, and last report. A successful
write followed by a crash may leave only the older timer armed. `DriverBinding::recover`
uses the record as a floor and collects inventory before taking any new
authority. All load failures, including a missing record or token, block admission. Without the token the binding
cannot force-stop a surviving guest. The armed watchdog and the service-level
interlock still own fencing in that case.
First placement issues a VM supervisor token and durably provisions the record
before using a scoped driver handle to prepare the VM. Retry preparation with
the same token. Keep the supervisor record outside the VM instance directory.
An instance prepared before ownership enforcement requires operator
reprovisioning to become protected.
Only the placement path can initialize a record through `FileStore::provision`
with a `FirstPlacement` marker asserting verified first placement. Provisioning
durably claims a separate one-shot receipt before creating the authority file.
An update first syncs a checksummed transition receipt containing both record
digests and the next authority floor. The floor covers epoch, incarnation,
placement generation, admission, revocation watermarks, the process counter,
and the pinned renewal policy, disablement and term.
The store then syncs the next record and narrows the receipt to its digest.
Returning success requires the final directory sync. If the predecessor is
present during recovery, its token and previous physical inventory remain
available under the newer floor. Its outstanding challenge, proof of
revocation catch-up and deadline are cleared. Recovery requires fresh
authority at or above the floor, even if a crash happened before the next
record was published. An interrupted update from the older digest-only
transition format lacks this floor and fails closed.

The receipt holds no token. Under the local threat model, restoring the
authority record alone cannot lower the floor. Restoring a matching older
record and receipt together can roll back both files. Keeping the receipt
outside the record's restore set narrows accidental rollback. Preventing
deliberate paired rollback requires an external monotonic anchor.

Removing both files is a deliberate operator reset. Before doing so, prove the
previous placement is stopped, quiesce or contain every supervisor and driver
worker, and reconcile the placement with the control plane. Archive the
expiry sidecars and acknowledgement cursor with the retired placement's
history before reprovisioning.
Reprovision only with a fresh verified placement at a current epoch and
incarnation.

Reports carry the identities, latest authority and armed deadline separately,
including the armed epoch. They include inventory and its sample time, pause
proof time, supervisor stop dispatch time, and time of proven stop. The last
physical execution field is an upper bound obtained from proof, because
`Driver` does not expose the time of the last guest instruction or watchdog
initiation. A failed operation or a missing halt proof is a named condition. A sampled
completion beyond the bound leaves the physical timing unproven.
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
VM before any replacement supervisor takes requests. The replacement forces
stop on surviving execution and takes fresh authority only after proof. The
driver watchdog or helper is the final enforcement layer if the supervisor
stalls. A supervisor tick also enforces expiration even if that timer is
unresponsive.

| Driver | Execution gate | Native work required |
| --- | --- | --- |
| Protected mutation handles | Prepare through `Driver::for_supervisor` and scope each mutation to the token in the authority record. Ordinary handles can only inspect protected instances. | Keep the authority record private to the supervisor process and preserve it across restarts. |
| Linux QEMU | The supervisor owns the paused start, arm and resume sequence. The QEMU watchdog uses a boot-time timer and the VM must run outside any auto-restart unit. | Qualify the generation-bound stop and timer checks at arm and resume, supervise helper and VM containment, and provide pre-wake and supervisor-loss interlocks. A userspace timerfd can react only after an unannounced wake. Test dedicated identity and common-cgroup freeze behavior. |
| Apple Virtualization | The supervisor configures a supervised, unstarted VM, arms it and then resumes it through the helper. Sleep notifications leave it paused until checked. A successor must never resume on attach alone. | A dead helper does not prove its separate VM service stopped. Qualify an independently runnable timer and physical power-off path even if the helper's main actor blocks. Lost helper and cross-instance contention can leave driver calls uncertain. |

Tokens protect against incorrect daemon wiring and components holding an
ordinary driver handle. A same-user process with filesystem access can read
the authority record or tamper with local state. A separate service identity
or equivalent process boundary is required against that threat.

The daemon wiring package must quiesce or contain every outstanding driver
worker before replacing its binding. A timeout alone does not establish that
an old driver mutation has finished.

The library and hosted fixtures supply the host state machine and driver
binding. A service entry point, IPC, independent interlocks, and the native
timing and physical-containment trials are integration work. Hosted histories
use a script-derived authority ledger and check each physical generation and its execution horizon with simulated interlocks. A separate mode
removes both interlocks and the fixture watchdog and audits the supervisor's
execution and stop commands. The oracle derives request identity and execution
permission from the script, tries supervisor and machine restarts at each event
boundary, and rejects a mutation that omits stop after admission denial. A real blocked call test runs two bindings against
the same in-memory driver. The renewal oracle always prints its effective
seed. `CANAVERAL_RENEWAL_SEED` sets it for replay or soak runs. Native timing
and containment require hardware trials.

Promise carrying, membership activation, recovery and maintenance grants
return `NotSupportedYet` without changing the deadline while the model
remains unaccepted. Loss decisions, returning-node cleanup and readmission,
including detaching obsolete volumes, are later packages. Mesh ingress,
relay expiry and revocation enforcement belong to the mesh layer.
