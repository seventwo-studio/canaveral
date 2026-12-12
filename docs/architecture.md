# Canaveral architecture

Status: accepted direction, 5 December 2026. This document defines what
Canaveral is and how it should work. It is the target design, not a description
of release 0.9. For the design of new work it wins over every other document
in this repository. The existing contract documents remain the authority on
how the 0.9 code behaves and on how to maintain it.

It was written from an interview with the project owner after a survey of the
repository. Four kinds of statement appear and are kept apart:

- **Decided**: an answer the owner gave. Listed in the [decision log](#decision-log)
  with a D-number and cited where it is used.
- **Derived**: a consequence that follows from the decisions. Stated as plain
  design text. A derived point can be challenged without reopening a decision.
- **Default**: a recommendation of this document, adopted as the working
  design so that work does not wait. Not the owner's wording. Listed under
  [adopted defaults](#adopted-defaults) as A1 to A11 and cited where it is
  used. Work may build on a default; the owner can overturn one without
  reopening a decision.
- **Open**: not decided. Listed under [open decisions](#open-decisions) with a
  recommendation. Do not build on an open point as if it were settled.

Nothing in this document is implemented in the new form yet. The
[existing code](#existing-code) section says what carries over.

## What Canaveral is

Canaveral is a one-stop shop that links all the compute you own into one
system (D1). You install it on one machine or on many. It forms them into a
cluster, places work where there is room, moves storage and other resources
between machines, and lets the operator say what each machine provides and how
much.

It offers two buckets of compute:

| Bucket | What it is for | Lifetime | Defined by |
| --- | --- | --- | --- |
| **Permanent** | Virtual machines, containers, services, models and storage that stay until someone removes them | Indefinite; kept running and restarted or failed over when something breaks | Desired state that Canaveral reconciles |
| **Ephemeral** | Disposable environments for agents and CI/CD | Bounded; requested, queued, leased, used and destroyed | A request with a size and a deadline |

Canaveral is open source and built for anyone to self-host (D2). The owner's
own installation is one installation among others, so nothing site-specific
belongs in this repository, and the public interfaces must be stable enough for
strangers to depend on once they are declared stable.

### Principles

1. **One machine is a complete installation.** Every feature that does not
   need a second machine works on one. Adding machines adds capacity and
   resilience, not a different product.
2. **One daemon per node.** Roles and budgets determine what a node does.
   One daemon binary contains both roles (D9).
3. **The core is the API.** The CLI, MCP server, dashboard and other clients
   ship separately and use the same public API (D14, D50).
4. **Orchestrate, do not reinvent.** Canaveral owns the experience: one API,
   placement, lifecycle, credentials, backup and failover decisions. Data paths
   are proven open-source engines that Canaveral installs and supervises behind
   an interface, so an engine can be swapped (D7).
5. **Self-healing by default.** Operations are idempotent and the system
   reconciles toward the desired state by itself. It stops and asks only where
   a wrong guess destroys data or runs something twice (D18).
6. **Declared, then reconciled.** Every permanent resource has a desired state
   stored in the cluster. Buttons, commands, files in git and Terraform are
   different ways to edit that one state (D12).
7. **Untrusted by default.** Code inside an ephemeral environment is treated as
   hostile, and organisations sharing an installation must not be able to see
   or affect each other (D11).
8. **Real hardware is the bar.** A platform or engine is called supported only
   after a recorded run on real hardware. Passing fixtures show that a contract
   holds, not that the feature works (D18).

### Not goals

- Windows machines and Kubernetes nodes as hosts (D8). Windows runs as a guest.
- Physical phones. Mobile devices are Android emulators and iOS simulators.
- Writing a storage engine, a database, an inference engine or a container
  runtime. Canaveral wraps existing ones (D7).
- Compatibility with the 0.x API, SDK exports or database (D19).

## Concepts

| Term | Meaning |
| --- | --- |
| **Installation** | One Canaveral cluster: one or more nodes sharing one cluster state. |
| **Node** | A machine running the Canaveral daemon, `canaverald`. A Mac on Apple silicon or a Linux machine with KVM (D8). |
| **Role** | What a node does. The **control role** holds a replica of the cluster state and takes part in decisions. The **host role** runs workloads and engines. A node has either or both (D9). |
| **Organisation** | The isolation boundary between tenants. Organisations cannot see or affect each other (D11). |
| **Project** | A group of resources, members, keys and quotas inside an organisation. |
| **Resource** | Anything with an identity in the API: a VM, a container, a volume, a bucket, a lease, a route. Every resource belongs to one project. |
| **Workload** | A resource that runs: a VM, a container, a service, a model, an environment. |
| **Environment** | An ephemeral workload: a Linux sandbox, a desktop, a mobile device or a browser session. |
| **Request** | A project's ask for an environment. It waits in the queue until capacity is free. |
| **Lease** | A granted request: the right to use one environment until a deadline, with its own scoped key. |
| **Volume** | A block device or filesystem with a lifetime of its own, attachable to a workload on any node. |
| **Managed service** | A storage or model service Canaveral runs for a project: a bucket, a database, a share, a model endpoint. |
| **Engine** | The third-party software that implements a data path (an S3 server, PostgreSQL, a block replication layer, an inference server), installed and supervised by Canaveral. |
| **Driver** | The part of the host role that runs one kind of workload on one kind of node (Apple virtualisation, KVM, containers, Android emulator, iOS simulator, browser). |
| **Target** | Something a client reaches into: an environment or a permanent VM. |
| **Capability** | One thing a client can do with a target (files, terminal, display and so on), defined once for every kind of target. |

"Host" is used for the role and for a node that has it. "Controller",
"runner", "satellite", "application" (as an identity) and "machine" (as an API
resource) are 0.9 terms and are not part of this design.

## System shape

```text
 Separately deployed clients (all use the one API)
 ┌───────────┬─────────┬──────────┬─────────────┬───────────────────┬──────────┐
 │ Dashboard │   CLI   │   MCP    │   SDK       │ Terraform, GitOps │ CI hooks │
 └─────┬─────┴────┬────┴────┬─────┴──────┬──────┴─────────┬─────────┴────┬─────┘
       └──────────┴─────────┴──── API ───┴────────────────┴──────────────┘
                                   │
 ┌─────────────────────────────────┼────────────────────────────────────────────┐
 │ canaverald on every node        │                                            │
 │                                                                              │
 │  Control role (1, or 3+ nodes)         Host role (any node)                  │
 │  ┌──────────────────────────────┐      ┌──────────────────────────────────┐  │
 │  │ API · identity and tenancy   │      │ node agent: inventory, budgets   │  │
 │  │ replicated cluster state     │ ───▶ │ drivers: VMs, containers,        │  │
 │  │ scheduler · queue · quotas   │      │   devices, browsers              │  │
 │  │ reconcilers · failover       │ ◀─── │ engines: storage, databases,     │  │
 │  │ pipelines · ingress config   │      │   models, ingress                │  │
 │  └──────────────────────────────┘      │ guest channel to each target     │  │
 │                                        └──────────────────────────────────┘  │
 └──────────────────────────────────────────────────────────────────────────────┘
        Encrypted mesh between all nodes: control traffic, storage, workload networks
```

A single machine runs both roles and is a full installation. A larger
installation may add host-only nodes and control-only nodes. A control-only
node is cheap, which makes it the natural tiebreaker for a two-machine
installation (see [clustering](#clustering-and-failover)).

A control node dedicated to one organisation may run tenant containers
(D43). The containers share the host kernel with the cluster CA key and the
control database. A kernel or container runtime escape can expose the key
and every organisation's state in that database. Operators who host more
than one organisation should keep control nodes free of tenant containers.

### Control role

The control role owns intent and never executes workloads:

- **The API**, the only way in (see [clients](#clients-and-the-api)).
- **Cluster state**: every resource's desired and observed state. It lives in
  a SQLite database on each control node, and changes are agreed between
  control nodes with the Raft protocol, built into the daemon (D24). A change
  is applied to the copies only after Raft has committed it. One
  control node is a cluster of one. There is no external database to install,
  and a host-only node holds no copy.
- **Identity and tenancy**: organisations, projects, members, keys and quotas.
- **Scheduler and queue**: decides which node runs what, admits waiting
  requests, enforces budgets and quotas, and chooses what to preempt.
- **Reconcilers**: one per resource kind, each comparing desired with observed
  state and issuing idempotent work to nodes.
- **Failover**: detects lost nodes, fences them and restarts their permanent
  workloads elsewhere, or asks the operator when it cannot decide safely.

### Host role

The host role owns one machine's resources and executes:

- **Node agent**: reports inventory and health, enforces the node's budgets and
  carries out work issued by the control role.
- **Drivers**: one per workload kind per platform, all behind one driver
  interface. A driver declares what it can run and which capabilities its
  targets support.
- **Engines**: installs, configures, supervises and upgrades the third-party
  engines this node has been given a role for.
- **Guest channel**: the node's link to the agent inside each target.

A node keeps running what it already runs when it cannot reach the control
role. It takes no new work, and workloads that are protected by failover stop
themselves when their lease on the cluster expires
(see [fencing](#fencing)).

## Clustering and failover

The first node creates an installation. Another node joins with a short-lived
join token from the dashboard or CLI. Joining enrols it in the mesh, gives it a
node identity and adds it to the cluster state with no roles or budgets beyond
the defaults the operator chose.

### Two kinds of loss

The owner chose automatic failover that works at any size, with operator
approval where no quorum can exist (D6). Losing a node can mean two things,
and they are handled separately:

- **Losing a host**: the workloads on that machine are gone. The question is
  whether to restart them elsewhere.
- **Losing a control node**: a replica of the cluster state is gone. The
  question is whether the cluster can still decide anything, which needs a
  majority of its control nodes.

| Control nodes | A host-only node is lost | A control node is lost |
| --- | --- | --- |
| 1 | Automatic failover of its workloads | Nothing can be decided until it returns. Other nodes keep running what they run, except that failover-protected workloads stop about 90 seconds after their last [lease](#leases-and-timing) renewal and start again on its return. If it never returns, the cluster state is restored from backup. |
| 2 | Automatic while both control nodes can form a majority | No majority is left. A host that reaches a control node reporting no majority keeps running unless that voter holds a durable pin for the host's own pending loss. In that case the host stops at its deadline and its workloads stay down until the majority returns or the operator approves [recovery](#recovery-by-approval). The survivor proposes recovery and waits for approval. |
| 3 or more | Automatic while a majority remains | Automatic while a majority remains. |

A two-machine installation that wants failover without approval adds a
control-only third node.

### What can fail over

A permanent workload is restarted elsewhere only when both hold:

- **A compatible node has room.** Compatible means the same CPU architecture
  and a driver for the workload. A Linux VM built for Apple silicon does not
  restart on an x86 machine, and a macOS VM restarts only on another Mac.
- **Its data is usable there.** The workload is stateless, or each of its
  volumes has a copy that the storage engine reports as in sync and can
  promote, or lives on a node that is still up. A stale or read-only copy is
  not enough.

Otherwise the workload waits for its node and is never started a second time.
Ephemeral environments are not failed over; their leases end and their
requests may be queued again.

### Fencing

Starting a workload on a second node while the first still runs it corrupts
data. A lost node cannot be asked to stop, and its daemon may be hung while its
workloads keep running, so fencing cannot depend on the lost node's daemon.
Canaveral layers three mechanisms:

1. **Storage exclusion** is the authority for data. Before a volume is
   attached anywhere else, its storage engine revokes the old node's right to
   write and confirms it. An engine that cannot exclude the old writer cannot
   back a failover-protected volume.
2. **Network exclusion.** The lost node's mesh key is revoked, which ends its
   existing sessions as well as new ones and cuts it and its workloads off
   from project networks, storage and ingress. Every node fails closed: a
   node whose own lease has run out stops acting as ingress and as a relay,
   and a node that regains its lease applies every revocation it missed
   before it carries traffic again. The check sits in the mesh layer and does
   not depend on the daemon being responsive. Exclusion counts as confirmed
   when the revocation is committed and every other node has either applied
   it or run out of lease.
3. **Self-stop.** A failover-protected workload runs under a small supervisor
   process, separate from the daemon, that stops the workload when the node's
   lease runs out (D31). Release 0.9 supervises leased devices this way. The
   stop is a forced power-off that completes within a fixed time, not a
   graceful shutdown. Before a machine sleeps, its supervisors pause the
   protected workloads, and after waking they resume them only once the lease
   has been checked.

A replacement starts only after storage and network exclusion are confirmed.

Two limits remain and are stated, not hidden. A machine that is frozen with no
warning and thawed after its deadline may run a workload for a moment before
its supervisor acts. And network exclusion does not cover what a workload
sends straight to the internet through its node's own connection. Storage
exclusion bounds the damage to data in both cases; a workload whose outside
effects must never happen twice needs its own guard.

### Leases and timing

With the defaults, a replacement runs about two minutes after a failed node's
last heartbeat (D30). That figure assumes heartbeats and control decisions
are not themselves delayed and that exclusion is confirmed promptly; a slow
storage engine or other unreachable nodes lengthen it. An operator can change
the figures per installation within bounds that keep the guarantee below.

| Moment | Default | What happens |
| --- | --- | --- |
| Heartbeat | every 5 s | A node reports to the control role. Each renewal extends the node's lease. |
| Suspect | 15 s without a heartbeat | Nothing new is placed on the node. |
| Lease end, on the node | 90 s after it sent its last renewed heartbeat | Supervisors stop the node's failover-protected workloads. |
| Lost, in the cluster | 90 s without a renewal, plus a 15 s margin | The control role records the node as lost, then excludes it and starts replacements. |

**The guarantee.** A failover-protected workload never runs on two nodes at
once, and a node never keeps running a workload the cluster has replaced.
The only exceptions are the ones this document names: an operator who lists
a live machine as down, a machine frozen without warning, and what a
workload sends straight to the internet.

**The protocol is a checked model, not this prose.** Three independent
reviews of earlier wordings of these rules each found a sequence of events
that broke the guarantee. Prose is therefore not accepted as the
specification. The first deliverable of phase 1 is a formal model of the
lease protocol, checked exhaustively for small clusters, kept in the
repository beside the code, and no failover code is written before it
passes. The model must hold the guarantee under crashes, any network split
including one-way and flapping ones, delayed and reordered messages, a hung
daemon, sleep, and bounded clock drift, and it must cover at least these
cases, each of which a review raised:

1. Acknowledgements for one majority round arriving at different moments
   while different control nodes hold promises. A promise and an
   acknowledgement must exclude each other for a whole round.
2. A control node whose clock runs faster than a host's, and the time a
   forced stop takes after a deadline.
3. A host whose list of control nodes is out of date, a change of control
   membership in progress (both lists count), and promises from a control
   node that has since been removed.
4. A renewal tied to a majority round that began after the heartbeat
   arrived, to the heartbeat's original send time, and to the node's current
   incarnation, so a late or repeated message renews nothing.
5. A deposed leader that still receives heartbeats.
6. A maintenance lease whose request is lost in a crash before it is
   committed or before a node hears of it, and a host-side stop bound for
   maintenance leases too.
7. A node that ran out of lease, gets a new one, and has not yet applied a
   revocation it missed.

**Derived protocol and verification status.** The
[lease model](../models/lease/README.md) checks the following under its stated
finite bounds. D30 and D31 remain the timing and cut-off decisions.

- **Only a leader with a current majority renews.** Design requirement:
  a control node that loses its majority stops renewing leases. It signs
  a grant only for a renewal entry it appended in its own term, that a
  majority stored and that it committed and applied, and only with
  contact to a majority confirmed after the renewal's heartbeat arrived
  and within a freshness bound. Checked on bounded schedules: the leader
  never signs an inherited grant entry (signing one breaks the check),
  and it signs only when a majority acknowledged a round sent at its
  current clock reading, so a leader whose contact predates that reading
  sends no grant and removing the guard sends one. The model sends a
  grant only on applying a committed entry whose stamp is a heartbeat
  the leader received; that ordering is part of the model's structure,
  not a separate mutation check. The ordinary-renewal model checks the
  own-term rule exhaustively within its bounds, with commit and apply as
  inputs. **Not checked:** freshness finer than one clock reading (a cut
  within that reading is not distinguished, and a witness shows the
  isolated leader signing), the freshness bound itself, discarding
  acknowledgements after an observed loss of contact, and freshness in
  the ordinary-renewal model. The signing contract makes these
  implementation requirements with tests. The guarantee is shown not to
  rest on freshness in two checked cases only: the stale-contact
  schedule with the guard removed, where the isolated grant is
  delivered, and the same-reading cut, where the guard passes despite
  isolation. In both, deadlines run from the heartbeat's send time.
- **Armed only where it matters.** Self-stop applies only to
  failover-protected workloads in an installation with at least one other
  node. A single machine never stops its workloads because its daemon restarted.
- **Pending Raft refinement.** Renewal and loss are immutable log entries.
  A renewal binds a heartbeat the leader has already received. The host
  uses the original send time and rejects authority for a previous
  incarnation or epoch. An inherited entry applies with the committed log
  prefix; an inherited grant records its cut-off but is never signed.
- **No majority, no stopping (D31).** A voter without fresh proof of
  majority contact can promise to a host. Half the voters in one list
  must answer the same challenge for that host to continue an already
  running workload. One promise suffices with two voters and is
  insufficient with three. A promise cannot start a stopped workload.
  Before replying, the voter durably reserves the host through the
  promised deadline and forced-stop tail. It cannot store a loss for
  that host while the reservation is live.
- **Durable pins.** A voter storing a loss pins its log index and the host
  being declared lost before acknowledging the write. It cannot promise
  to that host until it applies the committed entry at that index. Time,
  restart, and a local log overwrite do not release the pin. It can still
  promise to other hosts. If the target reaches only voters that cannot
  give it a blocking set because of its own pin, it stops at its deadline
  and its workloads stay down until a majority returns or recovery is
  approved.
- **Replication can wait.** A loss may have to wait for a voter's existing
  reservation on the target host. That voter can issue further promises
  while it lacks fresh majority evidence. The loss and later entries
  behind it can stall if an accepting majority cannot be assembled. A
  voter that receives continuous fresh majority evidence drains its last
  reservation without issuing another. Quorum probes can check a matching
  prefix without storing the deferred loss. Continued replication also
  needs a stable leader and delivery.
- **Proven by finite induction in the reservation abstraction.** Joint
  decisions require separate majorities of both lists. A host may learn the
  new list before finalisation. An old-list
  promise cannot count towards its new-list threshold. An old majority
  must seal its old promise authority before the new list acts alone.
  An unsealed removed voter can still answer a stale host.
- **Pending Raft refinement.** Before proposing a fresh loss, the leader
  waits from the later of its local applied grant cutoff and its
  installation, within bounds for drift, wake error, watchdog latency
  and forced stop. Committing and applying an inherited decision does
  not rerun this wait. Maintenance-grant installation and missed
  revocation catch-up remain to be checked in the composed protocol.
- **Assumed.** Authenticated messages, a durable serialized control log,
  monotonic controller clocks that keep counting across process restart,
  and a supervisor that can stop protected execution within its configured
  time even when the daemon hangs. Real clocks and watchdog behaviour have
  to meet these assumptions before the default timings can be used.
- **Proven by finite induction in separate timing layers.** The
  ordinary proposal wait and the promise reservation each cover the
  forced-stop tail under their configured clock and supervisor bounds.
  Their composition with the Raft wire model is pending.
- **Pending.** The Raft refinement does not cover all membership and
  crash schedules. Timed recovery is inductive for the checked fixed
  rosters. Cross-epoch return is witnessed in a bounded recovery
  schedule and still needs a refinement for actual Raft admission.
  Native storage exclusion, mesh enforcement and wake behaviour still
  need acceptance on real machines.

In practice, subject to the model and native acceptance gates:

- **One control node.** If it goes down unexpectedly, hosts cannot distinguish
  its failure from their own isolation. They stop protected workloads about
  90 seconds after their last renewal and can start them again when the
  control node returns. An installation that protects workloads should run
  three control nodes.
- **Two control nodes.** If they lose contact or one goes down, a host can
  keep an already-running protected workload running with a valid promise
  from either voter. A host that reaches neither stops at its deadline.
  The pending-loss case follows the durable-pin rule above.
- **Three or more control nodes.** Hosts that can renew through the majority
  carry on. A host on an isolated minority side stops its protected workloads
  when it can obtain neither a renewal nor the required set of promises.
  The majority can replace them after the loss and fencing requirements are met.

A host that reaches no control node follows its own lease deadline. The
alternative of relying on what peer hosts can see is deferred until after
the phase 1 proofs (A11).

### Recovery by approval

When the control role has lost its majority and cannot get it back (one of two
control nodes is gone, or two of three), the survivors cannot commit a change
and cannot tell a dead peer from an unreachable one. Approval is therefore not
an ordinary change. It is a forced recovery in which the operator states which
machines are really down:

- The operator approves the recovery on one surviving control node, the
  **recovery node**. It shows what it would restart, and the approval lists
  the machines the operator states are powered off or disconnected.
- The recovery node acts only after every control node that is not on that
  list has acknowledged this recovery and this list. Before it replies, a
  survivor durably gives up its authority in the old epoch, so that it can
  never again help form a majority there, even after a crash and restart. A
  survivor that cannot be reached must come back or be added to the list by
  the operator. A control node takes part in at most one recovery of an
  epoch, its own included, so two survivors can never both recover.
- The recovery node then makes itself the only control node, starts a new
  **recovery epoch**, revokes the mesh keys of the listed nodes and carries
  out the failover. The survivors that acknowledged join it as new members.
- The epoch is a number kept with the cluster's identity in the cluster state
  and on every node, and every message between nodes carries it. A node from
  an older epoch is refused and told to [rejoin](#a-node-returns).
- If the operator lists a machine that is in fact running and only
  unreachable, both sides may run the same workload until they reconnect,
  because that machine may be holding promises. Canaveral cannot rule this
  out, and the approval prompt says so. A volume whose engine excludes the
  old writer is still protected.

### A node returns

A node that was recorded as lost, or that comes from an older epoch, is let
back in automatically, and its old data is kept (D32):

- It cannot use the mesh, because its key is revoked. It returns over the
  same authenticated TLS path a joining node uses, proving its node identity.
- It returns as a new incarnation of the node. Commands addressed to its
  earlier incarnation are rejected, however late they arrive.
- It reports what it still runs. It stops every workload the cluster state
  does not currently assign to it and detaches its volumes, and it is given a
  new mesh key and its roles only after it has confirmed that against the
  current revision of the cluster state. Until then nothing found on it is
  treated as current. Leftovers of ephemeral
  environments are swept.
- A control node from the current epoch catches up from the others. A node
  from an older epoch discards its copy of the cluster state and joins as a
  new member.
- Its old copies of volumes are never deleted automatically. They are kept,
  marked as stale copies and left unattached, until the storage engine has
  resynchronised them from the current copy or the operator discards them.

### What phase 1 must prove

Before any stateful workload is failed over, the model of the lease protocol
passes its checks, including the forced recovery and the return of a node,
and the following are shown on real machines with a stateless VM, on both
Macs and Linux, with timestamps from both sides:

1. Three control nodes, one host powered off: the replacement runs within the
   stated time.
2. A host cut off from the network but still running: its supervisor stops
   the workload before the replacement starts. Repeated with the daemon
   paused and with the daemon killed.
3. A host put to sleep past its deadline and woken: the workload was paused
   before sleep, does not run on waking, and the node has no mesh access.
4. A deposed leader that still receives a host's heartbeats renews nothing,
   and the host stops on time.
5. Control nodes that lose and regain the leader in turn, and a split in
   which messages pass in one direction only: no host keeps a workload that
   was replaced.
6. A leader change and a change of control membership inside one lease
   period: no node is recorded as lost early.
7. Two control nodes split from each other with no pending loss pin: both
   keep running and nothing is failed over. Repeat with a pin to show
   that only the affected host has to stop. One control node is then
   powered off, recovery is approved on the other,
   and when the first is switched on again it rejoins by itself and no
   duplicate remains.
8. Two of four control nodes lost and recovery started on both survivors: at
   most one proceeds. A survivor that crashes after acknowledging a recovery
   cannot help form a majority in the old epoch when it restarts. A returning
   node from the old epoch is refused until it has rejoined and confirmed its
   cleanup, and a command sent to its earlier incarnation is rejected.
9. An ingress or relay node that misses a revocation stops forwarding when
   its own lease runs out, and applies the revocation before it forwards
   again.
10. A single control node stopped for planned maintenance: no host stops a
    workload. A crash before the maintenance lease is committed, or before a
    host has acknowledged it, leaves every lease as it was. Stopped without warning for longer than the lease: protected
    workloads stop and are started again on its return.
11. A soak test on an ordinary home network with the default timings and no
    false failover.

Stateful failover in phase 4 additionally needs each storage engine's writer
exclusion shown the same way.

Failover, volume attachment and the deletion of persistent data are the places
where Canaveral stays strict and never guesses (D18).

## Networking

### Mesh

Canaveral builds its own encrypted overlay between its nodes when they join
(D10). It carries control traffic, storage traffic and workload networks, and
it works across home networks, offices and cloud machines without the operator
arranging a VPN.

The overlay is WireGuard, managed by Canaveral (D25). A Linux node uses the
kernel's WireGuard. A Mac runs a userspace WireGuard inside the daemon. The
control role holds every node's public key and known addresses, tells each
node which peers to accept, and rotates and revokes keys. No operator edits a
WireGuard configuration.

Nodes connect directly where they can. Each node learns its own outside
address from a node it can reach and tries to open a direct path to its
peers. Where that fails, a reachable node relays (D26). It passes on the two
nodes' own WireGuard packets as they are, so it cannot read them; traffic is
not routed through the relay's own tunnel. An installation therefore needs at least one node that
the others can reach: a public address, a forwarded port, or the same local
network. A small control-only node on a cloud machine fills that role and is
also the tiebreaker for a two-machine installation. Canaveral does not depend
on a relay or discovery service run by anyone else.

A joining node cannot use the mesh yet. Its join token names a reachable
control node and that node's public CA certificate. The first exchange runs
over an ordinary TLS connection to that node. Each control node keeps its own CA
private key locally and publishes its public CA certificate to the replicated
trust bundle. The issuing control node is recorded when activating a node.
Node certificates are short-lived. Removing a control node or taking away its
control role drops its CA in the same commit (D34). Peers need the updated
bundle before accepting certificates issued by a new control node.

A member advances automatically when a majority of its last verified
control set signs the next checkpoint. A sole voter is a majority of one,
and operators can see which members have confirmed the current set.
Someone holding the first node's CA key could mislead a member that was
offline since before the installation grew (D35).

### Workload networks

Each project gets a private network that spans the cluster. Workloads in a
project reach each other by stable name on any node. Networks of different
projects and organisations are separate by default. Control commits distinct
IPv4 prefixes for projects and a separate slice within each prefix for each
host incarnation. Hosts route those slices over the existing WireGuard mesh
with project filtering on both ends (D38).

Service names give all ready and reachable replica addresses in the project.
The resolver lists local replicas first and rotates each group independently
for each querying attachment and name (D39). Bounded DNS over TCP carries a
full answer of up to 32 addresses when UDP would truncate it (D40).

The single-voter executor reads committed project endpoint and prefix evidence
from a dedicated snapshot path with no ReadIndex. It admits eight active
projects per node, with one request per project every 700 ms and 64 accepted
reads per node per five seconds (D42). Multi-voter reads need proof of current
authority and applied clock freshness within the consumer margin.

An ephemeral environment starts with no route to its node, to other
environments or to the mesh. A request states the access it needs (public
internet, named project services, a tunnel to the lease holder), within what
the project allows.

### Ingress

Canaveral runs its own ingress on the nodes the operator chooses (D16). A
route attaches a hostname or a TCP port to a service or to a port of an
environment, and Canaveral handles routing and TLS certificates. Every route
has one of three audiences: public, signed-in members of the project, or
mesh-only. A preview of an agent's work is an ordinary short-lived route.

For installations with no public address, a **tunnel provider** publishes a
route through an external edge instead. Providers are adapters behind one
interface.

The project connection cap applies across the installation (D49). The
control role commits equal per-node shares across a project's ingress nodes.
The lowest node ID receives the remainder. A lone node receives the entire
cap. During a change, retained nodes continue at the smaller of the old
and new shares. New nodes wait until incompatible grants expire. A reduced
cap takes effect once those grants fit the new split. Uneven traffic can
exhaust an individual node's share while another node still has room. The
route reports that refusal to the project.

A public HTTPS route reserves a name when control verifies the project's
generation-bound DNS TXT record at `_canaveral.<hostname>` (D53). Pending claims consume capacity in
their own project. All verified names share the operator's reserved web
listeners on allowlisted addresses (D54). Each name has one managed
certificate order for its selected ingress nodes. Control rechecks DNS
before ordering or renewing, commits order attempts against rolling limits,
and encrypts private keys before committing them (D55–D58). The CLI uses
the public HTTP API (D59).

The ingress engine and the first tunnel provider are
[adopted defaults](#adopted-defaults) (A3).

## Storage

Storage is a first-class resource that any node can provide, separate from
compute, so that a workload can run wherever there is room while its data
lives elsewhere (D5).

| Resource | What it is | Notes |
| --- | --- | --- |
| **Volume** | A block device or filesystem for VMs and containers | Local to a node, served to another node over the mesh, or replicated between nodes |
| **Image** | A VM disk, container image, device image or model | Stored once, distributed to the nodes that need it, cached and garbage-collected |
| **Bucket** | S3-compatible object storage | Created per project with its own keys |
| **Database** | A managed database instance | Created per project with credentials, backup and restore |
| **Share** | A network filesystem (NFS, SMB) | Created per project, mountable by workloads and by devices on the mesh |

For each storage role the operator says which nodes contribute and how much.
A volume has a placement policy: one copy on a named node, one copy anywhere,
or several copies on different nodes. Only volumes with more than one copy, or
with a copy that survives the lost node, allow failover, and only when that
copy is in sync and its engine can exclude the old writer (see
[what can fail over](#what-can-fail-over)).

**Backup** is separate from replication. Any volume, bucket or database can be
backed up on a schedule to another node or to an external S3 target, and
restored to a new resource.

**Engines are pluggable** (D7). Each storage kind has one interface (create,
attach, snapshot, replicate, back up, restore, report health) and at least one
engine behind it that Canaveral installs and runs itself. An operator can
choose another engine or point Canaveral at storage they already run. The
first engine for each kind is an [adopted default](#adopted-defaults) (A3),
confirmed or replaced by the real-hardware trial of the phase that builds it.

Macs cannot run most of these engines natively. A Mac contributes storage
through a Linux VM that Canaveral runs for that purpose, or contributes
compute only.

## Capacity and scheduling

The operator sets, centrally, what each node provides and how much (D1, D13):

- **Roles**: which workload kinds and engines the node offers (VMs,
  containers, mobile devices, browsers, models, each storage kind, ingress).
- **Budgets**: how much CPU, memory, disk and GPU each bucket may use on that
  node, and how much stays free as headroom for the machine itself.

Budgets are edited from the dashboard, the CLI or config files and live in the
cluster state. A node has no local configuration beyond its identity and how
to reach the cluster.

Each node has one capacity ledger. Every workload reserves from it before it
starts, whatever its kind, so two workloads can never be promised the same
memory.

- **Permanent workloads** reserve from the node's permanent budget when they
  are placed and keep the reservation while they exist.
- **Ephemeral requests** queue for the ephemeral budget. The queue is durable,
  ordered by priority and fair between projects, and every request has a
  deadline and can be cancelled.
- **Quotas** bound what an organisation and a project may hold and how much
  they may have waiting.
- **Preemption** (D13): a request may be marked preemptible. A preemptible
  environment can be stopped early, with notice, when a permanent workload
  needs the capacity to fail over or when a higher-priority request arrives.
  An environment that is not preemptible keeps its allocation until its
  deadline.
- **Failover reserve.** The two budgets are limits on one ledger, not separate
  pools. The operator may let permanent workloads that are failing over take
  a stated part of a node's ephemeral budget, which is what preemptible
  environments make room for. Without a reserve, a failover needs free
  permanent budget on the target node. Only preemptible environments may
  occupy the reserve, so a failover is never blocked until a non-preemptible
  environment's deadline.

CPU architecture is a hard placement constraint: a workload runs only on a
node whose architecture matches its image. GPU and unified memory are
scheduled explicitly, as their own budget, not inferred from CPU and memory.

## The ephemeral bucket

Four kinds of environment (D4):

| Kind | What the holder gets | Runs on |
| --- | --- | --- |
| **Linux sandbox** | A disposable Linux machine with a shell, files and controlled network | A microVM: Firecracker on Linux nodes, Apple virtualisation on Macs (D28) |
| **Desktop** | A Linux, macOS or Windows desktop driven by screen, input and accessibility | Linux desktops anywhere; macOS on Macs; Windows on Linux nodes |
| **Mobile device** | An Android emulator or iOS simulator | Android on Linux or Mac nodes; iOS on Macs |
| **Browser session** | A real browser driven through an automation API | Linux or Mac nodes |

### Lifecycle

```text
request ──▶ waiting ──▶ admitted ──▶ ready ──▶ released | expired | preempted ──▶ destroyed
   │           │
   │           └─ cancelled | deadline passed
   └─ refused (over quota, nothing can ever satisfy it)
```

1. A client holding a project key sends a request: the kind, what it should
   run, its size, how long it is needed, the access it needs, a priority and
   whether it may be preempted. The request carries a client-chosen ID, so
   sending it twice returns the same request.
2. The request waits until a node has room, then becomes a lease with a
   deadline and a key valid only for that environment.
3. The holder uses the environment through the [capabilities](#reaching-into-a-target),
   renews the lease if it needs longer, and releases it.
4. On release, expiry or preemption the environment is destroyed and its
   capacity returns to the budget. If the node cannot confirm the destruction,
   it keeps trying, and a sweep removes anything that outlives its lease.

### Saying what you want

A request is free-form within the project's quota (D17). It can name any
image, device model or OS version available in the installation and any size.
A project may also keep named templates as a convenience (a saved request with
defaults), but a template is never required and is not a permission system.
Organisation and project policy limits what is allowed: maximum size and
lifetime, which image sources may be used, which network access may be asked
for.

### Isolation

An environment is isolated from its node and from every other workload by a
virtual machine boundary, not by a shared kernel. One platform cannot do this:
an iOS simulator is an ordinary process of the Mac's user, with that user's
files and network, and cannot be fenced from the Mac. A simulator on a Mac
node is therefore a **shared-host** workload: it is offered only when the
node's operator opts in, only for code the organisation trusts, and never as
if it were isolated. A node that offers shared-host workloads must hold
nothing they could use against the cluster beyond the node's own identity.
A Mac that offers simulators serves one organisation (A5). Running simulators
inside macOS guests would isolate them properly, but Apple allows two guests
per Mac, so it is not the default.

## The permanent bucket

Four kinds of workload (D3), plus the [storage](#storage) resources:

| Kind | Notes |
| --- | --- |
| **Linux VM** | With or without a desktop. Any node. |
| **macOS VM** | Macs only, at most two per Mac at a time. Apple's macOS licence sets that limit and restricts offering macOS guests to others as a service, so an operator who serves several organisations must check the licence. |
| **Windows VM** | Linux nodes with KVM. The operator supplies the licence and install media. |
| **Container or service** | One or more containers with ports, volumes, health checks, a restart policy and a replica count. Containers need a Linux kernel, so a Mac runs them inside a Linux VM. On a node shared by several organisations, each organisation's containers run inside that organisation's own VM; on a node dedicated to one organisation they run directly (A4). |
| **Model** | A model served as a long-lived endpoint (see [models](#models)). |

Every permanent resource has a desired state in the cluster. Reconcilers keep
reality matching it: they start what should run, restart what crashed, move
what must move and report what they cannot fix.

### Three ways to edit the same state

The owner asked for both imperative and declarative use, with GitOps and a
Terraform provider (D12):

- **Directly**: the dashboard, CLI and API create and change resources one at
  a time.
- **Stack files**: a file describes a set of resources for one project. The
  CLI applies it and can export the current state back to a file.
- **GitOps**: a project is linked to a repository and path. Canaveral applies
  the stack files there when they change and reports drift.
- **Terraform**: a provider maps Canaveral resources to Terraform resources.

All four write the same resource model through the same API. A resource
records which of them manages it, so that a change made in the dashboard to a
resource managed from git is reported as drift, not silently overwritten.

## Reaching into a target

Clients reach into a target through **capabilities**: one contract each,
identical for every kind of target (D15).

| Capability | Operations |
| --- | --- |
| Files | list, stat, read, write, upload, download, delete |
| Terminal | open, attach, resize, write, reconnect, close |
| Commands | run, inspect, cancel |
| Display | open a view, receive frames, close |
| Input | pointer, keys, text, gestures |
| Accessibility | tree, query, act |
| Apps | install, launch, terminate, list |
| Network | tunnel, forward |
| Lifecycle | start, stop, restart, snapshot, restore |

A target advertises which capabilities and operations it supports. A client
uses the same call on every target, and an unsupported operation returns one
stable error, never a platform-specific one.

Three ways a target implements them:

1. **The Canaveral guest agent.** One agent, written in Rust and built for
   Linux, macOS and Windows, runs inside a VM, speaks one protocol to its node
   and implements every capability the platform allows. This is the full
   experience.
2. **A host-side adapter**, for targets that cannot run an agent. Android
   emulators, iOS simulators and browser sessions get an adapter in their
   driver that presents the same contracts.
3. **Standard protocols as a fallback.** An image without the agent still
   works with reduced capabilities, provided it runs the standard service and
   accepts a credential: shell, commands and files over SSH, display and input
   over VNC or RDP. Canaveral injects the credential at first boot where the
   image supports that, and otherwise the user supplies one. Users can
   therefore bring most existing images without rebuilding them.

Capability traffic goes through the API and the target's node, so a client
never needs a network route to the target to use a capability. Traffic to
what a workload serves is separate and goes through
[workload networks and ingress](#networking).

## Models

A model is a managed service (D20). A project picks a model and an engine.
Canaveral places it on a node with a suitable GPU or memory budget, downloads
and verifies the weights, keeps it running and exposes an OpenAI-compatible
endpoint with per-project keys. A model can unload when idle and reload on
demand so that it does not hold a GPU it is not using. Engines are pluggable
like every other engine; the first one is an
[adopted default](#adopted-defaults) (A3). There are no one-off model jobs.

## CI/CD

Canaveral serves CI/CD in two ways, and the user chooses (D21):

- **Runners for GitHub.** Canaveral registers short-lived, single-job runners
  with GitHub Actions. Each job gets a fresh environment that is destroyed
  afterwards. Workflows stay in GitHub and Canaveral is the compute. The
  integration is an adapter, so other CI systems can follow.
- **Canaveral pipelines.** A pipeline is a graph of steps. Each step runs in
  an ephemeral environment and may produce artifacts, deploy to permanent
  resources or call another pipeline. Pipelines are built visually from blocks
  in the dashboard and stored as files, so they can also live in git. There
  is one documented file format, which the block editor reads and writes
  without loss (A10). A
  pipeline is triggered by a repository event, a schedule, the API or a
  person.

Both use the same queue, quotas and environments as any other ephemeral
request.

## Identity and tenancy

An installation can host several organisations that must not see or affect
each other (D11).

```text
Installation
└── Organisation            isolation boundary; quotas; members
    └── Project             resources, keys, quotas, private network
        └── Resource        VM, container, volume, bucket, lease, route, ...
```

| Identity | What it is | Authority |
| --- | --- | --- |
| **Operator** | A person who runs the installation | Nodes, roles, budgets, engines, organisations. No access to an organisation's data by default. |
| **Member** | A person in an organisation | A role per project: owner, member or viewer |
| **Project key** | A credential for an automation: an agent, a CI job, Terraform | Scoped to one project and to named actions |
| **Lease key** | Issued with a lease | That one environment, until the lease ends |
| **Node identity** | Issued when a node joins | Lets the node take part in the cluster; grants nothing in the API |

People sign in with local accounts first; OpenID Connect follows, so that an
organisation can use its own identity provider (A7). An operator who needs to
read an organisation's data takes a break-glass grant that is recorded and
visible to that organisation (A9).

Workloads and pipelines get their secrets from a **secret** resource that
belongs to a project. Secrets are encrypted in the cluster state and injected
when the workload starts, and no external secret manager is required (A8).

A credential valid at one level grants nothing at another. Isolation between
organisations applies to scheduling (quotas and fairness), networking
(separate networks), storage (separate keys and volumes) and placement.

## How Canaveral behaves under uncertainty

Self-healing is the default (D18):

- Every mutating API call accepts a client-chosen ID and is safe to send
  again. A lost reply is retried, not parked for a person to resolve.
- Reconcilers run continuously. A workload that should exist and does not is
  started; one that exists and should not is removed.
- Each node sweeps for leftovers of ephemeral environments (processes, scratch
  disks, device instances) that no resource in the cluster state claims, and
  removes those it can prove it created. A node sweeps only against cluster
  state it has confirmed is current. The sweep never removes persistent data:
  a volume, bucket or database is deleted only on a deletion recorded in the
  cluster state.
- Capacity is recovered automatically once a node confirms a workload is gone.
  If a node is lost, its reservations are released when the node is fenced.

Canaveral stops and asks only for:

- failover without quorum;
- attaching a volume that may still be attached elsewhere;
- deleting persistent data, or anything it cannot prove it created.

Every such stop appears as a named condition on the resource with the choices
available, in the dashboard and the API.

## Clients and the API

The daemon exposes one versioned API and nothing else (D14). It is
resource-oriented: every kind of resource is created, read, changed, listed,
watched and deleted the same way, and streams (terminals, display, logs,
events) use one streaming transport. The API is HTTP and JSON described by
OpenAPI, with WebSocket for streams (A6). The API description is the contract
from which the SDK and reference documentation are generated.

| Client | Language | Notes |
| --- | --- | --- |
| **Dashboard** | TypeScript | A web application that talks only to the API. Covers both buckets, storage, nodes and budgets, the queue, live screens, pipelines (the block editor) and administration. |
| **SDK** | TypeScript first | Generated from the API description, with hand-written helpers for streams. |
| **CLI** | Rust, separate program (D50) | `canaveral`, for operators, scripts and CI. |
| **MCP server** | Rust, separate program (D50) | Lets coding agents request and drive environments through the public API. |
| **Terraform provider** | Go | Terraform's plugin framework is Go; this is the one component outside Rust, Swift and TypeScript. |

## Implementation

- **Core**: Rust, one binary, no runtime to install (D14). It contains both
  roles, the cluster state, the mesh control, the drivers and engine
  supervision. The implementation reading of D50 keeps local node commands in
  `canaverald`: serve, install and uninstall, enrolment, local status and
  recovery, version and state-format probes, and local worker entry points.
  These start or provision the API, use a node protocol, or operate on local
  files and processes. Commands for a running installation belong in
  `canaveral` and use the public API.
- **Apple virtualisation**: Swift, the native language of Apple's framework
  and of the existing package that has booted real guests. A helper process
  the Apple VM driver supervises.
- **Guest agent**: Rust, one codebase, built for Linux, macOS and Windows.
- **Everything visual**: TypeScript. Deploy the dashboard separately from the
  daemon (D50). Daemon-side embedding and static asset serving are removed.
  An HTTPS browser UI on a single node needs a gateway that serves dashboard
  files and forwards the API over TLS to the daemon. The daemon requires its
  configured origin scheme to match the listener scheme and sets Secure on
  session cookies only when the listener uses TLS.
- **Third-party engines** are separate processes that Canaveral downloads at
  pinned, verified versions and supervises. They are not linked into the
  binary.

The foundations chosen so far:

| Part | Linux node | Mac node | Decision |
| --- | --- | --- | --- |
| Cluster state | The openraft library with SQLite, inside the daemon | The same | D24 |
| Mesh | WireGuard in the kernel | WireGuard in userspace inside the daemon (GotaTun) | D25 |
| VMs and desktops | QEMU with KVM, driven directly by the daemon, not through libvirt | Apple's Virtualization framework through the Swift helper | D27 |
| Windows VMs | QEMU with UEFI firmware and a virtual TPM | Not available | D27 |
| Linux sandboxes | Firecracker | Apple's Virtualization framework, direct kernel boot | D28 |
| Containers | containerd with runc | containerd with runc inside a Linux VM | D29 |

Two cautions follow from these choices. openraft is still before version 1.0
and may change its interfaces between releases, so the daemon pins a version
and keeps it behind one internal interface. Firecracker runs Linux guests
only and has a deliberately small set of devices, so a sandbox that needs
more than a disk, a network and the agent channel runs under QEMU instead.
Both choices sit behind the driver interface and can be revisited with
measurements.

## Installation and updates

Two first-class routes (D22):

- **Install command.** One command on an existing Mac or Linux machine
  installs the binary as a service and either creates an installation or joins
  one.
- **Canaveral OS.** An image that turns a spare Linux machine into a node:
  flash it, boot it, join it. It has two system slots, updates by writing the
  inactive slot and falls back if the new one fails to boot.

In both cases the cluster updates its own nodes with signed releases, one node
at a time. A node is drained first where its workloads allow it, and an update
that fails its health check is rolled back. Engines are updated the same way,
separately from the daemon.

## Existing code

The owner decided to start the core fresh in this repository and port what has
proved itself, with no compatibility promise for 0.x (D19). Release 0.9 stays
as it is until its replacement exists. This document removes nothing by
itself.

| Disposition | What | Why |
| --- | --- | --- |
| **Port** | Swift virtualisation package (`VirtualMachines/`) | Booted Linux guests on real hardware; becomes the Apple VM driver's helper |
| **Port** | Apple ownership helper (`crates/apple-native`, source in `coordination/src/providers/apple-native.rs`) | Used in the real-hardware Apple trials; becomes part of the Apple VM driver |
| **Port** | Mobile lease supervisor (`crates/mobile-native`) and the Android and iOS logic in `coordination/src/providers/` | Leased real emulators and simulators; becomes the mobile drivers |
| **Port** | Rust guest agent and wire protocol (`crates/guest-agent`, `crates/guest-protocol`) | Ran in real Linux guests; becomes the base of the single agent |
| **Port** | Image builders (`tools/`, `crates/boot-bundle`) and Canaveral OS (`tools/canaveral-os`) | Still needed; Canaveral OS becomes first-class |
| **Port** | Capability contracts (`coordination/src/protocol/capabilities`) | The same idea, restated as part of the API |
| **Port** | Dashboard (`dashboard/`) | Kept as the TypeScript client, reworked onto the new API. Its Node gateway (`coordination/src/dashboard.ts`) is retired. |
| **Reference, then delete** | TypeScript controller, host, CLI and tests (`coordination/`) | Replaced by the Rust core; read for behaviour and edge cases |
| **Reference, then delete** | Rust runner path (`crates/apple-satellite`, `runner-client`, `execution-core`) | Its job merges into the host role |
| **Reference, then delete** | Model executor (`crates/model-execution`), host installer (`crates/host-installer`), libvirt guardian (`crates/libvirt-native`), signed update code | Useful logic for engine supervision, install, the KVM driver and updates |
| **Reference, then delete** | Windows guest worker (`coordination/src/guest/windows`) | No recorded run on real hardware; informs the agent's Windows build |
| **Remove** | Node guest worker and `seven-agent` service; both model job APIs (`/v1/jobs` and `/v1/model-jobs`); Hyper-V provider; Kubernetes node deployment; runner enrollment; the two-ledger mapping; legacy migration fixtures; the built dashboard copy in `canaveral/web` | Duplicates, leftovers or out of scope |
| **Reference, not ported now** | Qualification records and tooling (`qualification/`, `script/qualification.mjs`); warm pools; recording, live view and tunnels; events, usage and alerts | Set aside by the owner in favour of working VMs, containers, simulators and browsers (D33). See the note below the table. |
| **Subsumed** | Cold storage, device baselines, private previews, dashboard builds | Become volume moves and backups, snapshots, routes and pipelines |

D33 sets aside the four 0.9 features as built. It does not remove what the
target design defines in its own terms: the display, tunnel, snapshot and
restore capabilities of [reaching into a target](#reaching-into-a-target),
snapshots as a storage operation, and real-hardware trials as the bar for
"supported" all stand. Whether warm pools, recordings, usage figures and
alerts return is asked again once every workload kind runs on real hardware.

The roughly 80 contract documents under `docs/` describe 0.9. They stay as
reference for the code they describe and are replaced area by area as the new
core lands. They do not constrain the new design.

## Build order

The owner chose to build the cluster before the workload features (D23). The
order of the later phases is derived and may change.

| Phase | Result | Proven by |
| --- | --- | --- |
| 0. Foundation | The Rust daemon with both roles on one node, the API, organisations, projects and keys, the dashboard on the API, the install command | One Mac and one Linux machine each run a complete single-node installation |
| 1. Cluster | The checked lease model and its recovery-epoch extension, then joining, replicated state, the mesh, roles and budgets, the scheduler, node loss detection, fencing and failover decisions including two-node approval | One simple workload kind (a stateless Linux VM, under QEMU on Linux and Apple virtualisation on Macs) placed, moved and failed over, passing every item in [what phase 1 must prove](#what-phase-1-must-prove) |
| 2. Ephemeral | The queue, quotas, leases, preemption, the guest agent and capabilities; sandboxes, mobile devices, desktops, browsers | Each kind leased by an agent on real hardware |
| 3. Permanent | macOS and Windows VMs, containers and services, stack files, workload networks, ingress and tunnel providers | A multi-container service reachable at a public hostname |
| 4. Storage | Volumes (local, remote, replicated), images, buckets, databases, shares, backup; failover for stateful workloads | A VM on one node with a replicated volume on two others survives the loss of its compute node or of one storage node, with the old writer excluded |
| 5. Models | Managed model endpoints | A real model served and unloaded on a GPU budget |
| 6. CI/CD | GitHub runners, pipelines and the block editor | A repository built by both routes |
| 7. Declarative | GitOps and the Terraform provider; Canaveral OS as a supported route | An installation reproduced from a repository |

## Adopted defaults

On 5 December 2026 the owner asked for the remaining open decisions to be
settled. These are this document's recommendations, adopted as the working
design. They are not the owner's wording: A1, A2 and A4 to A11 were put to the
owner as a set and not ruled on one by one, and A3 comes from a comparison of
candidate engines made that day. Work may build on them. The owner can
overturn any of them, and a real-hardware trial can replace an engine.

| # | Was | Topic | Default |
| --- | --- | --- | --- |
| A1 | O2 | CLI and MCP server | **Superseded by D50.** Rust, inside the one binary. Every node needs the CLI to install and join, and it then needs no second runtime. |
| A2 | O3 | Dashboard files | **Superseded by D50.** The daemon serves the dashboard's built files as static files only. No dashboard logic in the daemon. |
| A3 | O6 | First engines | See the table below. One engine per kind; alternatives stay behind the interface. |
| A4 | O8 | Containers on a shared node | Each organisation's containers run inside its own VM on a node shared by several organisations, and directly on a node dedicated to one. |
| A5 | O9 | iOS simulators | One organisation per Mac, for trusted code only. macOS guests would isolate properly, but Apple allows two per Mac. |
| A6 | O10 | API transport | HTTP and JSON described by OpenAPI, WebSocket for streams. Revisit only if generated clients prove inadequate. |
| A7 | O11 | Sign-in for people | Local accounts first, then OpenID Connect so an organisation can use its own identity provider. |
| A8 | O12 | Secrets | A secret resource per project, encrypted in the cluster state, injected at start. No external secret manager required. |
| A9 | O13 | Operator access to data | None by default. A recorded, visible break-glass grant when needed. |
| A10 | O14 | Pipeline file format | One documented format that the block editor reads and writes without loss. |
| A11 | O16 | A node that reaches no control node | It does not rely on what fellow hosts can see, so it stops its protected workloads at the deadline. A gentler rule would spare a single-control-node installation when that node crashes, but is safe only if the node's list of hosts is provably current. It is weighed after the phase 1 proofs, not before. |

The first engine for each kind (A3). Each was chosen by licence, footprint on
one node and behaviour with two or three nodes. Licences and project status
come from public sources read on 5 December 2026 and are checked again when
the phase that builds the kind starts. None of these has run under Canaveral,
so each stays a first candidate until its phase's trial passes.

| Kind | First engine | Why | Watch |
| --- | --- | --- | --- |
| Volume, local | The node's own disk, managed by the daemon | Needs no engine | |
| Volume, served to another node | NVMe over TCP from the Linux kernel | Already in the kernel; its reservations can exclude an old writer | Does not replicate |
| Volume, replicated | DRBD 9 | Synchronous copies on two or three nodes; a third node without a disk can break ties | Its kernel module is not in the mainline kernel, so Canaveral OS ships it and other Linux nodes must build it. Ceph is the alternative for larger clusters. |
| Bucket | Garage | One small process made for a few self-hosted nodes, with capacity set per node | AGPL licence, run unmodified as a separate process. SeaweedFS (Apache-2.0) is the alternative. MinIO is ruled out: its community repository was archived in 2026. |
| Database | PostgreSQL, one instance on a volume | Availability comes from the volume's copies and ordinary failover, so no second consensus system is needed | Database-level replicas come later. Valkey is the second kind. |
| Share | The Linux kernel's NFS server; Samba for SMB | The standard implementations | |
| Ingress | Traefik | HTTP, TCP and UDP routes and automatic certificates in one MIT-licensed process | Caddy needs a custom build for TCP routes |
| Tunnel provider | Cloudflare Tunnel | An open-source client and an API to create tunnels | A self-hosted provider is the second adapter, so that no installation depends on one company |
| Model endpoint | The llama.cpp server | MIT licence; runs on Apple GPUs and on Linux GPUs; OpenAI-compatible | vLLM is the alternative for Linux GPU nodes that need more throughput |

## Open decisions

New questions are added here with a recommendation. Work does not build on
an open question until it is settled.

**Dashboard deployment (D50).** The recommended option is a same-origin
HTTPS gateway that re-encrypts API traffic to the daemon and forwards Host,
Origin and WebSocket upgrades. Terminating TLS at the gateway and forwarding
plaintext cannot support browser cookie sessions with the current origin and
cookie rules. Serving the dashboard on a distinct origin would require
credentialed CORS and explicit browser-origin policy, plus cookie changes for
cross-site deployments. That API design remains open.

The earlier numbers are retired and not reused: O1 became D33, O4, O5, O7 and
O15 became D24 to D32, and the rest became A1 to A11 as listed above.

## Decision log

Decisions from the owner interviews of 5 December 2026. D1 to D23 come from
the first interview, D24 to D32 from the second, which settled the four
decisions that blocked the cluster phase, and D33 from the third. The owner
settled D34, D35, D36 and D37 on 6 December 2026 and D38 to D42 and D44 on
9 December 2026. Quoted text is the owner's own wording where
it differed from the offered options.

| # | Topic | Decision |
| --- | --- | --- |
| D1 | Purpose | "A one stop shop to link all your compute together" with two buckets, "permanent virtual machines and containers" and "ephemeral compute for things like agents and ci/cd". Works "with one machine or many", handles "the clustering and distributing of storage and other resources", and "you need to be able to set what each host provides and how much". |
| D2 | Audience | Open source for anyone to self-host. |
| D3 | Permanent kinds | Linux VMs, macOS and Windows VMs, containers and services, model serving. |
| D4 | Ephemeral kinds | Linux sandboxes, full desktops, mobile devices, browser sessions. |
| D5 | Storage | "Native support for creating S3, databases, nfs and other shares from any machine", and volumes for VMs "hosted on other machines", "so the compute can run anywhere there is place while the storage is elsewhere". |
| D6 | Host loss | Automatic failover. "Make it work anywhere so when someone has two machines it should still work but with approval from the user", "because no quorum can be achieved". |
| D7 | Build or wrap | Orchestrate proven engines, each behind an interface so it is pluggable. |
| D8 | Node types | Macs on Apple silicon and Linux machines with KVM. Not Windows hosts, not Kubernetes nodes. |
| D9 | Topology | One program with a control role and a host role that can be enabled separately. |
| D10 | Node networking | A built-in encrypted mesh. |
| D11 | Tenancy | Multiple organisations in one installation, isolated from each other. |
| D12 | Configuration | Imperative and declarative on one model, "with support for gitops and terraform provider". |
| D13 | Capacity | Central budgets per node for each bucket, plus preemption of ephemeral environments marked preemptible. |
| D14 | Language | "Rust core single binary, remove anything that is not the api and make the dashboard and all the visual stuff typescript that connects into the core." |
| D15 | Guest access | One agent and one contract per capability, with a standard-protocol fallback for images without the agent. |
| D16 | Exposure | Built-in ingress plus tunnel providers. |
| D17 | Requests | Free-form within quota. |
| D18 | Caution | Self-healing by default; strict only where a wrong guess destroys data or runs something twice. Real-hardware trials remain the bar for "supported". |
| D19 | Existing code | A new core in this repository; port what proved itself; no 0.x compatibility. |
| D20 | Models | Models as managed services. The two existing job paths are retired. |
| D21 | CI/CD | "Integrate with GitHub but also be its own pipeline (visual blocks) so it's up to the user." |
| D22 | Install | The install command and Canaveral OS are both first-class. |
| D23 | Build order | Cluster first, then workload kinds one by one. |
| D24 | State store | Raft inside the binary with SQLite state: the openraft library, each committed change applied to a SQLite database on every control node. |
| D25 | Mesh | WireGuard, managed by Canaveral: the kernel's WireGuard on Linux, a userspace WireGuard in Rust inside the daemon on macOS. |
| D26 | Reachability | Any reachable node relays. An installation needs at least one node the others can reach. No hosted relay service. |
| D27 | VMs on Linux | QEMU for full VMs and desktops, plus a separate microVM monitor for sandboxes. libvirt was offered and not chosen. |
| D28 | Sandbox monitor | Firecracker. |
| D29 | Containers | containerd with runc. |
| D30 | Failover timing | About two minutes, adjustable: suspect after 15 seconds of silence, lost after 90. |
| D31 | A cut-off node | **Amended 2026-12-06.** Stops its failover-protected workloads at the deadline. A node that can reach a control node reporting no majority keeps running unless its own pending loss is pinned and it cannot collect enough promises. It then stops at its deadline and its workloads stay down until a majority returns or the operator approves recovery. Pins are per target host so unrelated hosts retain minority continuation without letting a new promise conflict with an unresolved Raft loss. Superseded wording: “A node that can still reach a control node reporting no majority keeps running.” |
| D32 | A returning node | Rejoins automatically. Its out-of-date cluster state is discarded; its old volume copies are kept as stale copies until resynchronised or discarded by the operator. |
| D33 | Features built in 0.9 | Asked which of four built features stay (warm pools and snapshots; recording, live view and tunnels; events, usage and alerts; the qualification-record system): "Forget about it just focus on getting working vms and containers, simulators and browsers." |
| D34 | Certificate authority custody (6 December 2026) | One CA per control node. Its private key stays local. Replicate public CA certificates in a trust bundle and drop a CA in the same commit as removal or loss of its control role. Record the issuer at activation and issue short-lived node certificates. This leaves former control nodes without a trusted signing key once peers apply the update. Peers need the updated bundle before accepting certificates from a new CA. |
| D35 | Control trust growth (6 December 2026) | Asked whether a member with a single pinned control authority should advance automatically when the control set grows or require operator confirmation. Answered "Automatic". |
| D36 | Service replica (6 December 2026) | Asked what one replica means for a service with several containers: "The whole service". Each replica places a complete copy of the containers together on one node. |
| D37 | Failing health checks (6 December 2026) | Asked what happens when checks fail but the container has not exited: "Stop sending traffic only". Mark the replica unready. Restart only after a container exits, according to its restart policy with bounded backoff. |
| D38 | Cross-host project networking (9 December 2026) | Control commits nonoverlapping per-project, per-host prefixes bound to the project and node incarnation. Hosts route them directly over the existing WireGuard mesh. Mesh authority and member policy both gate forwarding. Route and filter intents are journaled. Release an empty host slice after exact local cleanup or confirmed fencing. |
| D39 | Service answer order (9 December 2026) | Put replicas on the querying host first, followed by replicas on other hosts. Rotate both groups on each lookup with state scoped to the resolver, querying attachment and name. |
| D40 | Full replica answers (9 December 2026) | Provide bounded DNS over TCP fallback for answers with up to 32 ready replicas. Bound connections per network and per querier, request time and message size. |
| D41 | Cross-host networking formats (9 December 2026) | On integration use SQLite schema and state 48, Raft format 45, snapshot magic `CNVSNP40`, frame magic `CNVT`, TLS ALPN `canaveral-store/28` and the network checkpoint to `CNVNET04`. Refuse incompatible formats in both directions. Add an authenticated versioned mesh prefix projection and extend the placement protocol with a separate request and reply. |
| D42 | Project endpoint read authority and budget (9 December 2026) | Read from a dedicated single-voter committed snapshot with no leader barrier. Keep the generic read contract. Admit eight active projects per node and one read per project per 700 ms, for at most 64 admitted reads per node per five seconds. Report a placement refusal at the project limit and log endpoint rate limiting at warn level. |
| D43 | Tenant containers on a dedicated control node (2026-12-09) | A control node dedicated to one organisation may run tenant containers regardless of how many organisations the installation hosts. Document the shared-kernel risk. A kernel or runtime escape there can expose the cluster CA key and every organisation's state in the control database. Operators who host more than one organisation should keep control nodes free of tenant containers. |
| D44 | Container output custody (9 December 2026) | The executor keeps a node-local tail of stdout and stderr. It retains the bounded last exit output while the same host holds the replica slot. Control authenticates the project reader, then relays a bounded read to that host over the enrolled TLS channel. Output can contain tenant secrets. It never enters replicated state, control logs, snapshots or backups. The service read names a missing tail or unreachable host. |
| D45 | TCP ingress scope (9 December 2026) | Publish public TCP service ports first. Add hostname routing, TLS and certificates in a separate slice. Keep connection matching separate from backend selection. Existing route records remain inert until explicitly published. |
| D46 | Publication authority (9 December 2026) | The operator delegates port ranges to projects and configures exact allowed bind addresses on each ingress node. Project owners grant and revoke publication permission per member. It is independent of ordinary permanent-resource writes. A project claims a port exclusively across the installation and chooses explicit addresses from the node allowlists. Refuse wildcard, loopback, mesh and project-network addresses. |
| D47 | Ingress backend access (9 December 2026) | Control reserves an attachment on a committed routed project slice for the ingress node. It counts against the node's eight-project limit. Expiring authority allows access to the published service's exact replica permits and named backend port. |
| D48 | Ingress balancing and withdrawal (9 December 2026) | Rotate new connections over ready, reachable replicas and close each withdrawn replica's existing connections. Stop at the ingress node's lease deadline independently of daemon progress and apply missed revocations before resuming. Release claims after exact acknowledgement bound to node incarnation and claim generation once the listener and connections are closed, or after confirmed fencing and the listener deadline. API deletion or expiry alone releases no claim. |
| D49 | Ingress budgets (9 December 2026) | By default allow 16 published routes and 1,024 concurrent connections per project, 64 listeners and 8,192 concurrent connections per ingress node, and bound projection refreshes. The operator can adjust these limits. Refusals name the exhausted limit. The lead interprets the project cap as installation-wide. Commit equal shares across each project’s ingress nodes, and give the lowest node ID the remainder. During changes, retained nodes continue at the smaller of the old and new shares. New nodes wait for incompatible grants to expire. A reduced project cap takes effect after outstanding grants fit the new split. |
| D51 | Ingress formats (9 December 2026) | On integration use SQLite schema and state 49, Raft format 46, snapshot magic `CNVSNP41`, frame magic `CNVU` and TLS ALPN `canaveral-store/29`. Refuse incompatible formats in both directions. Version and authenticate the ingress projection separately. Advance the network checkpoint only if its persisted intents change. |
| D52 | TCP ingress lifetimes (9 December 2026) | Admit new connections for up to three seconds after a fresh projection. Existing connections can continue to the earlier of the node lease or grant deadline less the 11-second margin. Withdrawn backends stop immediately. Require at least four refreshes per node per five seconds. The operator sets a connection idle timeout of 1 through 86,400 seconds, with a default of 60 seconds. Per-route idle timeout control remains an open owner decision. |
| D53 | Hostname proof (9 December 2026) | A project proves control of an exact hostname with a DNS TXT value at `_canaveral.<hostname>` bound to the installation, project, name and claim generation. Pending claims use project capacity. The first accepted proof makes the name exclusive. Recheck DNS before every new certificate order, including renewal. Transfer requires confirmed withdrawal and proof observed after that withdrawal. |
| D54 | Shared web ports (9 December 2026) | The operator reserves ports 80 and 443 on exact allowlisted ingress addresses. Verified names share those listeners. Reserving either port excludes new plain TCP claims installation-wide and respects existing TCP claims. |
| D55 | Certificate scope (9 December 2026) | The platform manages exact-name certificates. Wildcards and uploaded certificates are outside this release. |
| D56 | Certificate key custody (9 December 2026) | Encrypt certificate private keys before committing them to the control store. Plaintext key material stays out of commands, receipts, logs, snapshots and public replies. |
| D57 | Hostname limits (9 December 2026) | Default to 16 pending or live hostnames per project within its route budget, 256 connections per hostname per ingress node within the existing connection limits, and four new-order attempts per project and 20 per installation per rolling day. The operator can adjust the limits and each refusal names the limit. Commit order attempts before performing them. |
| D58 | Multi-node hostname service (9 December 2026) | Keep one order for each hostname and explicitly record its serving nodes. Every advertised node answers the same challenge, receives the same certificate and acknowledges readiness. Acknowledge withdrawal for the exact claim generation and node incarnation, or prove fencing and grant expiry. |
| D59 | Hostname CLI (9 December 2026) | The CLI operates through the public HTTP API. |
| D60 | Hostname store format (9 December 2026) | On integration use SQLite schema and state 50, Raft format 47, snapshot magic to `CNVSNP42`, frame magic to `CNVV` and TLS ALPN to `canaveral-store/30`. Refuse incompatible formats in both directions. The TCP ingress projection keeps its own version. |
| D61 | Managed certificate orders | Use Let's Encrypt ACME HTTP-01 with a selectable staging directory. The control leader records new-order and finalisation intent before sending either request. Recover known orders by their authority locator. If creation has an unknown outcome, wait five committed minutes from each dispatch, recheck DNS and repeat new-order under the same attempt and budget slot. Withdrawal cancels the local attempt even when no locator is known. |
| D62 | Certificate renewal and retry | Start renewal at two-thirds of the certificate's validity period and retain the current certificate through failed renewals until it expires. Retry confirmed failures after five committed minutes, within the project and installation budgets. Allow up to 60 committed seconds for challenge acknowledgement. |
| D63 | ACME directory trust | The operator selects one of the Let's Encrypt production and staging directory URLs. The adapter verifies HTTPS with the control node’s system trust roots and confines every directory, account, order, challenge and certificate request to that directory’s origin. Commit a supplied account key through the wrapping layer before using it to register. |
| D64 | HTTP-01 ingress acknowledgements | Version 2 of the ingress projection carries short-lived HTTP-01 grants for exact claim generations and order attempts. Acknowledge the installed projection revision on the authenticated refresh. The local control leader commits the all-node acknowledgement check before asking the authority to validate. Store the order and acknowledgement records in the unreleased 34/31 format step. |
| D65 | Managed certificate wrapping key | The operator provisions one 32-byte random wrapping key outside the store and supplies it to each control node before promotion. Commit a write-once HMAC check tag and require the local key to match for account and leaf custody. Seal account and leaf keys with authenticated record identity. Deliver the leaf key to an advertised, unfenced ingress incarnation through the mutually authenticated ingress channel within its serving grant. Generate a new leaf key on renewal. Keep the wrapping key in a separate backup for control recovery. |
| D66 | Managed certificate worker | Enable ordering through explicit acceptance of the selected ACME directory terms. Only the leader with the existing committed ingress clock dispatches authority requests. Use the certificate lifetime and retry bounds from D62. Expose certificate state, expiry, last attempt and named failure through hostname status. |

D61–D66 were taken as recommended by the lead and await owner confirmation.
| D50 | Client deployment boundary (9 December 2026) | "Things like the CLI, MCP or a dashboard app all use the same API, and there is a strict boundary where no CLI, MCP or dashboard code is attached to the Canaveral you deploy." See the [HTTPS dashboard deployment consequence](#implementation) and [open deployment choice](#open-decisions). |
