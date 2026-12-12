# Canaveral daemon and CLI

`canaverald` serves the [foundation API](../../api/openapi.yaml), optionally
hosts the built dashboard and supervises the local node's inventory reports.
The library accepts an injected `Store`. The daemon uses durable SQLite with
single-voter Raft. It records the installation and node IDs in `identity.json`
in the state directory before serving traffic. Once that marker exists,
startup requires the matching database.

## Run locally

```sh
canaverald serve
canaverald setup --credential-file /path/printed/by/serve --display-name "Local operator"
canaverald login <account-id-from-setup>
canaverald --output json status
```

Setup and login prompt for passwords without echo. For automation, pass
`--password-file` pointing to a user-only file. Keep the newly issued setup
credentials and project keys printed by provisioning commands private. Those
commands return the credential once. `login` saves the bearer token in a
user-only file and prints the session metadata. Use `--session-file` for
separate sign-ins, such as an operator and a tenant owner. To join under an
existing account, sign in and use `setup --accept` with the invitation token.
Use `org create --self-owner` to take the initial ownership grant directly.
As an operator, use `org replace-setup <organisation-id>` while `ownerSetup`
is `pending`. The command invalidates the previous credential and prints
the new one once in `setupCredential`. As an organisation owner, pass the
pending member ID as the second argument to replace that member's setup.
A session file belongs to the exact API origin that issued it.

`org` manages organisations and pending first-owner setup. `member
--organisation UUID` manages organisation members and lists setup audit
records. Add `--project UUID` for project membership operations. `project`
and `key` manage resources in their respective parent scopes. A project
key starts with an empty allowlist unless `key create --project-read` is used.
`show` returns the version for edits and deletions. Pass it to
`update --version` or `delete --version`. Use `--limit` and `--cursor` on
list commands to page through results.

| Exit code | Meaning |
| --- | --- |
| 0 | Success |
| 2 | Invalid input, configuration or local file error |
| 3 | Authentication or access denied |
| 4 | Resource absent or cursor expired |
| 5 | Conflict or failed version precondition |
| 6 | Rate limited |
| 7 | Network or server failure |

## Configure the daemon

Settings come from one optional JSON file, environment variables and flags.
A flag wins over the matching environment variable, which wins over the file.
Use `serve --config PATH` or `CANAVERAL_CORE_CONFIG` to select the file.

| JSON field | Flag | Environment suffix after `CANAVERAL_CORE_` |
| --- | --- | --- |
| `bind` | `--bind` | `BIND` |
| `origin` | `--origin` | `ORIGIN` |
| `tls_cert` | `--tls-cert` | `TLS_CERT` |
| `tls_key` | `--tls-key` | `TLS_KEY` |
| `dashboard` | `--dashboard` | `DASHBOARD` |
| `state_dir` | `--state-dir` | `STATE_DIR` |
| `runtime_dir` | `--runtime-dir` | `RUNTIME_DIR` |
| `control` | `--control true\|false` | `CONTROL` |
| `host` | `--host true\|false` | `HOST` |
| `installation_name` | `--installation-name` | `INSTALLATION_NAME` |
| `node_name` | `--node-name` | `NODE_NAME` |
| `max_connections` | `--max-connections` | `MAX_CONNECTIONS` |
| `max_connections_per_prefix` | `--max-connections-per-prefix` | `MAX_CONNECTIONS_PER_PREFIX` |
| `max_watch_streams` | `--max-watch-streams` | `MAX_WATCH_STREAMS` |
| `max_watches_per_principal` | `--max-watches-per-principal` | `MAX_WATCHES_PER_PRINCIPAL` |
| `watch_ping_seconds` | `--watch-ping-seconds` | `WATCH_PING_SECONDS` |
| `watch_missed_pongs` | `--watch-missed-pongs` | `WATCH_MISSED_PONGS` |

Both roles default to enabled. The host collects inventory without starting
workloads and reports it using the local node identity. The control role
serves the API. A host-only daemon must enrol before starting. An enrolled
host runs without a local control store or tenant API listener.

The default listener is `http://127.0.0.1:8080`. Set both PEM paths for TLS.
A non-loopback listener requires TLS. Set `--origin` to the exact address
browsers use, including scheme and any non-default port. For HTTPS the CLI
uses an explicit PEM trust anchor from `--ca-cert` or
`CANAVERAL_CORE_CA_CERT`. The CLI's `--api` or `CANAVERAL_CORE_API` takes the
origin without the `/api/v1` path. To reach a loopback listener remotely, use
an SSH port forward.

