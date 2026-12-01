# Self-hosting Canaveral

The TypeScript controller stores inventory and assigns work. Host runners connect outbound and report results. Operators provide persistent storage, credentials and HTTPS termination. Native runtime acceptance remains platform-specific.

For a controller using a private CA, the host runner accepts `host --ca-file`;
the TypeScript SDK accepts `caFile` for the same purpose.
See [verified TLS client and host setup](tls-clients.md). This option does not
install system trust or change enrollment approval.

## One server

Use Node.js 24 or later and the checkout's declared dependencies. The CLI lives
in `coordination/src/cli.ts`; run it from the repository root. Install dependencies,
create credentials once and start the controller:

```sh
npm --prefix coordination ci --ignore-scripts
npm --prefix coordination run build
node coordination/dist/src/cli.js init ./secrets
node coordination/dist/src/cli.js serve \
  --database ./state/orchestrator.sqlite3 \
  --admin-token-file ./secrets/admin.token \
  --enrollment-token-file ./secrets/enrollment.token
```

For a fresh database, the flag-based CLI records a stable identity beside the
database as `<database>.controller-id`. Preserve that file with backups. Existing
state without that identity requires an explicit `--controller-id` or controller
configuration; the CLI must not guess or adopt an identity. Back up retained state
and verify schema compatibility before starting the new controller against it.

The controller checks its configured TLS certificate and key files every ten
seconds. Renewed matching files replace the context for new TLS connections
without restarting the controller. An unreadable or mismatched pair leaves the
current certificate active and emits a fixed warning; the next check retries.
This follows Kubernetes Secret volume updates, so mount the directory rather
than a `subPath`. Existing connections continue until their normal closure.
Certificate issuance, renewal health and expiry monitoring remain operator
responsibilities; a failed renewal does not extend certificate validity.

In another terminal, verify authenticated access:

```sh
node coordination/dist/src/cli.js --token-file ./secrets/admin.token hosts
```

An empty list means the controller works and has no execution capacity yet.
For everyday machine access and automation, create a user account and a scoped
[personal API token](accounts-and-tokens.md). Keep the operator credential for
bootstrap, recovery and administration. Users see only their own machines; admins
can manage every user's machines.
For a Linux server with KVM/libvirt, copy `examples/host-libvirt.json` to
`host.json`. Keep only installed templates. Set the actual architecture,
absolute image and disk paths, libvirt network, immutable template revision and
a host capacity limit that leaves room for the operating system and hypervisor.
Install libvirt, `virsh`, `qemu-img`, EFI firmware and `genisoimage` or `mkisofs`
when using cloud-init. Give the runner account the required libvirt/disk access.
Then enroll a native runner on that same server:

```sh
node coordination/dist/src/cli.js host --config ./host.json --state ./state/host \
  --enrollment-token-file ./secrets/enrollment.token
```

For automatically prepared Linux guests, start from
`examples/templates/linux-server.json`, replace its SSH public key, and bind a
matching cloud-init image with a verified checksum. Template files and bindings
are described in [templates.md](templates.md). A generic OS installer is not
already a prepared, remotely accessible template.

Once `hosts` reports the runner online and `templates` lists the installed offer:

```sh
node coordination/dist/src/cli.js --token-file ./secrets/admin.token templates
node coordination/dist/src/cli.js --token-file ./secrets/admin.token create first-computer \
  --template linux-server --request-id 69bfc625-76c6-4642-86c7-5e4a6c84dd44
node coordination/dist/src/cli.js --token-file ./secrets/admin.token machines
```

Choose a new UUID for each computer; keep the same UUID and specification when
retrying that creation. Inspect the inventory before starting another request.
Run the controller and runner under your service manager for unattended use;
`deploy/systemd/canaverald.service` is a host-service example.

### Docker on the same server

The source-build Compose setup uses named volumes and needs no site-specific
registry or secret manager. Set `CANAVERAL_TLS_DIRECTORY` to an absolute directory with readable `server.crt`,
`server.key` and `ca.crt` before running Compose. The server SANs must cover
`orchestrator` and the native runner hostname (for example `localhost`).


```sh
docker compose --profile setup run --rm init
docker compose up -d orchestrator
docker compose run --rm --no-deps -e NODE_EXTRA_CA_CERTS=/run/tls/ca.crt orchestrator \
  --url https://orchestrator:8765 \
  --token-file /run/credentials/admin.token hosts
```

Run initialization once; it refuses to replace existing credentials. The API is
published only on loopback. A native Linux runner on this server can use that
loopback API after receiving the enrollment file through a protected local file:

