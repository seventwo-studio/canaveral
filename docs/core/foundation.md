# Foundation contract

Phase 1 node and capacity contracts are in [Cluster domain contract](cluster.md).

Phase 0 runs one Canaveral node with both roles. The control role owns the API
and state. The host role reports inventory. The installation ID and node ID
are set once when the store is first initialised. An internal-only local-node
query returns the persisted node, or `not_found` before initialisation. The
first initialisation returns that node and repeats return an empty outcome,
so only the first caller can deliver its setup credential. The host reports
its CPU, memory and platform, and reports disk capacity on the state volume,
OS name and version, virtualisation capability and timestamped health when
available. The [OpenAPI description](../../api/openapi.yaml)
defines the wire format used by the dashboard, CLI, generated SDK and reference
docs.

Deploy the dashboard separately. A same-origin gateway can serve its files
and forward `/api/v1` to the daemon, including WebSocket upgrades. The API
accepts one exact configured browser origin, issues a host-only,
`HttpOnly; SameSite=Strict; Path=/api/v1` cookie with `Secure` on TLS, and
has no CORS support. Use TLS between the gateway and the daemon. The public
origin scheme must match the daemon listener scheme.

## HTTP and watch

| Concern | Contract |
| --- | --- |
| Base URL | `/api/v1`. The default listener is HTTP on `127.0.0.1`. A non-loopback listener requires TLS with rustls and ring. Use an SSH port forward for remote access to a loopback listener. |
| Creation | Use PUT with a client-chosen UUID. Setup redemption uses the singleton `PUT /auth/setup`. Session creation uses an account-scoped session UUID. |
| Edits and deletions | Send a strong, quoted version in `If-Match` on PATCH and resource DELETE. Missing is 428 and stale is 412. Sign-out revokes the current credential and takes no version. |
| Retries | Send a client-chosen UUID in `Operation-Id` on each mutation. Keep the same ID and request on retry. |
| Request timeout | The listener closes the connection without a response when headers do not arrive in time. Once the headers are complete, a late body or an operation that exceeds its deadline can return HTTP 408 `request_timeout`. Clients may retry the same request with the same operation ID. |
| Time | Expiry uses logical seconds anchored to UTC at bootstrap. The installation clock can lag wall time. A credential expires when the logical clock reaches its expiry. |
| Errors | `application/problem+json`. The stable codes are in `components.schemas.ErrorCode` and the domain's `ErrorCode`. A missing resource and an inaccessible resource return the same 404 body. A 403 can describe a forbidden action on a resource the caller can see. |

Receipts are keyed by principal, HTTP method, normalised path and operation ID.
Account identity survives a new session. Sign-out receipts belong to the session
because `current` changes meaning across sessions. A different principal cannot
look up the receipt. Reusing an ID in a different receipt scope creates a
separate operation. In the same scope, an authorised replay returns the original
result, including committed application rejections. A different fingerprint
returns 409. Authorization runs before receipt lookup and precondition checks run
only for an operation without a receipt. Receipts contain the committed command
time, a fingerprint and a safe outcome. The replay window is 24 hours plus the
ten-second issuer margin. An authorised principal can store 256 receipts, including committed application
rejections. At capacity, existing receipts still replay and a new operation
gets 429 `receipt_quota_exceeded`. The quota response takes no receipt slot.
After the window, an ID may be treated as new once its receipt is pruned.

