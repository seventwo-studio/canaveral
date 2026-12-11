# Host self-stop supervisor

Phase 1 includes a [host supervisor](../../crates/canaveral-supervisor/README.md)
library for protected VMs in a multi-node installation. It binds an
authenticated ordinary grant to a recorded request and its original
suspend-inclusive send time. It commits placement, revocation and admission
state before enabling or extending execution. Protected guests start paused
and resume only behind an armed driver deadline. A stop with missing physical
proof leaves the workload ineligible. First placement provisions a supervisor
token with the record, and the driver refuses protected mutations from any
handle without it. Recovery uses the token of a refused record only to stop a
surviving run; a legacy instance without a token falls back to an ordinary
stop.

Hosted Linux and macOS run the deterministic driver and recovery tests through
the `core/host-supervisor` matrix job in the required core workflow. The
process entry point, driver interlocks and native timing trials remain integration
requirements. The supervisor handles only the host's self-stop layer of
[cluster fencing](../architecture.md#fencing).

Ordinary renewal binds authenticated requests and signed replies to one live execution and
one pinned roster. The supervisor persists outstanding requests before sending
and retains the greatest valid send-time deadline. The report carries a durable
`ProtectedLeaseExpired` occurrence per expired execution. The daemon owns
transport, control signing, and API and dashboard projection.