```sh
umask 077
docker compose run --rm --no-deps --entrypoint cat orchestrator \
  /run/credentials/enrollment.token > ./enrollment.token
node coordination/dist/src/cli.js --url https://localhost:8765 host \
  --config ./host.json --state ./state/host \
  --ca-file "$CANAVERAL_TLS_DIRECTORY/ca.crt" \
  --enrollment-token-file ./enrollment.token
```

The controller container needs no hypervisor privileges. A native runner or the
separately configured libvirt worker provides VM execution. Docker Desktop on a
Mac does not provide the Apple backend. Add the optional dashboard with
`docker compose --profile dashboard up -d`; bootstrap its first administrator
using [dashboard.md](dashboard.md).

## Run a standalone host

Start `canaverald --standalone` to serve the host's inventory, module status
and local machines without controller enrollment. Use an existing host config
with installed templates and an absolute state path. Standalone operation is
fixture-verified. Native acceptance on Apple, Linux and Windows is pending.

```sh
canaverald local-api credential create --state "$PWD/state/host" \
  --owner build --name local-build --scope host:read --scope host:access \
  --scope host:write --output "$PWD/local-build.token"
canaverald --standalone --config ./host.json --state "$PWD/state/host"
```

Give each client only the scopes it needs. Keep the token file private and
send its contents in the `Authorization: Bearer` header. The credential
command writes the secret once and returns metadata with the credential ID.
Use that ID with `canaverald local-api credential revoke ID --state DIR` to
revoke it. Open sessions recheck revocation even when idle.
In-flight HTTP requests also recheck authorization every 100 ms. The timer
stops when the request ends or cancellation is signalled.

The default endpoint is `<state>/local-api/api.sock` with owner-only
permissions. Use a short state path to fit the operating system socket limit.
Every socket path ancestor must be trusted. The daemon creates and verifies
missing components one at a time with mode `0700` and accepts an inherited
setgid bit. In a sticky shared directory such as `/tmp`, put the socket under
an owned private subdirectory.
To change the listener or credential path, add a `localApi` section. Paths
are relative to state unless absolute. Pass the same `--config` to the
credential commands when using a custom `credentialStore`.
Each store belongs to one host identity. An existing unbound default store
is upgraded in place. Reissue credentials when moving from an unbound
custom store.

```json
{
  "localApi": {
    "listen": { "socket": "local-api/api.sock" },
    "credentialStore": "local-api/credentials.json"
  }
}
```

To opt into TCP, set `listen` to `{"host":"127.0.0.1","port":8877}` or use
`::1`. Windows requires this explicit loopback configuration and an
operator-private state directory and credential output location.

An enrolled host enables the local API by adding `localApi` to its
configuration. Public machine UUIDs are scoped to the credential owner.
New local machines get separate native UUIDs. Existing local machines keep
their public and native UUIDs. The host holds capacity until it can prove
cleanup. The local API routes start at `/v1/host` and `/v1/machines`. Read
`/v1/targets/machine:<id>/capabilities` to see which operations the installed
module exposes. Templates that require controller preparation are unavailable
for local creation.

When a runtime reports `starting` or `stopping`, the daemon observes native
state until it can confirm the transition. A proven stop permits a fresh
start while preserving the disk. Controller inference and image jobs and
local reservations use shared capacity exclusively. Artifact staging allows
up to 32 artifacts per owner and 128 per host. Sessions allow up to eight
per owner and 16 per host.

An interrupted image upload releases its hold once staging cleanup is durable.
Use `canaverald local-api reservation list --state DIR` to see image holds and
controller assignments absent from the last heartbeat. With the daemon stopped
and filesystem authority over the host state, use
`canaverald local-api reservation release ID --config FILE --state DIR`.
Pass an upload's `upload:UUID` from the list. Release requires an image library
free of partial files, locks, and artifacts without a manifest.
An unrelated capture's quarantine can remain when its manifest accounts for
its artifact.

Libvirt assignment release requires the original binding, absent domain and
storage, and a privileged direct `qemu:///system` connection. Set
`unfilteredDomainInventory: true` in the libvirt configuration only after
verifying that its domain inventory has no access filtering. Inconclusive
evidence leaves the reservation held.
The host advertises local libvirt deletion only with the same native
inventory authority. Stop the machine before deleting it. Local deletion
supports owned regular VM storage and refuses persistent TPM state or
unexpected entries.

To turn the API off, remove the `localApi` section and `--standalone`, then
restart with normal enrollment. Revoke any credentials that should expire
before the API is enabled again. Local machines retain their desired state
and capacity reservations. `canaverald --check` reports retained machines
when the API is disabled. Start without a controller only by explicitly
selecting `--standalone`.

