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
