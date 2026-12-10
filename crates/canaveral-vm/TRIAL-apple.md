# Apple driver qualification

Run only after the owner authorizes a real Mac and agrees to its sleep
interruptions. Use an isolated test host and a disposable pinned Linux
kernel, initrd if needed, and read-only raw disk. Record the Mac model, OS,
helper commit, image SHA-256, launch method and entitlement. Use
`VirtualMachines/Virtualization.entitlements` for the operator-built helper.

## Trial matrix

| Trial | Evidence to record |
| --- | --- |
| Direct boot and EFI | Boot a pinned Linux guest both ways. Confirm serial output and guest-agent traffic over the private endpoint. Verify the base checksum before and after each run and the writable disk survives a stopped run and restart. |
| Stop proof | Measure force-stop request to framework-stopped and to helper exit/reap. Repeat with a busy guest, an unresponsive guest, and a delayed helper reply. Capture uncertain results separately. |
| Helper exits without proof | Identify the Virtualization XPC service for the run, including PID and start time if distinguishable. While the guest counter advances, SIGKILL the helper in one run and trigger its independent `_exit` fallback in another. Record helper exit, last guest progress and when the XPC service exits or whether it survives. Record any continuing disk writes. |
| Deadline with daemon suspended | Arm a deadline, run a guest counters workload, and suspend the daemon. Measure deadline to last guest progress and to framework stop. |
| Parent death | Kill the owning daemon with grace zero. Measure parent exit to last guest progress and stop proof. Repeat with the option enabled, a valid successor, a stale ticket, and no successor. The guest must remain paused before a new resume. |
| Sleep spanning expiry | Arm then sleep the Mac past expiry. Record sleep notification, confirmed pause, sleep acknowledgement, wake notification and observed stop. Check that the guest counter never advances on wake. Repeat with an unexpired deadline and explicit resume. |
| Forced or timed-out sleep | Hold the helper's pause transition across sleep so it cannot acknowledge. Repeat with deadlines that are still valid and expired on wake. Record whether the guest progresses on wake, when the stop or hard exit occurs, and when the XPC service exits or whether it survives. |

Use host continuous-clock timestamps for arm, expiry, pause, stop,
reap, parent exit, sleep and wake. Include guest-side progress counters.
Repeat under idle and sustained host load. Publish the raw latency
distribution, largest observed deadline overrun and sample counts. Use
the measured timer wake latency, framework stop latency and scheduling
margin as inputs to the phase 1 lease timing budget `L`. Qualify the stated
stop bound on the authorized host before enabling failover.