A successful lease-key claim is the sole replay that changes state. The
same receipt lets its submitter replace the current verifier and receive
a fresh key. Claim refusals replay unchanged. [Lease key claim](capabilities.md#lease-capability-routes)

The HTTP adapter builds the fingerprint from canonical validated intent. Use
canonical serialisation of typed input, including the requested version and
client-supplied values that affect the outcome. Replace token material with its
verifier before hashing. Exclude timestamps, random values and hashes prepared
by the server. Setup passwords are excluded because a used setup credential
cannot replay. For signed-in invitation acceptance include the invitation
verifier and the acceptance mode in the fingerprint. Sign-in requires an operation ID and never creates a receipt.
After a lost sign-in reply, use new operation and session IDs. The orphaned
session will expire. A consumed setup credential or revoked logout session also
fails the renewed authority check. The setup client can recover the login ID
after a lost redemption reply as described below.

Lists are sorted by UUID bytes with a default page size of 50 and a maximum of
200. `nextCursor` resumes after the last returned item in that collection.
Each page reads the current snapshot. `watchCursor` starts the corresponding
watch from the same snapshot as the page. A person's root organisation list
has no cross-organisation watch and returns null for `watchCursor`. Resume from
the first page's checkpoint after loading multiple pages so changes during
pagination can be applied. Use each event's resource version to discard older
state already represented by a page or a later event.

Every listed resource that accepts a conditional edit or deletion includes
its version in the list item. Use that version in the quoted `If-Match` header.
Organisation list items include `version` alongside the seven visible fields.
The same stored version supplies the ETag and watch metadata. It advances
only when a visible field changes, including when first-owner setup completes.
Replacing an invitation, redeeming a later invitation, editing a member role
or changing a project key leaves the organisation version unchanged.

Organisation and project member rows include a read-only `displayName` from
the linked account. Pending organisation seats return null. The name is
resolved when producing the snapshot, mutation result or watch upsert. A
receipt replays its captured result. Member writes never accept a name.
An account rename appends member and grant upserts in the same commit using
their normal scopes and visibility. It advances the affected member versions
so clients can order rename events against list snapshots with the existing
version rule. Use the upsert's version for the next conditional edit. The
organisation metadata version and watch access revisions stay the same.
One rename can refresh up to 4,096 member rows, the retained change count.
The store scans projects in pages within the account's organisations and
rejects a larger fan-out atomically with 409 `membership_fanout_exceeded`.

GET /projects/{projectId}/grant-candidates requires an `organisationId` query
parameter because project IDs are scoped to their organisation. A project
owner or organisation owner can page through active organisation memberships.
Each item contains only `membershipId` and `displayName`. The response has
`items` and `nextCursor`. Grant candidates are read from the current snapshot,
and clients refresh the list when needed. Missing projects, foreign projects
and denied access have byte-identical 404 bodies.

The watch endpoint uses subprotocol `canaveral.watch.v1`. The client chooses
installation, organisation or project scope. The server sends JSON text
upserts, deletes, checkpoints and problems. Upserts carry the resource's
version, and a delete carries the next version. The daemon completes a
well-formed upgrade that offers the subprotocol and passes the Origin, Host
and connection limit checks. It reports refusals with exactly one problem
frame followed by a close frame. After any close frame it sends, the daemon
frees the stream's slots at once and keeps the connection open for up to one
second, so a peer that is still writing reads the close code instead of a
reset.

| Close code | Meaning | Client handling |
| --- | --- | --- |
| 4401 | No valid session or credential at upgrade. | Reauthenticate before retrying. |
| 4403 | The requested scope is missing or foreign, or access is denied or lost. The problem frame body is byte-identical for missing and foreign scopes. | Stop the stream. |
| 4409 | The watch cursor expired. This is the only watch cursor expiry signal. | Relist and resume from the first page's `watchCursor`. |
| 1013 | The store is unavailable. | Retry with backoff. |

Problem frames never reset client backoff. An invalid upgrade or failed
handshake check receives an ordinary HTTP error. Before upgrading, the daemon returns HTTP 429 `rate_limited` with
`Retry-After` in seconds if the per-principal, total stream or pending
authentication limit is reached. At the connection limit a plaintext
listener sends a rate-limited 429 refusal when it can write one promptly.
A TLS listener, or a plaintext listener that has exhausted its refusal
budget, closes an excess connection without a response. The daemon pings
streams every 30 seconds and closes a stream after two unanswered pings by
default. The daemon checks access during each change
poll, including empty polls, and closes the stream when access expires or its
relevant grant changes. Membership removal invalidates only that organisation's
streams for that account. The installation stream and streams in other
organisations survive. Project grant changes invalidate that project's stream
and any affected aggregate organisation stream. Creating a project leaves the
creator's open streams running. Disable followed by re-enable invalidates old
tenant watches even if both changes happened between polls. Stream processing checks the current authorization of each subject.
The installation watch carries node, installation and projected organisation
metadata. An organisation watch carries only the tenant subjects the caller
can read. The organisation upsert produced when first-owner setup completes
goes only to installation watches. A project watch carries readable subjects
in that project. Account,
session and credential material never appear in change rows.

The daemon seals the internal list and watch cursors into distinct opaque,
authenticated and encrypted tokens before sending them. Bind each to the
principal and exact collection or watch scope. Bind watch cursors to the access
revision returned by the store. A per-process sealing key is enough because
phase 0 permits expiry on daemon restart. Raw sequence positions expose changes
elsewhere in the installation and stay inside the daemon. The store retains
up to 4,096 change records. The adapter may expire a token sooner.

GET /installation/diagnostics is operator-only. Its uptime, roles and store
diagnostics describe the control node that answered. These values come from
the local process and store and are separate from replicated cluster state.
An internal linearizable read supplies the local status report with the
installation name and confirms whether the first-run credential remains usable.

## Authorization

| Actor | Access |
| --- | --- |
| Operator | Read and rename the installation and node. Create, disable and re-enable organisations. Read an organisation's **id, name, state, createdAt, memberCount, projectCount and ownerSetup**. The ETag and watch metadata also expose the organisation version. It advances only when a visible field changes, so it reveals no hidden member, project or credential updates. Replace pending first-owner setup using the organisation ID alone. |
| Organisation owner | Read organisation metadata, manage organisation members, read setup audit and manage project lifecycle. Project membership grants project-level authority separately. The project creator becomes its first project owner. |
| Project owner | Read and use the project and manage its project members and keys. |
| Project member | Read and use the project. |
| Project viewer | Read the project. |
| Project key | Read and watch its own project with `project:read`. Create, edit and delete permanent resources with `permanent:write`. Grants and keys are administrative objects visible only to project owners. An empty allowlist grants no access. |
| Node identity | Internal inventory reporting. No HTTP API access. |

An account is an installation-wide sign-in and can hold memberships in several
organisations. A project grant links an organisation membership to a project.
An operator who is also a member acts with that membership's permissions in
the tenant. People can read their account and memberships with GET /me, amend
the account with PATCH /me, and sign out. GET /me has no ETag because the
membership list can change separately. Use the quoted account version from
the response for edits. Organisation membership is the prerequisite for
project membership. People can read the
summary of their own organisation and list the projects they can read in it.
A disabled organisation is visible to the operator and inaccessible to its
tenant actors. The installation operator role grants no access to its members, projects or keys.
Counts include pending member seats and live projects.

A new person redeems a setup credential with their display name and password.
A signed-in person submits just the invitation token and joins under their
existing account. Both forms use PUT /auth/setup. The daemon applies a
per-source limit and returns HTTP 429 `rate_limited` with `Retry-After` in
seconds when that limit is reached. For new accounts, the daemon checks the
credential with the internal `CheckSetup` query before scheduling password
hashing. The query returns `SetupUsable` without consuming the credential or
returning credential metadata. Unknown, used and expired credentials all
return `invalid_credentials`. Apply checks usability again at redemption.
`LocalInstallationStatus` serves the local bootstrap status command and
returns the installation name and first-run credential status. Bootstrap always creates an
operator account. An operator creating an organisation can omit setup to take
its first ownership grant directly. Everyone else joins through an invitation,
without an installation-wide account lookup. The owning organisation sees who
created and who redeemed its invitations. Projects, project members, and keys
use a nested project scope containing organisationId and projectId. A member
cannot be removed while it holds project grants. A project can be deleted when
it has no keys and no memberships apart from its required sole owner. The
deletion removes that ownership grant in the same transaction. An active last
organisation owner cannot be removed or demoted while the replacement is still
pending. Organisations are disabled through PATCH. Tombstones reserve deleted
resource IDs within their parent scope.

When reissuing setup for a pending seat, the issuer can supply an optional
`note` label. The setup audit keeps it with that issuance and exposes it
only to callers who can read the audit. It follows `Name` validation and
rejects Canaveral credential prefixes. Omit the label or send null to leave
the audit item without a note.

`ownerSetup` is `pending` until the first owner redeems, then `complete`.
When the operator takes ownership directly, it starts as `complete`.
An operator replaces lost or expired first-owner setup with
`PUT /organisations/{organisationId}/first-owner-setup`. Supply a new audit
record ID and token with the usual operation ID. An optional `ttlSeconds`
sets the lifetime. The response is 204
and the previous credential stops working. A new replacement operation after
completion returns 409 `first_owner_setup_complete`. Authorised replays still
return the recorded result. Organisation owners replace their members' pending
credentials through `PUT /organisations/{organisationId}/setup-credentials/{setupId}`.

The API isolates organisations from each other and from the operator role.
Someone with root on the node can access its state and bypass that isolation.

## Credentials

| Credential | Format and storage |
| --- | --- |
| Setup | `cnv_setup_` followed by 43 unpadded base64url characters encoding 32 random bytes. The issuer presents it once. The installer generates the first setup credential. For tenant members the client generates and submits it once. Only the SHA-256 verifier, expiry, usage and audit metadata persist. Generate a fresh token for each issuance. A replacement invalidates the old token for that pending member. |
| Session | `cnv_session_` plus the same encoding. The server generates it after password verification and stores the verifier. Return it via an HttpOnly SameSite=Strict cookie for the browser or a bearer response for the CLI. Set Secure under TLS and scope the cookie path to `/api/v1`. The CLI keeps the bearer token in a user-only file. |
| Project key | `cnv_key_` plus the same encoding. The client generates and submits it once. Store only its SHA-256 verifier and the project binding and allowlist. Authenticate using `Authorization: ProjectKey <token>`. |
| Password | 12 to 1,024 UTF-8 bytes at setup. Store an Argon2id PHC string with a random 16-byte salt, 19 MiB memory, two iterations and one lane. Do password work off the transaction path and rate-limit sign-in per account and source. |

Canonical base64url and a minimum of 16 distinct decoded byte values reject
malformed and visibly weak tokens. The server cannot measure the entropy of an
individual token. Clients must use an operating-system CSPRNG. Check Origin on
mutations and WebSocket upgrades. Require it for cookie authentication and
reject a supplied foreign Origin even when a bearer or project key is used.
Keep tokens, passwords and verifiers out of access logs and problem responses.
Setup credentials have a nominal maximum of 24 hours. Sessions have a
nominal lifetime of 12 hours. The server adds ten committed seconds when
it computes either deadline.
Sign-in allows up to 30 attempts per minute per source prefix (IPv4 /24 or
IPv6 /64) and up to five failed verifications per account and prefix in that
window. Successful password verifications do not consume the failure budget.
After 50 failures for one account across prefixes in a minute, the daemon
paces that account's verifications at one every 1.2 seconds. It returns 429
with `Retry-After` when a source or account-and-prefix budget is exhausted and
checks a dummy Argon2id hash for an unknown account.

The login ID is the account's UUID. Setup derives it from the SHA-256 digest
of the full setup token, then hashes that digest prefixed with the UTF-8 bytes
`canaveral/account/v1` and one NUL byte. Take the first 16 output bytes and set
the RFC 9562 variant and version 8 bits. This is
`Verifier::setup_account_id`. The client can calculate it before redemption
and recover it without reusing the setup credential. The daemon derives the
ID before proposal and includes it in RedeemSetup. AcceptSetup gets its
account ID from the authenticated session. Before the operator has
redeemed setup, the local installer can replace that credential through an
internal command.

## Store and apply boundary

| Entry point | Meaning |
| --- | --- |
| `Store::propose(Command) -> StorageResult<Outcome>` | Replicate a prepared command. The returned outcome is the application result, including expected rejections. An infrastructure error after proposal leaves commit status uncertain. |
| `Store::read(Query) -> ReadResult<Versioned<View>>` | Acquire a linearizable barrier before opening a consistent read snapshot. The wrapper carries the snapshot's change position. A resource carries its own version. |
| `Store::changes(Scope, Cursor) -> ReadResult<Batch>` | Acquire the same barrier. Validate the actor, grant revision and cursor against the read snapshot. Return the last position scanned, which can advance with no visible records. |
| `Store::ephemeral_clock_available() -> StorageResult<bool>` | Report whether this backend can commit clock ticks through the local driver. The daemon requires this for ephemeral submission, renewal and placement explanation. |

Use the trait through a generic store parameter. The futures are `Send`.
There are no Raft types in the interface. An adapter
prepares IDs, timestamps, password hashes, token verifiers and request
fingerprints before proposal. Sign-in reads the private `Login` view through
an internal query. The daemon checks the password and sends an internal
`SignIn` command with the account version it checked. Apply rejects it if the
account version changed. Internal actors and private views are never mapped
from HTTP input.

Implement `Reader` with exact typed key lookups and bounded, ordered scans over
the read snapshot. Implement `Transaction` over the same read interface plus
row replacement and change append. For each committed entry, open one SQLite
write transaction, call `apply`, persist the last-applied Raft position and
commit, including on an ordinary rejected outcome. Roll back on a storage
error. Domain validation builds the full write plan before any row changes.
`append_change` assigns contiguous positions and updates the retained floor in
the same transaction. The state machine uses prepared data and performs no clock reads,
hashing, randomness or asynchronous I/O. It orders all changes deterministically.
Store vote and log data durably before acknowledging. The memory backend uses
the same apply, read and change functions under one lock.

Maintenance runs on committed clock ticks. Bootstrap anchors the clock once.
HTTP setup issuance accepts optional `ttlSeconds` up to 86,400, defaulting
to 86,400. Session expiry is chosen by the server, join tokens already
accept `ttlSeconds`, and project keys have no expiry. The server stamps
expiry at apply using replicated time. Successful expiring responses include
`Canaveral-Logical-Time`, `Canaveral-Expires-At` and
`Canaveral-Remaining-Seconds` headers. Lists include the current logical
time for interpreting the items. The CLI uses the server default for
setup lifetimes.
Later writes and reads use committed time and ignore caller timestamps. Each
tick can prune up to 32 entries. Each receipt budget keeps its own queue,
and the shared queue holds one visit per budget that holds receipts, plus
session and setup entries. Ordinary receipts, sessions with their ID index,
and setup verifier records become eligible 24 hours and ten seconds after insertion.
Scheduler, observation and terminal receipts become eligible after five
minutes and ten seconds. [Permanent resources](permanent.md#execution-and-receipt-invariants)
states the budget rules and the storage bound. A
session or setup credential stops authenticating at its expiry, revocation
or redemption even while its row awaits cleanup. The permanent
setup audit and resource tombstones are retained. The transaction's put
operation removes keys physically when passed Record::Pruned, and persists
Record::Tombstone as a reservation. The first implementation of the SQLite
backend must implement both behaviours.

Backend tests can enable the domain's `testing` feature and
`await canaveral_domain::testing::store_conformance(&store)` with a fresh store.
Use `store_conformance_at(&store, initial_time)` to choose the fixture clock.
A real backend still needs restart, crash, durability and native acceptance
tests. The version 2 command and version 1 outcome fixture in `tests/command_v2.json`
guards the replicated wire format.

## Remaining phase 0 work

The SQLite and one-voter Raft backend, HTTP daemon, SDK, dashboard, CLI and
installer are separate implementation slices. This contract does not establish
a native installation or a working network service. Project secrets and their
encryption key, OpenID Connect, broader invitations, durable watch replay,
break-glass, clustering and compaction, MCP, automatic updates and Windows
hosting are deferred. Until there is an account-scoped watch for a person's
membership changes, clients poll GET /me. Until installation health is an API
resource, clients derive it from node reports and apply a staleness rule to
`reportedAt` before using a report as evidence of current health.
