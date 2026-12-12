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

### Linux mesh

Give each participating node a concrete UDP address with
`serve --mesh-advertise ADDRESS:PORT`. The local WireGuard interface defaults
to `cnvwg0` and its listen port to `51820`. Set `--mesh-interface` and
`--mesh-listen-port` to change them. The corresponding configuration keys
are `mesh_advertise`, `mesh_interface`, `mesh_listen_port` and `mesh_socket`.
Environment overrides use the `CANAVERAL_CORE_MESH_` prefix and the uppercase
field suffix. An unset advertised address leaves the mesh unavailable.
An enrolled member also needs a committed host or control role.
The worker reserves UDP 51821 on the overlay for direct-path probes.

Run `canaverald mesh-worker` as the same service user in the provisioned
mesh network namespace. Set `--socket` to the daemon's runtime
`mesh.sock`, or specify the same path with `serve --mesh-socket`. Use a
private directory shared between the two processes. The worker checks its
caller by operating-system UID. Configure `--inside`, `--outside`,
`--underlay`, `--bpffs` and `--adapter-runtime` for the
[managed topology](../../docs/core/mesh.md#linux-adapter). Name owned links
with the `canaveral/<installation-id>/<node-id>` alias, keep the gate pair
down until first open, and provision a private bpffs mount and lock directory.
The host needs Linux 6.6 or later with WireGuard, TCX and BPF, including
`BPF_PROG_RUN`, and the worker needs `CAP_NET_ADMIN` and `CAP_BPF`.
Provisioning uses `ip` and `mount` with the corresponding system privileges.
The worker configures WireGuard through netlink. Start the regular daemon in the
authority namespace so enrolment and renewal remain reachable during fencing.

#### Provision a routed namespace on each Linux host

Keep the existing interface, addresses and default route in the host
namespace. The daemon, its enrolment and Raft listeners, and SSH stay
there. A newly created veth connects the host to the mesh namespace's
outside bridge. That bridge carries no IP address. The worker attaches
the permanent local-ingress deny hook before raising the gate veth pair.
The routed WireGuard address lives on the inside bridge. Advertise the
dedicated address and port.

Configure the host network manager to leave Canaveral's mesh and project
interfaces and their foreign routes and routing rules under Canaveral ownership.
For systemd-networkd, exclude those interfaces from matching `.network` files
or match them with `Unmanaged=yes` in the `[Link]` section. Set these
manager-wide options in a `networkd.conf.d` drop-in wherever networkd runs
in a namespace with Canaveral-managed routes or rules.

~~~ini
[Network]
ManageForeignRoutes=no
ManageForeignRoutingPolicyRules=no
~~~

These settings stop networkd from removing foreign routes and rules when it
starts. They are not enough on a DHCP uplink. A restart drops the uplink's
DHCP address and adds it back, and the kernel deletes every route through
an interface that loses its last IPv4 address, without a route
notification. The provisioner's host routes to the other hosts' mesh
endpoints go with it. Also keep the DHCP address across restarts in the
uplink's own network file, with a drop-in such as
`/etc/systemd/network/10-netplan-eth0.network.d/keep-dhcp.conf` for a
netplan-generated `10-netplan-eth0.network`:

~~~ini
[Network]
KeepConfiguration=dhcp
~~~

In a two-host test, a networkd restart with both settings did not interrupt
traffic. With only one of them, the endpoint routes were gone until they
were added again by hand.

Without them, the routes can still disappear, for example on a lease
loss. The daemon looks up the host route to each mesh endpoint on every
status refresh, every 500 ms. When one is missing it logs
`mesh_underlay_route_missing` with the affected endpoints and peers, at
most once a minute while it lasts, sets `needsOperator` in local status,
marks those peers `underlayRouteMissing` with no verified path, and stops
answering their project names. Paths to the other peers stay open. Rerun
the provisioner's `prepare` command with the same arguments: it adds each
owned route whose exact /32 is absent, and then the daemon logs
`mesh_underlay_route_restored`. The daemon does not add routes itself,
because it may lack the privilege and the provisioner's record holds the
routes' next hops. The check runs only in a namespace that holds the
provisioned route to the local endpoint.
Deletion of the worker's own routes in the mesh namespace fences the mesh
while the worker repairs them and obtains a fresh grant.
[networkd.conf](https://www.freedesktop.org/software/systemd/man/latest/networkd.conf.html)
[systemd.network](https://www.freedesktop.org/software/systemd/man/latest/systemd.network.html)

For NetworkManager, mark the same interfaces unmanaged in a
`NetworkManager.conf.d` drop-in in each namespace it runs in. Project
bridges are named `cb` and their ports `cv`, each followed by 12 hex
digits. Add the mesh WireGuard interface and the host veth to the outside
bridge by the names you provisioned.

~~~ini
[keyfile]
unmanaged-devices=interface-name:cb*;interface-name:cv*;interface-name:<wireguard>;interface-name:<host-veth>
~~~

[NetworkManager.conf](https://networkmanager.dev/docs/api/latest/NetworkManager.conf.html)

The worker checks the installed WireGuard peers and routes against its
journal every three seconds and soon after a route change on its WireGuard
interface. Watch for these warning conditions:

| Condition | Meaning |
| --- | --- |
| `mesh_enforcement_diverged` | Installed peers or routes differ from the journal; admission is fenced. |
| `mesh_enforcement_repair_failed` | Reinstalling the journaled projection failed; admission stays fenced and retries back off from 2 s to 30 s; a newer plan ends the repair. Logged once per episode, then at most once a minute while it keeps failing. |
| `mesh_enforcement_needs_operator` | The WireGuard device identity, listen port or fwmark changed, or an unrecognised route goes through the tunnel. The worker rewrites nothing; admission stays fenced until an operator restores the host, then the next check repairs it. Logged once per episode. |
| `mesh_enforcement_repaired` | The journaled projection is back and verified; admission resumes on the next fresh grant. |
| `mesh_route_notifications_unavailable` | Route change notifications stopped; checks continue every three seconds. |
| `mesh_underlay_route_missing` | Logged by the daemon: a host route to a mesh endpoint is missing in its namespace. The affected peers have no verified path until the provisioner restores the route. Logged once per episode, then at most once a minute. |
| `mesh_underlay_route_restored` | Logged by the daemon: the host routes to the mesh endpoints are back. |

The three-guest example assumes the management addresses are on-link.
Use the guests' actual management IPs for the three `LAN` values. Reserve
`198.18.124.1` through `198.18.124.3` for the isolated lab and
`169.254.241.1` for the local transit gateway on each host. On a routed
deployment, reserve routable endpoint addresses and pass an existing
on-link router as the next hop where needed. That router needs reciprocal
host routes to the three endpoint addresses.

The host operator owns IPv4 forwarding and the host firewall. Enable
forwarding only after the firewall limits this topology to WireGuard UDP
51820 between the owned host veth and the uplink, with the reserved local
and peer addresses in each direction. With forwarding enabled and a
permissive firewall, the host can forward other routable IPv4 transit.
The mesh gate fences overlay traffic. The host firewall controls transit
in the host namespace.

The dry run reports the forwarding setting and visible nftables and
legacy iptables forward-chain policies. Review the complete rules with
`sudo nft list ruleset` and `sudo iptables-legacy-save` where available. Pass
`--acknowledge-host-forwarding` after reviewing the policy.
The provisioner creates the named network namespace and its links. It
leaves sysctls and firewall rules as configured.

~~~bash
# Use 1 for the control, 2 and 3 for the joined hosts.
THIS=1
LAN=(unused 192.0.2.11 192.0.2.12 192.0.2.13)
: "${INSTALLATION:?set the installation UUID}"
: "${NODE:?set this node UUID}"
: "${STATE:?set the existing daemon state directory}"
: "${RUNTIME:?set the existing daemon runtime directory}"

MESH_NS=cnv-mesh
PROJECT_GUARD="$RUNTIME/mesh-project/ready.json"
endpoint="198.18.124.$THIS"
provision=(
  --namespace "$MESH_NS" --host-link cnv-mesh-host
  --installation "$INSTALLATION" --node "$NODE"
  --endpoint "$endpoint" --gateway 169.254.241.1
)
for peer in 1 2 3; do
  if [[ $peer != "$THIS" ]]; then
    provision+=(--peer "198.18.124.$peer=${LAN[$peer]}")
  fi
done
# Run after installing the host forwarding policy described above.
sudo sysctl -w net.ipv4.ip_forward=1
sudo bash script/provision_mesh_linux.sh prepare --dry-run "${provision[@]}"
sudo bash script/provision_mesh_linux.sh prepare --acknowledge-host-forwarding "${provision[@]}"
sudo ip netns exec "$MESH_NS" sh -eu -c '
  sysctl -w net.ipv4.ip_forward=1
  if [ -e /proc/sys/net/bridge/bridge-nf-call-iptables ]; then
    sysctl -w net.bridge.bridge-nf-call-iptables=0
  fi
'
~~~

Use the installation and node UUIDs from the enrolment output or operator
node list. The provisioner adds only mesh-specific /32s outside existing
non-default routes and active socket peers. A rerun of `prepare` adds back
an owned host route whose exact /32 is absent, then verifies ownership
and the host routes; with `--dry-run` it prints the routes it would add.
It accepts the project bridges and ports a routed host executor adds to
the mesh namespace, and refuses any other link. It refuses to use an existing namespace
or host link without a matching ownership marker.

For a lab where the daemons run as root, run the following in a separate
session on each guest. For a service-account daemon, run the worker under
that same UID with the mesh capabilities and private paths described above.
Use absolute state and runtime paths. The mesh worker and routed host
executor share the same UID and guard path. The executor creates the
mode-0600 guard file after it verifies the routed boundary, with the current
boot and network namespace identity. Create only its mode-0700 parent
directory. A mesh worker started without `--project-guard` cannot accept
project prefixes.

~~~bash
sudo install -d -m 0700 "$STATE/mesh-adapter" "$RUNTIME/mesh-bpffs" \
  "$(dirname "$PROJECT_GUARD")"
mountpoint -q "$RUNTIME/mesh-bpffs" ||
  sudo mount -t bpf -o mode=0700 bpf "$RUNTIME/mesh-bpffs"
sudo ip netns exec "$MESH_NS" canaverald mesh-worker \
  --socket "$RUNTIME/mesh.sock" --bpffs "$RUNTIME/mesh-bpffs" \
  --adapter-runtime "$STATE/mesh-adapter" \
  --project-guard "$PROJECT_GUARD" \
  --inside g-in --outside g-out --underlay mesh-lan
~~~

Start or restart the existing daemon in the host namespace with its
usual arguments plus `--mesh-advertise "$endpoint:51820"`. Use the same
API, Raft and enrolment addresses. Inspect each host with
`canaverald --output json status --local --state-dir "$STATE" --runtime-dir "$RUNTIME"`.
Wait for the gate to open and both other members to show
`directPathVerified: true`. Test overlay traffic with
`sudo ip netns exec cnv-mesh ping -6 PEER_OVERLAY_ADDRESS`, using the
peer address from local status.

On a routed container host, add the following object to the existing host
executor configuration before starting the executor. Add or remove it
only on a host without project networks; see
[changing a host's network mode](../../docs/core/workload-networks.md).
The executor refuses to start otherwise. Keep the executor
process in the host namespace. The `namespace` path tells its networking
tools which namespace to enter. The commands below use the root-owned lab
configuration. If `--mesh-interface` is set, set `MESH_INTERFACE` to that name.

~~~bash
: "${EXECUTOR_CONFIG:?set the existing executor configuration path}"
: "${QUEUE:?set the existing executor queue directory}"
MESH_INTERFACE=cnvwg0
sudo bash -eu -s -- "$EXECUTOR_CONFIG" "/run/netns/$MESH_NS" \
  "$MESH_INTERFACE" "$RUNTIME" "$PROJECT_GUARD" <<'SH'
umask 077
config=$1
next=$(mktemp "$(dirname "$config")/.executor.XXXXXXXX")
trap 'rm -f -- "$next"' EXIT
jq --arg ns "$2" --arg interface "$3" --arg runtime "$4" --arg guard "$5" \
  '.routedNetwork = {namespace:$ns,interface:$interface,meshRuntime:$runtime,projectGuard:$guard}' \
  "$config" > "$next"
mv -T -- "$next" "$config"
SH

sudo canaverald host-executor --state-dir "$STATE" --queue "$QUEUE" \
  --config "$EXECUTOR_CONFIG"
~~~

For an executor managed by a service, restart its existing unit in place
of the foreground `host-executor` command.

Follow [the TCP publication commands](../../docs/core/ingress.md) to enable and operate ingress on a routed host.

The hosted `core/foundation` job tests plan fetches over mTLS in
[`mesh_plans_follow_committed_rotation_and_removal_over_mtls`](src/node_enrolment/control.rs).
It also sends a plan request through the visitor TLS lane without an
enrolled client certificate and expects `invalid_credentials`.

To remove the topology, stop the worker and any other process inside
`cnv-mesh`, then run on the same host.

~~~bash
sudo bash script/provision_mesh_linux.sh teardown "${provision[@]}"
sudo umount "$RUNTIME/mesh-bpffs"
~~~

Keep the node's state and mesh journal across a topology teardown or a
reboot. Provision the same topology again before restarting the worker.
This provisioning is an operator step. The daemon configures WireGuard
and attaches its hooks after the network namespace exists. Managed
installation of the namespace, routes, firewall and worker lifecycle
still needs service and installer wiring.

The private key lives in the node's mode-0600 `mesh-key.json`. Enrol again
with a new state directory for a new incarnation. To rotate the current
incarnation's WireGuard key, stop its daemon and run
`canaverald mesh-rotate-local --state-dir PATH`. The next start commits the
replacement and peers apply it with zero receive grace. A key pending
publication survives a daemon restart. Keep the per-incarnation
`mesh-journal-*` directory with the key. An already provisioned daemon
requires an intact journal and a newer committed revision on restart.

`canaverald status --local` reports the gate, the last read-back revision per
peer, the most recent WireGuard handshake age where known, the overlay
address and whether a direct probe has verified the path. It omits keys.
`mesh_unavailable` also covers non-Linux hosts and unqualified workers.
The lab uses committed direct endpoints. A bound encrypted probe selects
the path before a workload may use it. Opaque relay and NAT discovery
integration remain later steps.

### Protected execution heartbeats

Ordinary renewal defaults to off. Start the sole control voter with
`serve --ordinary-renewal true`, `CANAVERAL_CORE_ORDINARY_RENEWAL=true`, or
`"ordinary_renewal": true` in its configuration. The replicated store must
have one committed voter, the local control node, with no learners or
membership change in progress. Startup requires an enrolment listener and
durably pins the roster against the applied store state. A process that
detects a roster change refuses new authority with
`ordinary_renewal_membership_changed` in control logs and
`renewal_membership_changed` in heartbeat responses. The store independently
checks the durable pin before committing and signing renewals.

The enrolled daemon passes the placement offer to the separate
`host-executor` through its private queue. Each container supervisor records
its own challenge and contacts control over enrolment mTLS. The first
authorisation commits a leader-proven admission for that exact permit and
execution before returning its signed horizon. Control retires the admission
when it commits a confirmed exit, a definitive pre-launch refusal or a
proven absence after cleanup. An uncertain execution retains its hold. The
member loop accepts an optional supervisor mailbox for other execution
paths, but `serve` attaches none, so container supervisors use only their
own enrolment connection. A
replica with renewal off can apply committed admissions and renewals. The production setup is in
[Enrolled Linux host supervisor](../../docs/core/containers.md#enrolled-linux-host-supervisor).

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

## Remote service placement

Pass `serve --registry-imports PATH` on control.
The file is owner-only JSON. Each entry has a `project` object with
`organisationId` and `projectId`, an `imageId` matching the service spec, and
a `reference` of the form `registry.example/repository@sha256:<digest>`.
Control resolves the reference only for that project and only when its
effective policy permits registry images. This path uses anonymous registry
access.