The defaults allow up to 512 concurrent connections, 64 per IPv4 /24 or
IPv6 /64 (loopback is exempt from the prefix limit), 128 authenticated
watch streams and eight streams per account or project key. Configure the
stream limits within the connection limit. Excess watch attempts get 429
with `Retry-After`. A separate budget covers pending authentication and
refusals. The daemon pings streams every 30 seconds and closes them after
two unanswered pings by default. The HTTP listener caps headers at 64
fields and a 16 KiB read buffer and closes connections with incomplete headers
after ten seconds. API request bodies are limited to 16 KiB and five seconds.
An API request has a 15-second deadline. A 408 after a mutation was
submitted can leave its result uncertain. To retry a replayable mutation,
send the same intent and operation ID.

Sign-in and setup each admit 30 attempts per minute per source prefix.
Sign-in permits five failed verifications per account and source prefix
per minute. After 50 failed verifications across prefixes, the daemon
paces subsequent verifications for that account at one every 1.2 seconds.
Setup checks the credential before using its separate password hashing pool.

## Dashboard and installer builds

Build the dashboard first, then embed its files in the release binary.

```sh
cargo build -p canaverald --release --locked --features embedded-dashboard
```

The feature is off by default. When enabled it reads `dashboard/foundation/dist`
from the repository root, or the directory named by `CANAVERAL_DASHBOARD_DIST`.
Relative values are resolved from this crate. The build requires `index.html`
and precompresses text with gzip when that saves space. The daemon needs
only the resulting binary. `canaverald --version --verbose` reports the
embedded dashboard's SHA-256 digest when available.

Point `serve --dashboard DIR` at a trusted build directory to override the
embedded files. With neither source the daemon serves a small page linking
to the API. Extensionless navigation with `Accept: text/html` can fall back
to `index.html`. HTML is revalidated and fingerprinted assets are cached
as immutable. The API namespace uses `no-store`. The dashboard CSP permits
scripts, fonts, images and connections from its configured origin,
including the WebSocket. It permits inline style elements for the dashboard's
dialog scroll locking and disallows inline style attributes.

## Install and remove the system service

The default build includes the installer. On Apple silicon macOS or Linux
with systemd, run the verified release executable from a directory outside
the service installation.

```sh
sudo ./canaverald install
```

The installer creates the service account, starts the service on
`127.0.0.1:8080` and reports the protected setup file's path when it is
pending. Run the same command to verify or repair the installed version.
To upgrade, run `sudo ./canaverald-next install` with the newer release.
The installer checks the state formats and restores the previous binary and
service definition if activation fails. Use `--allow-state-format-change`
for a deliberate format change. The installer then copies the stopped state
first and restores the copy if the upgrade rolls back.

Choose one removal mode and run it from the external release executable.

```sh
sudo ./canaverald uninstall
sudo ./canaverald uninstall --purge
sudo ./canaverald uninstall --purge-all-state-without-confirmation
```

Ordinary uninstall keeps state and the service account. Interactive purge
requires the current installation name from a healthy, installed daemon.
The last command purges without prompting.

The fixture tests generate both service definitions, run the installed daemon
on ephemeral loopback ports, and verify health, restart and removal against a
fake system root. Native account provisioning, launchd and systemd behavior,
permissions under the dedicated account, and cold-boot recovery require the
[hardware trial](../canaveral-install/TRIAL.md).

## Paths

`serve --system` selects the system defaults for a service manager.

| Mode | Configuration file | State directory | Runtime directory |
| --- | --- | --- | --- |
| macOS foreground | `~/Library/Application Support/Canaveral Core/config.json` | `~/Library/Application Support/Canaveral Core/state` | `~/Library/Application Support/Canaveral Core/runtime` |
| macOS system | `/Library/Application Support/Canaveral Core/config.json` | `/Library/Application Support/Canaveral Core/state` | `/Library/Application Support/Canaveral Core/runtime` |
| Linux foreground | `$XDG_CONFIG_HOME/canaveral-core/config.json` | `$XDG_STATE_HOME/canaveral-core` | `$XDG_RUNTIME_DIR/canaveral-core` |
| Linux system | `/etc/canaveral-core/config.json` | `/var/lib/canaveral-core` | `/run/canaveral-core` |

