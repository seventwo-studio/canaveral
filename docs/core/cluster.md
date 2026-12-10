# Cluster domain contract

The first node still creates an installation and starts active with control
intent. Phase 1 stores records for more than one node. The daemon supplies its
own node ID from the store's local identity marker to `LocalNode { node_id }`.
A node's platform and architecture are in its inventory. The API keeps the
existing node fields and adds `cluster` for lifecycle and configuration.

| Node state | Entry | Allowed transitions |
| --- | --- | --- |
| Joining | A join token reserves an ID and incarnation. Public mesh key and advertised endpoints are recorded. | An active control node can activate it after certificate issuance, or the operator can remove it. |
| Active | Bootstrap, or activation records the certificate fingerprint. | It can report inventory, rotate its mesh key and endpoints, or be removed. |
| Removed | The operator removes it. The record and incarnation remain reserved. | An operator can enrol the retired ID with a fresh token and fresh mesh key at a higher incarnation. If the caller supplies the previous incarnation, it must match. |

The first incarnation is 1. Every re-enrolment increments it. Node-originated
commands carry the authenticated node ID and incarnation. The store rejects
stale actors and stale target incarnations before returning a receipt.
Reports can update only the reporting node. Duplicate or older reports
produce an empty outcome. A report cannot change platform or architecture.

Roles are control intent and a set of phase 1 host capabilities. The
membership package turns intent into actual membership. The domain refuses
to remove or demote the last active node with control intent. Join tokens cannot put active nodes back into joining. Returning nodes under D32 belong to recovery, where they prove identity, confirm what they run, advance incarnation, and get a new mesh key. Removal requires an
empty capacity ledger unless forced. Force retains outstanding reservations
for explicit release. Re-enrolment requires those reservations to be cleared.

The installation-wide defaults are a singleton. An operator can revise them
with If-Match. New enrolments take their budgets from these defaults, and
their roles from the token's optional override or the defaults. Defaults do
not revise existing nodes. Validate their structure when stored and their
capacity requirements against each joining node's inventory. Bootstrap uses
zero workload budgets and keeps its existing inventory reporting behavior.

## Join credentials and transport handoff

The client generates a fresh 32-byte random credential in the same canonical
format and entropy rules as setup, with prefix `cnv_join_`. Submit it once
through the operator's token creation endpoint. The daemon computes the
verifier before proposal and applies the same per-source rate limiting at the
enrolment boundary as for setup. Token TTL is 60 to 86,400 seconds, with a
default of 900. Lists expose metadata and the consuming node ID.

| Token state | Entry | Redeemer response |
| --- | --- | --- |
| Available | Operator creation before the deadline. | Enrol the node and atomically bind the token to its node ID and public mesh key. |
| Used | Successful enrolment. | An unrevoked token can replay its original claim while the same incarnation remains joining or active with the enrolled key. Before the deadline this also covers a claim without an enrolment key. After it, a replay must name the bound enrolment key, whose possession the transport proves. The same operation ID still requires the original fingerprint. An active replay has no side effects. Other claims return invalid credentials. |
| Expired | The deadline passes before the token is used. Expiry is derived from read time for lists. | Invalid credentials. |
| Revoked | Operator revocation, with the current version. | Invalid credentials, including on an otherwise matching retry. |

The transport package connects to a reachable control node over TLS with the
expected cluster trust material. It passes a verified join credential, an
operation ID, stable node UUID, optional prior incarnation, node name,
inventory, public mesh key and endpoints to `EnrolNode`. The transport must
prove possession of the supplied key before proposing enrolment. The store
returns the joining node and assigned incarnation. The issuing control node
proposes `ActivateNode` with that incarnation, the issued certificate
fingerprint, its own node ID and its CA fingerprint. The issuer must match
the trust bundle. A mismatch returns `untrusted_certificate_issuer`. A node
or operator can rotate the mesh key and endpoints. The certificate
fingerprint and issuer stay fixed during rotation. A certificate fingerprint
or mesh key already held by another non-removed node is refused.
Enrolment can be retried after a lost reply using the same token, UUID and keys
while the bound incarnation remains joining or active and the token is
unrevoked. Expiry ends new claims only: after the deadline, a retry must carry
the bound enrolment key, so a member whose activation reply was lost recovers
its committed identity by proving possession of that key. Reusing the original operation ID with a different fingerprint
returns operation conflict. A receipt can contain the earlier joining outcome,
so the transport reads the current node before activation. After activation it
can reissue a certificate for the enrolled public key without a second
activation. Reject an unknown token, a
revoked token, an expired token for a new claim, or a token used by another
claim with the same invalid-credentials response. A valid claim can separately fail due to
incarnation, control-role, reservation, or inventory and budget constraints.
Public identity fields and revisions are durable. Signing, private keys,
trust distribution and mesh behavior belong to the transport and mesh
packages. The public HTTP API exposes only operator configuration, token
management and node records.

