# Cluster domain contract

The first node still creates an installation and starts active with control
intent. Phase 1 stores records for more than one node. The daemon supplies its
own node ID from the store's local identity marker to `LocalNode { node_id }`.
A node's platform and architecture are in its inventory. The API keeps the
existing node fields and adds `cluster` for lifecycle and configuration.

| Node state | Entry | Allowed transitions |
| --- | --- | --- |
| Joining | A join token reserves an ID and incarnation. Public mesh key and advertised endpoints are recorded. | An active control node can activate it after certificate issuance, or the operator can remove it. |
| Active | Bootstrap, or activation records the certificate fingerprint. | It can report inventory, rotate public identity, or be removed. A new token can also re-enrol a returning node with the current incarnation and the same public key. |
| Removed | The operator removes it. The record and incarnation remain reserved. | A fresh join token can re-enrol the ID with a higher incarnation. If the caller supplies the previous incarnation, it must match. |

The first incarnation is 1. Every re-enrolment increments it. Node-originated
commands carry the authenticated node ID and incarnation. The store rejects
stale actors and stale target incarnations before returning a receipt.
Reports can update only the reporting node. Duplicate or older reports
produce an empty outcome. A report cannot change platform or architecture.

Roles are control intent and a set of phase 1 host capabilities. The
membership package turns intent into actual membership. The domain refuses
to remove or demote the last active node with control intent. It also refuses
to put that sole active control node back into joining. Removal requires an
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
| Used | Successful enrolment. | Before expiry, the same ID and public key replay the original enrolment result. Any other claim returns invalid credentials. |
| Expired | The deadline passes. Expiry is derived from read time for lists. | Invalid credentials. |
| Revoked | Operator revocation, with the current version. | Invalid credentials, including on an otherwise matching retry. |

The transport package connects to a reachable control node over TLS with the
expected cluster trust material. It passes a verified join credential, an
operation ID, stable node UUID, optional prior incarnation, node name,
inventory, and public mesh key and endpoints to `EnrolNode`. It must verify
key ownership before issuing any certificate. The store returns the joining
node and assigned incarnation. A control node subsequently proposes
`ActivateNode` with that incarnation and the issued certificate fingerprint.
Enrolment can be retried after a lost reply using the same token, UUID and key
while the token remains unexpired and unrevoked. Reject an unknown token, a
revoked or expired token, or a token used by another claim with the same
invalid-credentials response. A valid claim can separately fail due to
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
| Admission | A reservation requires an active node, matching architecture and the requested host role. It uses a cluster-wide assignment UUID, separate from a tenant-scoped workload ID. The expected ledger revision is compared before writing. |
| Reserve | A permanent assignment may explicitly charge part of its request to the configured failover reserve. That charge consumes ephemeral capacity as well. The ledger accepts allocation intent and makes no failover decisions. |
| Reduction | Lowering a budget or reporting lower physical capacity can put the ledger over commitment. Existing allocations remain. New reservations are refused until usage fits. |
| Release | Removing an existing allocation advances the revision. Releasing an absent allocation at the current revision is a no-op. |

The ledger and node summary update in the same transaction. The internal
`CapacityLedger` query returns the assignments and revision for one current
incarnation. Public node watches show node state, ledger revision and whether
it is over-committed. They do not expose assignment IDs. Tests cover node
identity, stale incarnations, one-time token use and replay, last-control and
reservation guards, and the ledger's bounds across mixed updates.

## Deferred decisions

This slice stops at identity, roles, budgets and reservation accounting.
Liveness, leases, promises, loss, fencing, failover execution, recovery,
maintenance, mesh behavior, certificate signing and private material are
outside this contract. Placement policy, quotas, queuing and preemption
remain separate.

| CA custody option | Joining through any control node | Loss and recovery by approval |
| --- | --- | --- |
| Replicate an encrypted CA key, with a wrapping key at each control node | Any authorized control node can issue if it can unwrap the key and commit activation. | A survivor can restore issuing after approved recovery. Unwrap authority must survive separately from the snapshot, and removal must address copies held by former controls. |
| Generate per-control keys and cross-sign them | A trusted, cross-signed control can issue locally. | Losing one signer need not stop issuance. Recovery must define which signer chains survive and how an abandoned signer is revoked. |
| Keep the CA key on the bootstrap node until the next control joins | Joining depends on reaching the bootstrap signer until custody is transferred or shared. | Losing that signer before transfer stops issuance. Approved recovery needs an independently backed-up key or a trust reset. |

Recommend reviewing encrypted replication first if joining through any live
control node is required. Settle wrapping-key custody, former-control
revocation and recovery prerequisites before enabling issuance. This domain
contract leaves the choice open.

Inventory reports can show separate GPU and host memory figures. The hardware
package must settle how shared physical memory is reported on unified-memory
hosts. Recommend conservative capacity reporting until the hardware tests can
prove that the two reported capacities can be reserved safely together.

Before upgrading an existing deployment, settle how phase 0 report commands
are migrated. Materialized node records can deserialize with bootstrap
defaults for the new fields. New report commands require a node actor and
incarnation, and old report log entries lack both. Recommend committing a
snapshot and verifying a restart before enabling the new report format.
Treat the 256-receipt quota for internal commands as a foundation limit.
Placement needs a separately reviewed throughput and receipt-retention
policy before it is enabled.