Linux uses `~/.config` and `~/.local/state` when the corresponding XDG
variables are unset. When `XDG_RUNTIME_DIR` is unset, it uses `runtime` in the
selected foreground state directory, including when `--state-dir` overrides
the default. The CLI always defaults to `session.json` in the foreground
state directory.

The daemon creates the owner-only `store/` subdirectory of the state
directory for `state.sqlite3`, its lock and its sidecars. Keep credentials,
TLS files and runtime files outside `store/`. The installer continues to
create the state directory and pass it as `--state-dir`. Development state
with a flat `state.sqlite3` layout is refused. Use a new `--state-dir` for a
fresh installation or the earlier daemon to reopen the old state. An
`identity.json` without its matching store is a fatal startup error.

The first startup writes `operator-setup.token` in the state directory
with mode 0600 before committing the bootstrap verifier. A foreground
daemon prints the file path on first startup. In system mode the installer
reports that path. The file stays in persistent state across restarts and
is removed durably once the credential is redeemed or expires. The state
owner can explicitly read a pending credential with `setup-credential`.
Pass `--state-dir` when the daemon uses a custom directory.

`canaverald --state-format-version` prints the state's SQLite schema, Raft
log format and snapshot format as `schema=N raft=N snapshot=TAG`, without
accessing state or configuration.

`status` gets installation, node and local control diagnostics through the API.
`status --local` uses filesystem permissions and works without a session or
network connection. Pass the same `--system`, `--config`, `--state-dir` or
`--runtime-dir` options as `serve` when needed. It reports store presence,
schema version, SQLite file format, and the total size of the database and
its sidecars. The last applied position is the daemon's latest sample with
its observation time. Raft status comes from the live daemon's private
runtime report and is unknown when that report is stale or absent. The
`installationName` field comes from a committed read and is present while
the daemon is running and that read is available.

## Tests

`cargo test -p canaverald --locked` exercises the HTTP API, WebSocket and CLI
against ephemeral loopback listeners. HTTP contract tests use the memory store.
The binary test covers acknowledged CLI writes across SIGKILL and restart
against SQLite.
The suite validates response bodies and documented headers using
`jsonschema` (MIT) in JSON Schema Draft 2020-12 mode. The normal suite includes
a TLS listener with a temporary self-signed fixture from `rcgen` (MIT OR
Apache-2.0).

To measure sequential read and write round trips on a warm connection, run
`cargo test -p canaverald --release --test durable durable_request_latency -- --ignored --nocapture`.

## Start a one-voter control replica

A fresh control daemon uses a standalone store and advances the logical
clock by default. To provision a one-voter replica, set
`serve --replication-bind ADDRESS:PORT` (or `replication_bind` in the
configuration file) on a fresh state directory. Use a specific IP address
and a nonzero port. The daemon writes its replication identity and keys
before creating the store and seals provisioning before serving.

The bind is fixed at creation. On restart, omit it or repeat the saved
address. Startup refuses missing replica provisioning, a missing provisioned
database, and requests to open a standalone store with a replication bind.