## Capacity ledger

| Rule | Enforcement |
| --- | --- |
| Capacity | CPU millicores, memory bytes, disk bytes and GPU memory bytes are checked separately. Missing disk or GPU inventory contributes zero in that dimension. |
| Budgets | Permanent, ephemeral and headroom together must fit reported capacity. A 422 problem points to the budget and carries a dimension-specific code. An explicit failover reserve must fit within ephemeral budget. |
| Admission | A cluster-wide assignment can hold a reservation on one node at a time. Dropping a host role with live reservations is refused. A reservation requires an active node, matching architecture and the requested host role. It uses a cluster-wide assignment UUID, separate from a tenant-scoped workload ID. The expected ledger revision is compared before writing. |
| Reserve | A permanent assignment may explicitly charge part of its request to the configured failover reserve. That charge consumes ephemeral capacity as well. The ledger accepts allocation intent and makes no failover decisions. |
| Reduction | Lowering a budget or reporting lower physical capacity can put the ledger over commitment. Existing allocations remain. New reservations are refused until usage fits. |
| Release | Removing an existing allocation advances the revision. Releasing an absent allocation at the current revision is a no-op. |

The ledger and node summary update in the same transaction. The internal
`CapacityLedger` query returns the assignments and revision for one current
incarnation. Public node watches show node state, ledger revision and whether
it is over-committed. They do not expose assignment IDs. Tests cover node
identity, stale incarnations, one-time token use and replay, last-control and
reservation guards, and the ledger's bounds across mixed updates.

## Certificate authority custody

Each control node has its own CA (D34). Its private key stays on that node.
The replicated trust bundle is the set of public CA entries on active control
nodes. Activation publishes the new control node’s CA in the same commit.
An already active control node, such as the bootstrap node or a promoted host,
can publish its initial CA with `PublishControlCa`. A CA key belongs to one
control node. Removal or loss of the control role clears the node’s trust
entry in the same commit as the node update. The certificate issuer remains on
node identities as issuance history.

Operators can read the entries in `Node.cluster.controlCa` on the existing
node resources. Each entry contains a public X.509 CA certificate in base64
DER and its SHA-256 fingerprint. The transport issues short-lived node
certificates, verifies possession of the CA key before proposing publication,
and distributes bundle updates before peers can accept a new control CA or
reject a removed one. Once peers remove a trust entry, they reject certificates
signed by that CA. The signing key was held only by the removed control node.

The enrolled TLS public key is independent of the WireGuard mesh key. A
mutual-TLS connection requires a certificate issued by a CA in the current
bundle and the active node's enrolled key, installation ID and incarnation.
Renewal signs that key again. The fingerprint and issuer recorded at
activation describe first issuance. A control node may replace the TLS key
with `ReplaceNodeEnrolmentKey` after authenticating the old key and verifying
possession of the replacement. The change retains issuance history and
rejects duplicate enrolled keys. `LocalCluster` is an internal query for the
installation ID and current node records, including the public trust entries.

Encrypted replication of a shared CA key was rejected because it copies the
key and requires separately recoverable wrapping authority. Keeping a single
CA on the bootstrap node was rejected because loss of that node could halt
issuance before custody was transferred.

## Deferred decisions

This slice stops at identity, roles, budgets and reservation accounting.
Liveness, leases, promises, loss, fencing, failover execution, recovery,
maintenance, mesh behavior, certificate signing and private material are
outside this contract. Placement policy, quotas, queuing and preemption
remain separate.

Inventory reports can show separate GPU and host memory figures. The hardware
package must settle how shared physical memory is reported on unified-memory
hosts. Recommend conservative capacity reporting until the hardware tests can
prove that the two reported capacities can be reserved safely together.

The merged prototype writes command envelope version 2 and outcome envelope
version 1. SQLite schema and state format are both 6. Raft format 3 identifies
the merged persisted values. The foundation and cluster prototypes both used
Raft format 2 for different data. The store rejects those prototypes and older
stores at open. For development, use a fresh state directory.

Members cannot yet verify that a trust bundle or endpoint change was
committed, so a member keeps the authorities and endpoints from its join
string and refuses every change (fail closed). A member therefore keeps a
removed control's CA until re-enrolment and cannot learn a new control. The
form of a verifiable commit proof, such as a quorum of control CA signatures
over the bundle, is an open question for the owner.

The scheduler needs a throughput and retention policy before using the
internal receipt principal. The foundation quota of 256 receipts cannot
support placement volume.
