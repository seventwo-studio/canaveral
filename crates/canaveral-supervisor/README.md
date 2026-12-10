# Host supervisor

The supervisor owns self-stop for a failover-protected VM when an
installation has at least one other node. A single-machine installation and
an unprotected workload follow their ordinary lifecycle through the host.
They acquire no self-stop timer. This is the host side of the
[architecture's fencing rules](../../docs/architecture.md#fencing) and the
supervisor contract in `models/lease/refinement.md`.

## Authority and execution

`DriverBinding::record_request` stamps a challenge with the suspend-inclusive
host clock, then durably writes it before returning it to the sender. A slow
write can only make the send stamp earlier than network transmission. The
origin combines the boot clock with a counter incremented and durably saved
before the binding calls the driver or accepts events. Each new challenge
supersedes the one outstanding for that workload. A reply must echo the entire challenge.
After a restart the supervisor starts with no outstanding challenge or usable
authority. An exact replay of the most recent usable envelope returns its
original deadline without persisting an extension, arming again, or starting
the VM. An older response cannot consume a newer challenge.

`VerifiedEnvelope::from_verified` is a trust boundary. The control client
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
independent package. A shorter deadline on an existing arm forces stop because
the driver interface offers only forward renewal. An equal deadline can reuse a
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
    Running --> Running: persist and arm a forward renewal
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
header. The local store writes a private temporary file, syncs it, atomically
renames it over the record, and syncs the containing directory. The directory
must be trusted, owner-only, and have one writer. The record carries placement
and admission watermarks, the process counter, outstanding challenge, original
send time and accepted grant, candidate deadline, and last report. A record
of an older version is refused rather than reinterpreted, so it takes the load
failure path below and fences the workload. A successful
write followed by a crash may leave only the older timer armed. `DriverBinding::recover`
uses the record as a floor and collects inventory before taking any new
authority. All load failures, including a missing record, fence the workload.
Only the placement path can initialize a record through `FileStore::provision`
with a `FirstPlacement` marker asserting verified first placement. Provisioning
durably claims a separate one-shot receipt before creating the authority file.
Each update syncs the receipt with the exact next record digest before writing
the record. A restored older record, missing receipt, or interruption between
those writes fences the workload and requires operator reconciliation. Keep
the receipt current when restoring data. Restoring both files from the same
old snapshot would remove the local rollback protection.

Removing both files is a deliberate operator reset. Before doing so, prove the
previous placement is stopped, quiesce or contain every supervisor and driver
worker, and reconcile the placement with the control plane. Reprovision only
with a fresh verified placement at a current epoch and incarnation.

Reports carry the identities and latest authority, and one `Inventory` value
that holds everything known about one physical run: its state and generation,
the dispatched operation whose outcome is still unknown, the sample time, pause
time, stop initiation, stop completion, last-execution bound, and the confirmed
and unconfirmed timer arms with their epoch, and the time of the latest
dispatch to the run. No evidence lives outside it. Its
fields are private and change only through the module that owns them. Any
value for another generation replaces the whole value, so evidence about one
run can never be read as evidence about another. The last-execution field is
an upper bound obtained from pause or halt proof, because `Driver` does not
expose the time of the last guest instruction or watchdog initiation. No halt or
pause time is ever earlier than the latest dispatch to the run: the value
refuses such a stamp and carries no time instead. A halt proven without a clock
reading, by the escalation worker, carries no time at all rather than the
earlier sample.

Dispatching an operation that can change what runs or what is armed makes the
value uncertain before the driver call. A start replaces it with
`LaunchUnknown` naming no run, because a start whose reply is lost may have
created a run the supervisor cannot name. A resume, pause or stop makes the
same run `Unknown`, and a resume drops the pause time and bound. An arm records
its deadline as unconfirmed. Only a generation-matched reply or observation
makes the value definite again. `Stopped` is therefore always halt proof for
the run it names, and fencing skips containment only on that proof. If no run
can be named, the binding stays ineligible for challenges and starts, and
observes again on the next tick before stopping whatever run it finds. The
binding persists the uncertain report before it dispatches a start, an arm or
a resume, and never dispatches when that write fails. A pause or stop is not
preceded by a write: the saved report already admits execution, and a write
would delay stop initiation. Between those writes the saved report can trail
the live report. Recovery never trusts it as inventory and observes first.

The driver contract refuses a stale generation before changing the current
run ([driver contract](../canaveral-vm/README.md)). The binding maps that
refusal of a stop, pause, resume or arm to `StaleRun`, because retrying it can
never succeed, and maps every other driver error to `Failed`, so another
refusal and an unknown outcome take the same path. A worker timeout disables
the binding and starts the escalation worker.

| Operation | Inventory before dispatch | On success | On driver error | On worker timeout | Evidence kept |
| --- | --- | --- | --- | --- | --- |
| Observe | Unchanged. | The observed state. A stop observed for the named run is halt proof. While a run is named and not proven stopped, a view naming another generation stops the named run first. After a stale refusal of the named run, it moves whole to `superseded` and a new value starts for the observed run. | Fence: a `Stopped` value stays, a named run is force stopped, no named run stays uncertain until the next tick. | `Unknown` for the same run, then escalation. | All of the same run, none of another. Bounds drop for any state that is not stopped, paused or running. |
| `StartPaused` | `LaunchUnknown`, no run, persisted. | `Paused` for the new run, as a new value. | Stays `LaunchUnknown`. Observe at once, then fence what it finds. | Stays `LaunchUnknown`. Escalation stops the late run by the generation the call returns. | None from the previous run. |
| `Arm` | Unchanged state. The new deadline is unconfirmed, persisted. | The deadline becomes the confirmed arm. | Fence and force stop. The unconfirmed deadline stays reported. | `Unknown`, then escalation. | All of the run. Only the confirmed arm drives expiry. |
| `Resume` | `Unknown` for the run, pause time and bound dropped, persisted. | `Running`. | Fence and force stop. | `Unknown`, then escalation. | Arms and stop initiation. |
| `Pause` | `Unknown` for the run. | `Paused`, with the pause time as the bound. | Fence and force stop, reported as a late pause once expired. | `Unknown`, then escalation. | Arms. |
| `ForceStop` | `Unknown` for the run. Stop initiation is set on the first stop for that run. | `Stopped`, with completion time and a bound no later than it. Arms cleared. | `Unknown` with no bound or completion. `ExitedUnverified` takes the same path. | `Unknown`, then escalation. | Stop initiation. A pause bound survives a proven stop. |
| Emergency stop | No dispatch from the machine. | `Stopped` for the run the worker names, with no timestamps and the earlier sample cleared. Another run gets a new value, and an unproven named run moves to `superseded`. | `Unknown` for the named run. | `Unknown`. | All of the same run, none of another. |
| Stale refusal | Any run mutation above. | Not applicable. | `StaleRun`: no retry. The value turns `Unknown` and the binding observes at once. A failed observation leaves it for the next tick, without stopping the refused run again. | Not applicable. | All of the refused run, moved whole. |
| Clock loss | Not a dispatch. | `Unknown` without a sample time, then escalation. | Not applicable. | Not applicable. | Proven facts of the same run. |
| Recovery | Not a dispatch. | `Unknown` for the previously reported run unless it was stopped, then observe. A superseded run from the same boot stays. | Not applicable. | Not applicable. | Arms only. |

A superseded run is one the driver refused as no longer current while its halt
was unproven. The driver contract names one current generation per instance
and refuses older ones, but it does not say a generation stops being current
only after a halt: an acknowledged unverified exit also lets the instance move
on, and that establishes containment without halt proof. So a different current
generation proves the refused run is not current, not that it halted or when.
The report keeps its whole value in `superseded`, none of it moves to the
current run, the condition is `RunSuperseded`, and challenges and starts stay
refused. The binding does not retry it, so each tick only observes. A host
reboot resolves it, because the contract stops a previous boot's generations,
as does an operator reset after proving it stopped. A driver clause that a
generation is superseded only after halt proof, or a query for a past
generation's terminal outcome, would let the supervisor resolve it itself. The
report names the earliest such run; any later one also keeps admission closed
until the same resolution.

| Time stamped on `Inventory` | Source | Why it holds |
| --- | --- | --- |
| Dispatch time | The machine's clock when it issues a start, resume, pause, stop or arm. | Floor for every later halt or pause time of that run. A start's floor carries over to the run it creates. |
| Sample time | The machine's clock at a reply, observation or fence. Recovery and clock loss set none. | Readings are monotonic per process. A sample before the dispatch floor is refused. |
| Stop initiation | The first stop dispatch for the run. | Initiation is the dispatch itself. |
| Pause time and execution bound | The machine's clock at the pause acknowledgement. | A paused guest runs only after a resume, which clears both. |
| Stop completion and execution bound | The machine's clock at a stop reply or stopped observation for the named run. | The run was proven halted at or before that reading, after the floor. An earlier pause bound is kept because the guest has not run since. |
| Escalated halt | None. | The worker has no clock reading, so no time is recorded or inherited. |
| Driver timeout | The sample already on the value. | It dates the uncertain value, not a proof, and a later proof replaces or clears it. |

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
| Protected mutation handles | Restrict them to the supervisor process. | A second holder can call ordinary `Driver::start` on a prepared instance before supervised start, and can call `arm_deadline` with a later instant in the same epoch. The driver needs durable supervised configuration and caller-bound renewal authority to reject those bypasses. |
| Linux QEMU | The supervisor owns the paused start, arm and resume sequence. The QEMU watchdog uses a boot-time timer and the VM must run outside any auto-restart unit. | Qualify the generation-bound stop and timer checks at arm and resume, supervise helper and VM containment, and provide pre-wake and supervisor-loss interlocks. A userspace timerfd can react only after an unannounced wake. Test dedicated identity and common-cgroup freeze behavior. |
| Apple Virtualization | The supervisor configures a supervised, unstarted VM, arms it and then resumes it through the helper. Planned sleep pauses an armed guest and wake never resumes it. Only an explicit `resume` continues a paused guest; `start` and attach never do. Detach and reattach leave the guest and its armed deadline as they were. | A dead helper does not prove its separate VM service stopped. Qualify an independently runnable timer and physical power-off path even if the helper's main actor blocks. Lost helper and cross-instance contention can leave driver calls uncertain. |

After an arm whose reply is lost, the driver's timer may hold the later
deadline reported as `arming`, not the confirmed `armed` one. The guest can
therefore execute until that later deadline. The control plane must reserve
the workload through the later deadline, including its initiation and
completion bounds, before it issues a grant that relies on the earlier one or
releases the workload elsewhere. Granting a renewal must count as possibly
armed from the moment the grant is sent.

The daemon wiring package must quiesce or contain every outstanding driver
worker before replacing its binding. A timeout alone does not establish that
an old driver mutation has finished.

The library and hosted fixtures supply the host state machine and driver
binding. A service entry point, IPC, independent interlocks, and the native
timing and physical-containment trials are integration work. Hosted histories
use a script-derived authority ledger and check each physical generation and its execution horizon with simulated interlocks. A per-run ledger of creation, latest execution and halt checks every reported time, bound and stop proof against the run the report names. A report must never claim a halt while any run exists. A separate mode
removes both interlocks and the fixture watchdog and audits the supervisor's
execution and stop commands. The oracle derives request identity and execution
permission from the script, tries supervisor and machine restarts at each event
boundary, and rejects a mutation that omits stop after admission denial. A
reboot halts the surviving run under its own generation. Faults let a resume
run the guest while losing its reply, let a start create a run while losing
its reply, fail an observation, time out a stop before an escalation proves
the halt a wait budget later, and replace the run outside the supervisor so
its mutations are refused as stale. Every halt time must follow both the
physical halt and the last dispatch to the live run. A stale refusal must be
reconciled by the next command, an observation, and the refused run is never
dispatched again by that process. The oracle also checks the report the
binding would persist before each start and resume. A real blocked call test runs two bindings against
the same in-memory driver. Native timing and containment require hardware trials.

Promise carrying, membership activation, recovery and maintenance grants
return `NotSupportedYet` without changing the deadline while the model
remains unaccepted. Loss decisions, returning-node cleanup and readmission,
including detaching obsolete volumes, are later packages. Mesh ingress,
relay expiry and revocation enforcement belong to the mesh layer.