Replicated mode freezes the logical clock until same-term leader commands
land ([#206](https://github.com/seventwo-studio/canaveral/issues/206)).
Credentials, leases and holds do not expire, and clock-driven ephemeral
maintenance pauses.

## Enrol an inventory-only member


Start the control daemon with `serve --enrolment-bind ADDRESS:PORT` to
enable the dedicated TLS listener. The tenant API still uses its own
listener and authentication. Choose an address the member can reach. The
daemon advertises a concrete bound address at first boot. Set
`--enrolment-advertise ADDRESS:PORT` (or `CANAVERAL_CORE_ENROLMENT_ADVERTISE`,
or `enrolment_advertise` in the config file) when members reach a different
address. A wildcard listener needs an explicit advertised address. A standalone
daemon advertises its bound enrolment address without provisioning a replica. A
provisioned daemon reuses its recorded enrolment address on restart.
The operator can inspect `canaverald join-token material` before running
`canaverald join-token create`. The API returns `enrolment_unavailable` if
it has no advertised address to give to joining nodes. Use `node usage NODE_ID` for current bucket totals. The join offer contains
metadata and the complete join string. Protect that string like a setup
credential. The list returns metadata without the secret.

The joining machine reads the string from standard input or
`canaverald join --offer-file PATH --state-dir PATH`. The offer file must be
user-only. Run `canaverald serve --state-dir PATH` on that machine after join
succeeds. It reads the saved node identity and reports inventory over mTLS.
It runs without a tenant API or replica. Join can resume an incomplete
attempt with the original join string, also after the token has expired
once the token has bound this node's key: the resumed request proves
possession of that key. A new claim needs an unexpired token. To enrol a removed ID with a fresh
token, use `join --node-id UUID --previous-incarnation N` in a fresh state
directory. The recovery path for previous workloads and data is separate.

The version-one join string is `cnv1.` followed by unpadded base64url JSON.
It carries `installationId`, `endpoints`, `authorities` (public CA
certificates and SHA-256 DER fingerprints), and the one-time `token`.
Node messages use four-byte big-endian lengths followed by UTF-8 JSON.
The joining client authenticates the server with the pinned authorities
before sending the token. It sends a PKCS#10 request and a P-256 signature
over the TLS 1.3 exporter and the SHA-256 hash of the JSON request with its
proof field empty. This covers the CSR and all claim fields. The control node validates the
claim in the domain, activates it once and returns a node certificate
and the current public trust bundle. Inventory and renewal use the
enrolled certificate with mutual TLS. Fresh connections verify the
current bundle and node record. The control node does not enable TLS
resumption for enrolment or member connections. The listener caches its
server certificate and trust snapshot, rebuilds the trust view on committed
changes, and checks committed identity again before accepting a report.

A member whose certificate expired or whose issuer was removed opens
server-authenticated TLS using an authority it already pins. A
`reanchor` request includes the installation, node and incarnation, a
CSR for the enrolled signing key, and the same exporter-bound request
proof. The control node checks the active record and returns a fresh
certificate and trust view. If the member cannot authenticate any
reachable control node using a stored authority, the operator must
restore access to an already trusted control or remove the node and
issue a new offer for re-enrolment in a fresh state directory.

Control CA keys and member signing keys use ECDSA P-256 from the daemon's
ring provider. The control CA has zero subordinate CA depth. Member leaves
support client and server authentication and cannot issue certificates.
The default leaf lifetime is 12 hours to limit the time an offline cert can
be used. Members request renewal two hours early to tolerate interruptions.
Set `--node-certificate-seconds` on the control daemon and
`--node-renew-before-seconds` on members to override those defaults.
Set the renewal window below the configured lifetime for normal operation.
Keep clocks synchronised within 60 seconds. A certificate outside its
validity interval produces a clock-synchronisation diagnostic.

The logical clock driver requires a standalone Raft voter. On a replicated store, even with one voter,
the clock stands still until the store can prove the issuing node
led the term that committed the tick. Leases, sessions, setup credentials,
join tokens, preemption holds and notices do not expire while it stands
still. Refusal windows do not reopen. The daemon refuses new ephemeral
submissions, renewals and placement explanations with
`ephemeral_clock_unavailable` (503) when the store cannot advance time. A
retried submission or renewal whose operation already committed still
returns its recorded outcome: the receipt is looked up before the clock
check.

The listener permits up to 32 simultaneous TLS handshakes, four per IPv4
/24 or IPv6 /64, with a two-second deadline. It then allows up to six
seconds for a 16 KiB request and 128 KiB reply. The post-handshake pools
allow 16 visitors and 512 authenticated
members. Join requests have a per-minute budget of 30 per IPv4 /24 or
IPv6 /64 and 512 across all sources. Before verifying a re-anchoring proof,
the listener applies a separate budget of 64 per prefix and 256 across all
sources per second. At 64 requests per window, 512 attempts from one
prefix consume eight one-second windows of quota. Actual recovery time
also depends on handshake capacity and retry timing.
Invalid proofs spend only that visitor budget. Reports and valid re-anchoring
requests share a separate budget of eight per node per five seconds.
Members behind one NAT address share the four-handshake and 64-re-anchor
limits with the rest of the prefix. A fifth simultaneous handshake can
be refused even when the global pool has spare slots. An unsuccessful
contact can wait until the member's next 15-second inventory tick.
One busy prefix can also occupy all 16 shared visitor slots and delay
re-anchoring from another prefix. Distributed traffic can fill the
global handshake pool, and a network-level flood can fill the shared TCP
accept backlog before the daemon can apply its limits.
Enrolment bind, accept and local CA failures are retried independently
of the tenant API.

Private keys stay in owner-only files with mode 0600. The control node
keeps `control-ca.json` in the state directory and publishes only the
public certificate. Removing or demoting that node clears its trust
entry and the local supervisor removes its key when it observes the
committed change. The member persists `node-enrolment.json` before making
the first request and atomically replaces it on activation and renewal.
The pending record has a stable operation ID, node ID and key. It carries
no copy of the token. Only one daemon or join operation can own the state
directory at a time. The daemon checks the state directory and its parents
for trusted ownership and refuses symlink traversal through the data tree.
Whole-directory backups include private keys. Exclude `control-ca.json`,
`node-enrolment.json` and any protected join offer or bootstrap credential
files from backups intended to contain cluster state only.

A fresh daemon uses a standalone store unless `--replication-bind`
provisions a one-voter replica. It writes the
local key and installation/node marker before creating the SQLite store.
After committing bootstrap and publishing its CA, it seals the local
provision before opening the API. On restart a sealed provision requires
the original database and identity marker. A missing database or a
missing provision on a replicated store makes startup fail closed.
`--replication-bind` sets the address at provisioning. First provisioning requires a concrete nonzero port; later starts reuse it. Choose a stable
reachable address when provisioning nodes on different machines.

Replication can read the current installation ID, node records and
enrolled keys with `QueryKind::LocalCluster`. A
`ChangeSignal::subscribe()` receiver marks the trust view stale after a
committed change. Replication TLS uses the applied node records for peer
key pins and exact committed membership evidence for CA roots.

Members enrolled against a replicated daemon persist their control checkpoint
alongside the TLS key. Each successor binds the installation, epoch, log
position, peers, voter sets, public CA bundle and addresses. A member advances
after a majority of its pinned voter set signs the successor. Each set in a
joint configuration needs its own majority. A single pinned voter is a
majority of one, so someone with the first node's CA can mislead a member that
has been offline since before growth. Conflicting or unavailable evidence
leaves the persisted pins in place. If no pinned signer can be reached or the
anchor is older than retained evidence, the member remains on its current
pins. On its next report the member confirms the position it persisted.
`canaverald node control-set` lists hosts still awaiting confirmation and
the last set each confirmed. The response also reports any pending
membership intent visible at the read position.

Earlier enrolment state without a checkpoint keeps its authorities and endpoints
unchanged until it receives a checkpoint matching its existing pins.

To admit a control learner, first enrol the node and grant it control in
the node's roles. On that node, stop the host daemon and run
`canaverald control-request --replication-address ADDRESS:PORT` with its state
directory and advertised enrolment addresses. This writes the node's CA
locally and returns the public `AddLearner` change. The operator then submits
it as a membership intent. Start the learner with its committed
`--replication-bind` after applying the intent. The learner verifies the
admission against its enrolled pins before opening its store. Later starts
use the durable replica identity and require its database. If the process
crashes after sealing `identity.json` and before creating the learner
database, the operator must withdraw or remove that admission and enrol a
fresh incarnation. The sealed directory cannot be reused as an empty learner.
The store checks the enrolled identity, leaf key, control role and any
recorded CA at admission and promotion. Withdraw a pending admission before
editing its candidate in a way that would disqualify it. Change a voter's or
trusted learner's control authority through membership, which removes the
domain role and CA in the same commit when that authority leaves the bundle.

`canaverald --operation-id ID node membership REQUEST.json` submits one phase.
Use `{"action":"prepare","expectedRevision":REVISION,"change":CHANGE}` to
prepare, `{"action":"apply","expectedRevision":REVISION}` to apply and
`{"action":"withdraw","intentPosition":POSITION}` to withdraw. Reuse
the operation ID across phases and after a lost response. If the operation
entered joint consensus, use the pending joint revision to resume it.
When the pending intent shows `checkpointRequired`, submit
`{"action":"archive","position":POSITION}` to collect and commit its quorum
signatures. Repeat for each position shown, then apply at the joint revision.
An archive can be replayed after its response is lost. A returning member
can verify the retained signatures from a reachable control endpoint it can
authenticate even after the signers leave. If it cannot reach a source for
the retained chain, it keeps its existing pins.
Withdrawal is available before joint consensus. A transition specifies the
new voters and the disposition of each departing voter. Committing it clears
the domain control role and CA for a peer that loses signing authority.
A learner remains a Raft member after demotion, even if it loses its CA.
Commit `RemoveLearner` before deleting that node or enrolling a replacement
incarnation.

The daemon collects and commits signatures only on an explicit
`archive` action. A failed collection returns an unavailable problem with
its reason and missing signer IDs. `node control-set` shows the latest
failure observed by the answering daemon for the current blocker.

Commit each learner's HTTP API address with `UpdateEndpoints` before
promotion. The first voter uses its concrete API bind address unless
`--api-advertise` sets a different one. First provisioning requires one of
these concrete addresses. Ordinary application writes use
Raft forwarding with the original operation ID. A membership write on a
follower returns `control_leader_required` and the committed leader's API
address, or `control_leader_address_unavailable` when a verified remote
leader has no committed address. The local leader can repair its own address.
When a quorum cannot be confirmed, membership writes are refused. Reads of
the control set require ReadIndex.
A forwarded write can return 503 after it commits. Retry the same request
with the same operation ID so the leader can return the existing receipt.

Control key rotation needs a durable replacement private key before the
overlap is committed. A restart must recover both keys during the overlap.
Switch the local leaf to the new key and prove it is active before retiring
the old pin. The HTTP API currently rejects both pin changes.

The current ephemeral guard, `require_ephemeral_clock`, refuses joint or
multi-voter configurations. The production gate leaves durable admission
disabled, so the permit cannot submit a command yet. The queue integration
must enable durable admission on every replica and classify the tick as a
leader-proven command. That design permits several voters. A
`LeaderCommandReceipt` alone does not establish a current-term commit.

Workload recovery, WireGuard and the proof-authorized TLS key replacement
exchange are separate. The domain supports deliberate replacement of the
enrolled TLS key independently from ordinary renewal.

### Protected execution heartbeats

Ordinary renewal is disabled in production. It requires a fixed epoch and
roster, a committed admission for the exact execution, and a live supervisor
already controlling that execution. A scheduler reservation alone provides
no execution authority. The production member path has no supervisor
mailbox attached. Protected placement will submit the leader-proven
admission, attach the mailbox and retire the admission when execution
ends. A replica with renewal disabled can still apply the leader's
admissions and renewals. It refuses to originate or sign them.

The host renews over the enrolled mutual-TLS connection on a five-second
cadence. It divides the contact budget among the advertised endpoints,
rotates the starting endpoint and prefers the most recent endpoint that
answered over authenticated TLS. The worker counts failures by condition
and logs the first occurrence and subsequent powers of two. It checks
follower hints against the verified voter roster and endpoints.

The host observes the leader term and remembers it before sending the
heartbeat. The control listener queues up to 64 authenticated submissions in
order of admission, including the active writer. A full lane returns `busy`
and reserves no place.
Waiting ends when the connection closes or the advertised budget expires.
The host divides 4.75 seconds among its endpoints and sends the remaining
time for the current endpoint, allowing time to receive the reply. A timed-out
submission may still finish committing and keeps its daemon turn until the
store finishes. The store queues up to eight commands, including the active
write. A full store queue returns `unavailable` with an explicit
`not_submitted` marker, so the host keeps its prior submission state.
After uncertain delivery a retry in that term can recover the exact retained
confirmation or make the first proposal for a heartbeat that never applied.
The store keeps the latest confirmation per execution generation, capped at
512 per epoch. Retirement frees that generation's slot. Once the ledger
recognizes a heartbeat whose confirmation is gone, the retry expires and the
worker asks the supervisor for a fresh challenge. Replicated execution state
rejects reused challenges with different contents and non-increasing
challenges or send stamps for new requests. A newer term may confirm the
identical request again. The grant carries the applied position and the
issuing voter's committed CA signature. After checking quorum and the committed
confirmation, the signer waits up to 20 ms for progress on the same boot clock.

The host enforces the request age bound in the lease refinement model. The
send stamp belongs to the host's suspend-counting clock, so the control
node cannot compare it with its own clock. Each grant preserves that
stamp, and the supervisor checks its age using the original local clock
before applying the grant. Late replies convey zero execution authority.

Acceptance still open through the daemon includes forced historical
membership replay, snapshot installation during signing, and leadership
cuts inside each store signing boundary. The daemon test covers term
observation, proposal delivery and confirmation held across a leadership
change. It also checks that a roster edit cannot take effect between pin
and signing. Native controller clock jumps and reboot during signing
remain untested.
