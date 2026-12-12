# Publish a service port over TCP

Use an enrolled Linux ingress node with [routed networking](workload-networks.md#routed-linux-hosts) and an existing service with a named TCP port. The control cluster needs a stable single voter for committed ingress projections. The operator, project owner and publisher each sign in to the public API with their own session. The project member's permission to publish is independent of permission to edit services and routes.

The commands use the `canaveral` client. On a build that still bundles the client with the daemon binary, set `CANAVERAL_CLIENT=canaverald`.

~~~bash
: "${CONTROL_API:?set the control API origin}"
: "${CONTROL_CA:?set the CA certificate path}"
: "${OPERATOR_SESSION:?set the operator session file}"
: "${OWNER_SESSION:?set the project owner session file}"
: "${PUBLISHER_SESSION:?set the publishing member session file}"
: "${ORG_ID:?set the organisation UUID}"
: "${PROJECT_ID:?set the project UUID}"
: "${PUBLISHER_MEMBER_ID:?set the publishing member UUID}"
: "${INGRESS_NODE_ID:?set the enrolled ingress node UUID}"
: "${INGRESS_ADDRESS:?set the exact advertised listener IP address}"
: "${SERVICE_ID:?set the service UUID}"
: "${BACKEND_PORT_NAME:?set the named service port}"

PUBLIC_PORT=9000
ROUTE_ID=${ROUTE_ID:-$(uuidgen)}
common=( "${CANAVERAL_CLIENT:-canaveral}" --api "$CONTROL_API" --ca-cert "$CONTROL_CA" --output json )
operator=( "${common[@]}" --session-file "$OPERATOR_SESSION" )
owner=( "${common[@]}" --session-file "$OWNER_SESSION" )
publisher=( "${common[@]}" --session-file "$PUBLISHER_SESSION" )
scope=( --organisation "$ORG_ID" --project "$PROJECT_ID" )
~~~

## Configure the ingress node

From the operator client, add the ingress role and preserve the node's other roles. Allow the exact IP that the node will listen on and delegate the chosen port to the project. Allow incoming TCP for that IP and port in the network and host firewall policies.

~~~bash
umask 077
inputs=$(mktemp -d)
trap 'rm -rf -- "$inputs"' EXIT

"${operator[@]}" node show "$INGRESS_NODE_ID" > "$inputs/node.json"
jq -e '.cluster.roles | .host = ((.host + ["ingress"]) | unique)' \
  "$inputs/node.json" > "$inputs/roles.json"
node_version=$(jq -er '.version' "$inputs/node.json")
"${operator[@]}" node update "$INGRESS_NODE_ID" --version "$node_version" \
  --roles-file "$inputs/roles.json"
"${operator[@]}" ingress operator set-addresses "$INGRESS_NODE_ID" \
  --address "$INGRESS_ADDRESS"
"${operator[@]}" ingress operator set-delegation "${scope[@]}" \
  --range "$PUBLIC_PORT-$PUBLIC_PORT"
"${operator[@]}" ingress operator limits
~~~

Both setters replace their list. Repeat `--address` or `--range` to retain other entries. The API refuses wildcard, loopback, mesh and project-network listener addresses.

On the ingress host, add `ingress: true` to the [routed host executor configuration](../../crates/canaverald/README.md#provision-a-routed-namespace-on-each-linux-host). The same executor owns the workload and ingress bridges, including on a node that serves ingress alone. Keep the executor and the mesh worker on the same host and point both at the same project guard file. Start the executor in the host network namespace. Set its open-file limit to cover two descriptors per configured connection, two per listener slot for its socket and namespace, and 1,088 for the accept queue and executor. The default configuration needs at least 17,600 descriptors.

~~~bash
: "${STATE:?set the existing daemon state path}"
: "${QUEUE:?set the existing host executor queue path}"
: "${EXECUTOR_CONFIG:?set the existing routed executor configuration path}"

sudo bash -eu -s -- "$EXECUTOR_CONFIG" <<'SH'
umask 077
config=$1
next=$(mktemp "$(dirname "$config")/.ingress.XXXXXXXX")
trap 'rm -f -- "$next"' EXIT
jq -e 'select(.routedNetwork != null) | .ingress = true' "$config" > "$next"
mv -T -- "$next" "$config"
SH

sudo bash -eu -s -- "$STATE" "$QUEUE" "$EXECUTOR_CONFIG" <<'SH'
ulimit -n 17600
exec canaverald host-executor --state-dir "$1" --queue "$2" --config "$3"
SH
~~~

For a service-managed executor, set the service's open-file limit and restart its existing unit in place of the foreground command. The API returns `ingress_platform_unavailable` until the executor first reports to control. Retry after the worker starts with a new operation ID and the same body. If the route reports `descriptor_limit_insufficient`, raise the open-file limit or lower the configured node connection and listener limits.

## Create and publish the route

Run the following client commands after the worker starts. Repeat the `--bind` flag to publish the same port on additional delegated nodes or addresses.

~~~bash
"${owner[@]}" ingress project "${scope[@]}" grant "$PUBLISHER_MEMBER_ID"

jq -n --arg service "$SERVICE_ID" --arg port "$BACKEND_PORT_NAME" \
  --argjson public "$PUBLIC_PORT" '{
    schemaVersion: 1,
    name: "public-tcp",
    workload: {
      kind: "route",
      config: {
        listener: {kind: "tcp", port: $public},
        backend: {kind: "service", serviceId: $service, port: $port},
        audience: "public"
      }
    }
  }' > "$inputs/route.json"
route_generation=$(
  "${owner[@]}" permanent "${scope[@]}" route create "$ROUTE_ID" \
    --spec "$inputs/route.json" | jq -er '.generation'
)
publication_op=$(uuidgen)
"${publisher[@]}" --operation-id "$publication_op" ingress project "${scope[@]}" \
  publish "$ROUTE_ID" --generation "$route_generation" \
  --bind "$INGRESS_NODE_ID@$INGRESS_ADDRESS"

for attempt in $(seq 1 30); do
  publication=$("${publisher[@]}" ingress project "${scope[@]}" show "$ROUTE_ID")
  if jq -e '.state == "serving"' <<<"$publication" >/dev/null; then break; fi
  sleep 1
done
jq -e 'select(.state == "serving")' <<<"$publication"
"${owner[@]}" service "${scope[@]}" show "$SERVICE_ID" | jq '.ingressRoutes'
nc -z -w 2 "$INGRESS_ADDRESS" "$PUBLIC_PORT"
~~~

The project connection cap applies across the installation. Traffic concentrated on one node can reach that node's share first and report `project_connection_share_exhausted`. Retained nodes keep the smaller share during a change. New nodes wait for incompatible grants to expire. A route without a ready replica reports `no_ready_replica`. The operator can change the default 60-second idle timeout with `ingress operator set-limits`, using the document returned by `ingress operator limits`. The supported range is 1 through 86,400 seconds.

The node listener limit defaults to 64 and can be set as high as 512.
The project route limit defaults to 16 and can be set as high as 256.
An ingress node reports every listener in each refresh. Control renews the
node's status for three committed seconds and stores listener states when
they change. Fewer than four refreshes per node per five seconds gives
`ingress_refresh_rate_too_low`.
Update all control nodes before upgrading executors to the complete report format.

~~~bash
"${operator[@]}" ingress operator limits \
  | jq '.connectionIdleSeconds = 120' > "$inputs/limits.json"
"${operator[@]}" ingress operator set-limits "$inputs/limits.json"
~~~

A drain or role removal withdraws that node's binding. If it was the last
binding, the route can report `node_binding_withdrawn` while the old claim
clears. Once the claim is inert, publish again to create a fresh binding.
For a route that still serves through other nodes, withdraw the remaining
claim before publishing the replacement set of nodes.

## Withdraw the publication


Use the publication's claim generation for withdrawal. The route resource generation was used to publish. Control holds the port and attachment until it receives proof that the listener and connections are closed, or until a confirmed fence and grant expiry establish that proof.

~~~bash
claim_generation=$(
  "${owner[@]}" ingress project "${scope[@]}" show "$ROUTE_ID" \
    | jq -er '.claimGeneration'
)
withdrawal_op=$(uuidgen)
"${owner[@]}" --operation-id "$withdrawal_op" ingress project "${scope[@]}" \
  withdraw "$ROUTE_ID" --generation "$claim_generation"

for attempt in $(seq 1 45); do
  publication=$("${owner[@]}" ingress project "${scope[@]}" show "$ROUTE_ID")
  if jq -e '.state == "inert"' <<<"$publication" >/dev/null; then break; fi
  sleep 1
done
jq -e 'select(.state == "inert")' <<<"$publication"
"${owner[@]}" ingress project "${scope[@]}" revoke "$PUBLISHER_MEMBER_ID"
~~~

## Claim a hostname

The hostname workflow reserves web ports, records the project claim, and
verifies DNS control. This slice stops at `verified` in the public API.
Certificate orders, key delivery and HTTPS forwarding belong to the serving
slice.

Create a public route with the `https` listener and the named TCP port of a
service in the same project. Canaveral uses the lower-case IDNA name, without
the trailing dot. IP literals, single labels, wildcards, and names in reserved
DNS zones are refused, including the installation’s internal `.cnv` zone.
The canonical name is limited to 242 bytes to leave room for the proof prefix.

From the operator client, reserve the shared web ports on each advertised
ingress node. The exact addresses must already appear on the node's ingress
allowlist. This replaces the node's reservation, so include all its shared
addresses and ports. An existing TCP claim prevents a reservation for its
port. Once reserved on any node, that port is unavailable to new TCP claims
across the installation.

~~~bash
"${operator[@]}" ingress operator set-shared-web-listeners "$INGRESS_NODE_ID" \
  --address "$INGRESS_ADDRESS" --port 80 --port 443
"${operator[@]}" ingress operator hostname-limits
~~~

Grant the publisher the same permission used for TCP publication. Use the
HTTPS route's resource generation when claiming. Repeat `--node` to name
additional serving nodes. Every named node needs a shared port 443 reservation.

~~~bash
"${publisher[@]}" ingress project "${scope[@]}" hostname claim "$ROUTE_ID" \
  --generation "$route_generation" --node "$INGRESS_NODE_ID"
"${publisher[@]}" ingress project "${scope[@]}" hostname txt "$ROUTE_ID"
~~~

Publish the returned TXT record at `_canaveral.<hostname>`. For example,
use `_canaveral.app.example.com` for `app.example.com`. This leaves
the service name available for a CNAME. The value is public
proof data specific to this installation, project, hostname and claim
generation. A pending claim consumes project capacity. Other projects may
claim the same name until proof succeeds. Verify with the claim generation
after the TXT record is visible to the control node's system-configured
recursive resolver.

~~~bash
claim_generation=$(
  "${publisher[@]}" ingress project "${scope[@]}" hostname status "$ROUTE_ID" \
    | jq -er '.generation'
)
"${publisher[@]}" ingress project "${scope[@]}" hostname verify "$ROUTE_ID" \
  --generation "$claim_generation"
~~~

The response records the result, observation time and verifier. A mismatched
value reports `token_missing`. Lookup failure, timeout, invalid answer and
answer limit exhaustion each have their own result. A CNAME at the proof
record is refused. Canaveral trusts the control node’s recursive resolver
and performs no DNSSEC validation. A recursive cache can retain a removed
record until its TTL expires.

A project with publication permission can make control look up a public name
of its choosing. Each lookup is bounded to three seconds, 32 records and 4,096
TXT bytes. A control node admits one lookup per route, two per project and
eight in total. After a nonmatching result commits, the claim waits five
seconds before another lookup. Exceeding these limits reports `hostname_verification_limited`.
Use a fresh operation ID for a new observation. A replay returns the
original committed result without another lookup. The first matching proof
wins. A competing claim reports `hostname_unavailable` without identifying
the holder. A verified name whose later proof fails stays held until the
claim is withdrawn. There is currently no forfeit or operator force-release.

The operator can adjust the defaults with `set-hostname-limits`. A project's
16 hostname slots share its TCP route budget. A withdrawing claim keeps its
slot until release. The serving limit defaults to 256 connections per
hostname per ingress node, within the project and node limits. The control
store tracks up to four new certificate order attempts per project and 20
per installation per rolling 24 hours by default. Each new order consumes a
fresh matching verification.

~~~bash
"${publisher[@]}" ingress project "${scope[@]}" hostname withdraw "$ROUTE_ID" \
  --generation "$claim_generation"
"${publisher[@]}" ingress project "${scope[@]}" hostname status "$ROUTE_ID"
~~~

When serving authority has been granted, the old project keeps the name until
each node proves withdrawal for the exact claim and node incarnation, or
control confirms fencing and the last grant expires. The leader cancels any
outstanding certificate attempt, including an unknown creation, to allow
release. A claim with neither a serving grant nor an outstanding order can
release in the withdrawal commit. A different project must complete a fresh
DNS lookup after release to acquire the name.

### Certificate order lifecycle

A certificate attempt consumes a new matching DNS proof and one slot in each
rolling-day order budget. Renewals share these budgets with new orders. The
control leader records intent before creating or finalising an authority order.
If a creation has no recorded URL after five committed minutes, the leader
rechecks the TXT proof and repeats new-order for the same attempt without
spending another budget slot. This can recover the authority's pending order
for that account and hostname. A finalisation with a lost reply is resumed by
reading the known order at the certificate authority.

The order progresses from fresh proof to challenge publication,
acknowledgement, finalisation and certificate storage. The challenge must be
acknowledged within 60 committed seconds. Confirmed failures record a reason
and retry after five committed minutes. Renewal becomes due at two-thirds
of the certificate lifetime. A failed renewal retains the prior certificate
until its expiry.

### Certificate authority configuration

The control daemon accepts the Let's Encrypt production or staging directory
URL in `acme_directory`, the `--acme-directory` flag, or
`CANAVERAL_CORE_ACME_DIRECTORY`. The flag or environment value takes
precedence over the configuration file. Production is the default.
Set `acme_directory` to
`https://acme-staging-v02.api.letsencrypt.org/directory`
for staging. Every control node handling the installation's orders needs
the same selection. Keep the directory fixed while an order is outstanding.

The adapter uses the supplied P-256 account key and requires explicit
acceptance of the authority's terms before account registration. It
restricts network requests to the configured authority and accepts only
an exact-name HTTP-01 authorization. If a finalisation response is lost,
recover the known order and read its status before deciding whether to
send the CSR again. The configuration and adapter alone initiate no orders.

### HTTP-01 projection and acknowledgement

Before opening an order, each advertised node needs reservations for ports 80
and 443. The control leader records the authority's order URL before looking up
its challenge. If the authority already considers the authorization valid, the
leader can record that the order is ready without publishing an HTTP-01 grant.

Ingress projection version 2 sends `hostnameChallenges` on the existing
authenticated node channel. Each grant names the route and claim generation,
order attempt, exact hostname, port-80 addresses, token and key authorization.
Only a currently eligible, unfenced incarnation selected by the claim receives
it. A challenge grant extends the claim's withdrawal watermark. The node serves
from the current table only within its independent lease and a three-second
local freshness window. The portable responder checks the destination address,
HTTP method, Host authority and exact raw challenge path.

A node reports the revision of the installed table using `challenge_ack` on
its next snapshot request. Control matches the acknowledgement to the issued
projection and authenticated identity revision and accepts it only within three
committed seconds of issuance. It commits `ConfirmChallenge` only when every
advertised node has a current acknowledgement. The local leader rechecks the
gate immediately before asking the authority to validate. If acknowledgements
are still missing at the 60-second committed deadline, the order records
`challenge_timed_out` and the normal retry time. Withdrawal, fencing or loss of
eligibility stops new grants. Finalisation or failure removes the challenge.
An advertised node that stays offline blocks validation and renewal until the
hostname is withdrawn and re-claimed with a reachable set of nodes.

### Shared HTTP listener

The node binds port 80 on its reserved addresses while an exact verified or
active hostname has a current HTTP grant. Projection version 2 carries these
names in `hostnameHttp`. An exact challenge GET returns the key authorization
as `application/octet-stream`. Other requests for a known Host get a 308
redirect to its canonical HTTPS URL with the original path and query.
Unknown or missing Host and methods other than GET on the challenge path get
the same empty 404 response. Malformed HTTP is refused.

The node acknowledges the challenge revision after every challenge address is
bound. A failed bind logs `hostname_http_listener_bind_failed` and is eligible
for retry on a subsequent fresh projection after one second. A withdrawal
removes the name and stops outstanding HTTP responses before acknowledgement.
When the last name for an address leaves, the socket closes. Admission and
responses stop at the earliest of snapshot freshness, the independent node
lease and the grant deadline less the ingress margin.

HTTP/1 limits headers to 8 KiB and 32 fields, the request line to 2 KiB,
header reads to two seconds, and a connection to three seconds. Each connection
serves one request and passes only its headers to the HTTP parser. A node admits up to 64 HTTP
connections within the node connection budget. A bounded handoff queue holds
up to 16 sockets awaiting HTTP admission.

### Shared HTTPS admission

Projection version 2 carries exact hostname grants for port 443 in
`hostnameHttps`. Each grant lists the reserved addresses, the claim
generation, the certificate reference and the connection shares. The node
binds an address while it has a fresh grant and a locally installed certificate
for at least one of its names. The port 443 front is available through the
worker adapter. The ordinary daemon leaves it dormant pending the engine and
certificate delivery integration.

The front reads one TLS handshake record with a payload of at most 16 KiB
within two seconds. A ClientHello can span TCP reads, and must fit entirely
within that record. Admission folds ASCII case in the SNI DNS name and
looks up the exact canonical name on the receiving address. Missing SNI,
trailing dots, IP literals, unknown names and invalid ClientHellos all close
silently. A bounded queue holds 16 accepted sockets and at most 64 can be
reading their ClientHello at once. Pending reads count against the node budget.

Defaults allow 256 admitted connections per hostname on each serving node.
HTTPS and TCP use the same installation-wide project connection shares and
HTTPS, TCP and port 80 use the same node budget. The node's local admission
status tracks whether a hostname is listening on any of its reserved addresses,
admitted connections, and refusal counts by cause. It reports refusals before hostname attribution
separately. The status contains no credential material.

The front passes the socket and the original ClientHello bytes to the worker.
The worker must read those bytes first, enforce an HTTP authority that matches
the admitted SNI on every request, and dial only the project's authenticated
attachment permits. It owns no public listener and must keep bounded memory
and descriptors. A successful certificate reload leaves established
connections open. When a reload fails, the name pauses new admission and
keeps its existing connections within their current cutoffs. The hand-off
stays registered with the front for the whole
connection so closure releases its budget and the front can shut it down
independently.

The snapshot cutoff stops new admissions. Existing connections are closed at
the earliest of the node lease, the grant cutoff and the certificate expiry
with the ingress safety margin. An explicit withdrawal closes the exact claim
generation's connections before acknowledgement. Fencing closes all public
sockets. When the last eligible name for an address leaves, its listener closes.

### Certificate key custody

Before enabling managed certificates, provision one 32-byte random wrapping
key for the installation. Generate it once in the operator's secret
provisioning step. With a private destination directory and a fresh path,
this shell example creates the binary key with mode 0600.

```sh
(umask 077; set -C; openssl rand 32 > "$key_file")
```

Install the same file on each control node before promotion, owned by the
daemon user with mode 0600. The default name in the daemon state directory
is `hostname-wrapping-key`. Override the path with
`--acme-wrapping-key-file`, `CANAVERAL_CORE_ACME_WRAPPING_KEY_FILE`, or
`acme_wrapping_key_file` in the daemon configuration. Back it up separately
from Raft snapshots and supply it when restoring or replacing a control node.
Remove the local copy when decommissioning a control node. The first enabled
leader commits a write-once HMAC check tag before using the key. An installation
with existing sealed accounts first checks that the key can open those accounts.
A missing, unreadable or incorrect key causes
`hostname_wrapping_key_unavailable` for orders and certificate delivery.
Hostname status reports the leader's issue as `missing` or `mismatch`.
Recovery uses the backed-up key. Rotating the wrapping key requires an offline
migration to re-encrypt existing records and establish a new check tag.

The control leader seals the ACME account key before registering it. Account
records are scoped to the installation and the production or staging
directory. Each certificate attempt gets a new leaf key, sealed before CSR
submission. The authenticated data binds it to the installation, project,
route, hostname, claim generation and order attempt. The encrypted rows use
ChaCha20-Poly1305 and are part of the unreleased 50/47 store format.
Finalisation verifies the issued leaf against the saved key and exact hostname
before replacing the live certificate record. Renewal failures preserve that
record through its expiry.

An ingress node fetches the exact route and claim generation over the
mutually authenticated ingress channel. Control checks the node identity
revision, advertised membership, serving grant, fencing and certificate
lifetime before decrypting. The response carries the public chain and private
key for that recipient only. Part C uses the fetch with its serving projection
and keeps the key in memory within the local serving grant. Certificate
fetches currently have no per-node rate limit.

### Enable certificate ordering and check status

Enable the worker after provisioning the wrapping key. Set
`acme_accept_terms` to `true`, pass `--acme-accept-terms true`, or set
`CANAVERAL_CORE_ACME_ACCEPT_TERMS=true` to accept the selected authority's
terms and start managed orders. The worker runs on the control leader where
the existing single-voter ingress clock is available. The HTTP-01 listener
on each advertised address must be available to the certificate authority.

The worker scans verified claims, rechecks their TXT proof before sending a
new order or a CSR, and records the authority URL and encrypted leaf key
before progressing. The scan waits for every advertised node to be eligible
and to have both shared ports reserved before starting an attempt. Temporary
authority errors pause requests for the route for five committed seconds,
doubling on repeated errors up to five minutes. This delay is kept in memory
and clears after a successful step. The successor reads the stored order
before retrying finalisation. A creation with no recorded URL shows `creation_uncertain`
after 60 committed seconds from the attempt start. A known URL can be recorded
by the former leader against the exact attempt and revision while it remains
authorized to propose.

The hostname GET and `ingress project hostname status` include a
`certificate` object with state, expiry, last attempt time and any named
failure. Times are Unix seconds from committed state. `ready` means a
stored certificate is still within its lifetime. It can carry a failure
reason if the last renewal failed. Once expired, the status reports
`expired` while the worker still follows its committed retry schedule.