## Kubernetes

For node-local execution through a DaemonSet, see [Kubernetes hosts](cluster-hosts.md).
The release artifact's `canaverald/` stage pins the daemon image digest recorded
in `release.json` under `images.canaverald`; unlike the controller stages it
creates its namespace and a cluster-scoped admission policy.

The controller needs one persistent volume, its operator/enrollment Secret, TLS Secret and
one replica with a Recreate strategy. It does not need Kubernetes API access. Use `deploy/kubernetes/orchestrator` for a direct installation,
or the release artifact's namespace-free `orchestrator/` Kustomization for your
own GitOps setup. Select the matching immutable image digest from `release.json`.
For published releases from 0.4.0, configure Cosign keyless verification before
consuming the deployment OCI artifact. The [release signature contract](../script/README.md#deployment-signature-contract)
specifies the exact GitHub issuer, workflow subject, stable polling example and
verification conditions. CI publishes artifacts without cluster access; operators
own reconciliation, credentials, backups and runtime acceptance.
The `dashboard/` stage is optional. Follow the concrete namespace, credential,
TLS and persistent-storage steps in [running.md](running.md#kubernetes).

The ordered setup creates the `canaveral` namespace, runs `init` once, creates
`canaveral-credentials`, then `canaveral-controller-tls`, then
`canaveral-controller-ca` in the controller namespace before applying workloads. Certificate SANs must
cover `orchestrator`, `orchestrator.canaveral`, `orchestrator.canaveral.svc` and any
external ingress name. Use your PKI or optional cert-manager. See the same guide
for private TLS ingress, optional NetworkPolicies and OpenShift limits. Existing clusters
may delete the now-unused `canaveral-guests` namespace after reconciling any leftover KubeVirt resources.

## Add other machines

A Mac uses the signed Apple runner; Windows uses native Hyper-V; another Linux
server uses libvirt. Each runner gets the central API URL, enrollment credential,
local configuration and private persistent state. It connects outbound; it does
not need an inbound Canaveral listener. Use private HTTPS when the API leaves
loopback. Network discovery and certificate issuance are supplied by your own
networking setup. See [native prerequisites](running.md#native-controller-and-hosts).

Advertise each physical capacity once. VM and embedded inference work can
share one Mac/Linux host identity and capacity ledger. Inference uses explicitly
installed pinned local models; it is optional and needs neither a VM backend nor
a separate inference service. See [inference.md](inference.md).

## Smoke-test a deployment

From a source checkout with the coordination SDK built, use the controller
origin and a private file containing a personal API token with `machines:read`,
`machines:write` and `machines:access`. An administrator's personal token works.
The `admin` scope is unnecessary.

The controller's operator credential is not intended for this command. It
creates an unowned, administrator-only machine. With `--keep-on-failure`, the
command leaves that machine for an administrator to remove.

```sh
npm run --silent smoke -- --url https://controller.example.com --token-file ./secrets/smoke.token --template my-template --json
```

Choose an offered template with owned deletion support (Android, iOS or an
Apple-hosted VM). The command creates one machine and checks readiness. It
captures two screenshots and sends Home on mobile devices, or reads a non-blank
desktop frame and taps Shift on a VM with guest access. Headless VMs get a
readiness check.
The command then confirms stop, owned removal and absence from the account's
machine list. Host reservation totals require administrator access.

Use `--ca-file` to add a private CA to Node's default trust, `--name` to change
the name prefix, and `--timeout-seconds` to change the 120-second workload
deadline. Disable HTTP and TLS diagnostics before running. Cleanup has
its own deadline of at least 30 seconds. `--keep-on-failure` retains a machine
when the workload check fails. Exit codes are 0 for success, 1 for workload or
preflight failure, 2 for invalid invocation, and 3 when cleanup is unproven.
A fixture pass exercises the API and runner workflow. Native acceptance requires
a run on the target deployment.

## Operate and recover

The current controller is a single SQLite writer, not an HA control plane.
Preserve its database, operator credential, administrator account and each host's
identity. Back up the database consistently and test restoration independently
of storage replication. Keep encryption keys separately if your storage uses
them. Updating an image is not permission to reseed or delete controller state.

Running and ready are different: required preparation must finish before the VM
is ready. Stops retain disks; deletion, snapshots, migration and automatic
reassignment after uncertain host loss are not implemented. Drain a host to
block new assignments. Inspect uncertain runner receipts and positively fence
old processes before repair; never erase receipts to make a job run again.

Portable tests validate the API, accounts, enrollment, placement and generated
backend configuration. They do not prove guest boots on your hardware. Keep
those installation-specific results separate from a successful source build.
