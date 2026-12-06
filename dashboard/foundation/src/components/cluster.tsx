import { ApiError, collectPages, composeJoinString, generateCredential } from "@canaveral/sdk";
import type { CanaveralClient, Schemas } from "@canaveral/sdk";
import { useContext, useEffect, useRef, useState } from "react";
import { OperatorAccess, resolveOperatorError } from "../lib/operator-access";
import type { FormEvent } from "react";
import { useLiveView } from "../lib/live";
import { DateTime, enumLabel } from "./presentation";
import { Connection, Details, Empty, Field, InputError, intent, Loading, Mutation, NotAvailable, resourceUnavailable, Section, value, ViewError } from "./shared";
import { Badge } from "./ui/badge";
import { Button } from "./ui/button";

const sections = { nodes: "Nodes", "node-defaults": "Node defaults", "control-set": "Control set",
  "join-tokens": "Join tokens", placement: "Placement explanation" } as const;
export type ClusterSection = keyof typeof sections;

export function isClusterSection(value: string): value is ClusterSection {
  return Object.hasOwn(sections, value);
}

export function ClusterNavigation({ section }: { section?: ClusterSection }) {
  return <nav aria-label="Cluster" className="flex flex-wrap gap-x-4 gap-y-2">
    {Object.entries(sections).map(([id, label]) => <a key={id} href={`/installation/${id}`}
      aria-current={section === id ? "page" : undefined} className="underline underline-offset-4 aria-[current=page]:font-semibold">{label}</a>)}
  </nav>;
}

type ReadProps = { client: CanaveralClient; checkAccount(): void; signedOut(): void };
type Budgets = Schemas["NodeBudgets"];
type Amounts = Schemas["ResourceAmounts"];
type Roles = Schemas["NodeRoles"];
const dimensionLabels = {
  cpuMillicores: "CPU (millicores)", memoryBytes: "Memory (bytes)", diskBytes: "Disk (bytes)", gpuMemoryBytes: "GPU memory (bytes)",
} as const satisfies Record<keyof Amounts, string>;
const dimensions = Object.keys(dimensionLabels) as (keyof Amounts)[];
const roles: readonly Schemas["HostRoleV1"][] = ["vm", "container", "mobile-device", "browser", "model",
  "volume", "bucket", "database", "share", "ingress", "relay"];
const hostLabel = (role: string) => role.replaceAll("-", " ");
const stateLabel = (state: string) => enumLabel(state.replaceAll("_", " "));
const capability = (enabled?: boolean) => enabled == null ? "Unreported" : enabled ? "Available" : "Unavailable";

const bucketLabels = { permanent: "Permanent", ephemeral: "Ephemeral", headroom: "Headroom", failoverReserve: "Failover reserve" } as const;
const buckets = ["permanent", "ephemeral", "headroom"] as const;

function AmountFields({ group, amounts, label }: { group: string; amounts?: Amounts; label: string }) {
  return <fieldset className="grid gap-2 sm:grid-cols-2">
    <legend className="mb-2 font-medium">{label}</legend>
    {dimensions.map(key => <Field key={key} label={`${label} ${dimensionLabels[key]}`}
      name={`${group}.${key}`} type="number" min={0} max={Number.MAX_SAFE_INTEGER} step={1} required defaultValue={amounts?.[key] ?? 0} />)}
  </fieldset>;
}

function readAmounts(form: FormData, group: string): Amounts {
  const values = dimensions.map(key => {
    const raw = value(form, `${group}.${key}`);
    const amount = Number(raw);
    if (!raw || !Number.isSafeInteger(amount) || amount < 0) throw new InputError("Enter a whole resource amount of zero or more.");
    return [key, amount];
  });
  return Object.fromEntries(values) as Amounts;
}

function ConfigurationFields({ roles: current, budgets }: { roles: Roles; budgets: Budgets }) {
  return <>
    <fieldset className="grid gap-2">
      <legend className="mb-2 font-medium">Roles</legend>
      <label className="flex items-center gap-2"><input name="control" type="checkbox" defaultChecked={current.control} /> Control</label>
      <div className="grid grid-cols-2 gap-2">
        {roles.map(role => <label key={role} className="flex items-center gap-2">
          <input name="host" type="checkbox" value={role} defaultChecked={current.host.includes(role)} /> {stateLabel(hostLabel(role))}
        </label>)}
      </div>
    </fieldset>
    {buckets.map(bucket => <AmountFields key={bucket} group={bucket} label={bucketLabels[bucket]} amounts={budgets[bucket]} />)}
  </>;
}

function readConfiguration(form: FormData, current: Budgets, hasUnknownFields?: true) {
  if (hasUnknownFields) throw new InputError("This configuration includes fields from a newer daemon. Update the dashboard before saving changes.");
  return {
    roles: { control: form.has("control"), host: roles.filter(role => form.getAll("host").includes(role)) },
    budgets: { ...current, permanent: readAmounts(form, "permanent"), ephemeral: readAmounts(form, "ephemeral"), headroom: readAmounts(form, "headroom") },
  };
}

function nodeConfigurationPatch(form: FormData, node: Schemas["Node"], hasUnknownFields?: true): Schemas["NodePatch"] {
  const { roles: currentRoles, budgets: currentBudgets } = node.cluster;
  const { roles, budgets } = readConfiguration(form, currentBudgets, hasUnknownFields);
  const patch: Schemas["NodePatch"] = {};
  if (roles.control !== currentRoles.control || roles.host.length !== currentRoles.host.length
      || roles.host.some(role => !currentRoles.host.includes(role))) patch.roles = roles;
  // The daemon replaces any supplied roles or budgets object under If-Match.
  if ((["permanent", "ephemeral", "headroom"] as const).some(bucket =>
    dimensions.some(key => budgets[bucket][key] !== currentBudgets[bucket][key]))) patch.budgets = budgets;
  if (!patch.roles && !patch.budgets) throw new InputError("Change a role or budget before saving.");
  return patch;
}

function RoleSummary({ value }: { value: Roles }) {
  const labels = [...(value.control ? ["Control"] : []), ...value.host.map(hostLabel)];
  return labels.length ? labels.join(", ") : "None";
}

function BudgetSummary({ budgets, compact = false }: { budgets: Budgets; compact?: boolean }) {
  const shown = compact ? buckets.slice(0, 2) : [...buckets, "failoverReserve" as const];
  return <div className="grid gap-3 sm:grid-cols-2">
    {shown.map(bucket => {
      const amounts = budgets[bucket];
      return <div key={bucket} className="rounded-sm border p-3">
        <h3 className="mb-2 font-medium">{bucketLabels[bucket]}</h3>
        {amounts ? <Details entries={dimensions.map(key => [dimensionLabels[key], amounts[key].toLocaleString()])} /> : "None configured"}
      </div>;
    })}
  </div>;
}

function NodeSummary({ node, showLedger }: { node: Schemas["Node"]; showLedger: boolean }) {
  const ledger: [string, number][] = showLedger ? [["Ledger revision", node.cluster.ledgerRevision]] : [];
  return <Details entries={[
    ["State", <Badge>{stateLabel(node.cluster.state)}</Badge>],
    ["Roles", <RoleSummary value={node.cluster.roles} />],
    ["Architecture", node.inventory.architecture],
    ["Incarnation", node.cluster.incarnation],
    ["Last inventory", <DateTime seconds={node.inventory.reportedAt} />],
    ...ledger,
    ["Fenced", node.cluster.placement.fenced ? "Yes" : "No"],
    ["Draining", node.cluster.placement.draining ? "Yes" : "No"],
    ["Over committed", node.cluster.overCommitted ? "Yes" : "No"],
  ]} />;
}

function Nodes({ client, nodeId, checkAccount, signedOut }: ReadProps & { nodeId?: string }) {
  const view = useLiveView(client, { scope: "installation" }, async signal => {
    if (!nodeId) {
      const { items, watchCursor } = await collectPages(cursor => client.listNodes({ cursor, signal }));
      return { data: { items, hasUnknownFields: undefined }, cursor: watchCursor };
    }
    const listed = await client.listNodes({ limit: 1, signal });
    const node = await client.getNode({ nodeId, signal });
    return { data: { items: [node.data], hasUnknownFields: node.hasUnknownFields }, cursor: listed.data.watchCursor };
  }, checkAccount, signedOut);
  const title = nodeId ? view.data?.items[0]?.name ?? "Node details" : "Nodes";
  if (nodeId && resourceUnavailable(view.error)) return <NotAvailable kind="Node" href="/installation/nodes" backLabel="Back to nodes" />;
  return <>
    <div className="flex flex-wrap items-center justify-between gap-3">
      <h2 className="text-xl font-semibold">{title}</h2><Connection state={view.connection} />
    </div>
    {view.error ? <ViewError error={view.error} reload={view.reload} /> : !view.data && <Loading />}
    {view.data?.items.length === 0 && <Empty>No nodes have reported inventory yet.</Empty>}
    {view.data?.items.map(node => <section key={node.id} className="grid gap-3 rounded-sm border p-4">
      {!nodeId && <h3 className="font-semibold"><a className="underline underline-offset-4" href={`/installation/nodes/${node.id}`}>{node.name}</a></h3>}
      <NodeSummary node={node} showLedger={!nodeId} />
      {nodeId && <>
        <Section title="Inventory">
          <Details entries={[["Node ID", <code>{node.id}</code>], ["Platform", node.inventory.osName ?? node.inventory.platform],
            ["OS version", node.inventory.osVersion ?? "Unreported"], ["Logical CPUs", node.inventory.logicalCpus],
            ["Memory (bytes)", node.inventory.memoryBytes], ["Disk (bytes)", node.inventory.disk?.totalBytes ?? "Unreported"],
            ["Free disk (bytes)", node.inventory.disk?.availableBytes ?? "Unreported"],
            ["GPU memory (bytes)", node.inventory.gpuMemoryBytes ?? "Unreported"],
            ["KVM", capability(node.inventory.virtualisation?.kvm)],
            ["Apple Virtualization", capability(node.inventory.virtualisation?.appleVirtualization)],
            ["Nested virtualisation", capability(node.inventory.virtualisation?.nested)],
            ["Healthy", node.inventory.health ? (node.inventory.health.healthy ? "Yes" : "No") : "Unreported"],
            ["Last health report", node.inventory.health ? <DateTime seconds={node.inventory.health.reportedAt} /> : "Unreported"]]} />
        </Section>
        <div className="flex flex-wrap gap-2">
          <Mutation title="Edit node configuration" submitLabel="Save configuration" rowAction pinOnOpen changed={view.reload}
            available={node.cluster.state !== "removed" && !view.error}
            description="Set which roles the node offers and how much capacity each budget can use."
            prepare={(form, signal) => {
              const request = { ...intent(), signal, nodeId: node.id, version: node.version,
                body: nodeConfigurationPatch(form, node, view.data?.hasUnknownFields) };
              return { submit: () => client.editNode(request) };
            }}>
            <ConfigurationFields roles={node.cluster.roles} budgets={node.cluster.budgets} />
          </Mutation>
          <Mutation title="Remove node" subject={node.name || node.id} danger changed={view.reload} pinOnOpen focusMainOnSuccess
            available={node.cluster.state !== "removed" && !view.error}
            description="Clear all reservations first. The node will stop being eligible for placement. Removal itself does not stop or migrate work."
            prepare={(_, signal) => {
              const request = { ...intent(), signal, nodeId: node.id, version: node.version };
              return { submit: () => client.removeNode(request) };
            }} />
        </div>
        <NodeCapacity client={client} checkAccount={checkAccount} signedOut={signedOut} node={node} />
      </>}
      {!nodeId && <Section title="Configured budgets"><BudgetSummary budgets={node.cluster.budgets} compact /></Section>}
    </section>)}
  </>;
}

function useClusterRead<T>(read: (signal: AbortSignal) => Promise<T>, { signedOut }: ReadProps,
  { refreshKey, hiddenSingleton = false }: { refreshKey?: string; hiddenSingleton?: boolean } = {}) {
  const operator = useContext(OperatorAccess);
  const latest = useRef(read);
  latest.current = read;
  const [revision, setRevision] = useState(0);
  const [result, setResult] = useState<{ data: T } | { error: unknown }>();
  const [refreshing, setRefreshing] = useState(true);
  useEffect(() => {
    const abort = new AbortController();
    const signal = operator ? AbortSignal.any([abort.signal, operator.signal]) : abort.signal;
    setRefreshing(true);
    void latest.current(signal).then(data => {
      if (!signal.aborted) setResult({ data });
    }, async error => {
      if (signal.aborted) return;
      await resolveOperatorError(operator, error, hiddenSingleton);
      if (signal.aborted) return;
      if (error instanceof ApiError && error.status === 401) signedOut();
      setResult({ error });
    }).finally(() => {
      if (!signal.aborted) setRefreshing(false);
    });
    return () => abort.abort();
  }, [revision, signedOut, refreshKey, operator, hiddenSingleton]);
  return { result, refreshing, reload: () => setRevision(previous => previous + 1) };
}

function NodeCapacity({ node, ...props }: ReadProps & { node: Schemas["Node"] }) {
  const { result, refreshing, reload } = useClusterRead(async signal =>
    (await props.client.getNodeUsage({ nodeId: node.id, signal })).data,
  props, { refreshKey: `${node.version}/${node.cluster.ledgerRevision}` });
  const columns = { configured: "Configured", reserved: "Reserved", free: "Free" } as const;
  const usage = result && "data" in result ? result.data : undefined;
  return <Section title="Capacity usage">
    {refreshing && <Loading />}
    {result && "error" in result && <ViewError error={result.error} reload={reload} />}
    {usage && <>
      <p className="text-muted-foreground">Ledger revision <span className="tabular-nums">{usage.ledgerRevision}</span>. Reserved capacity shows the charges for placements.</p>
      {(["permanent", "ephemeral"] as const).map(bucket => (
        <table key={bucket} className="w-full table-fixed rounded-sm text-left">
          <caption className="pb-2 text-left font-medium">{bucketLabels[bucket]}</caption>
          <thead className="text-xs text-muted-foreground">
            <tr className="border-b">
              <th scope="col" className="w-[36%] py-2 pr-1 font-medium">Resource</th>
              {Object.values(columns).map(label => <th scope="col" key={label} className="py-2 pr-1 font-medium">{label}</th>)}
            </tr>
          </thead>
          <tbody>{dimensions.map(key => <tr key={key} className="border-b">
            <th scope="row" className="py-2 pr-1 font-normal">{dimensionLabels[key]}</th>
            {(Object.keys(columns) as (keyof typeof columns)[]).map(column =>
              <td key={column} className="break-all py-2 pr-1 tabular-nums">{usage[bucket][column][key].toLocaleString()}</td>)}
          </tr>)}</tbody>
        </table>
      ))}
      <div className="rounded-sm border p-3">
        <h3 className="mb-2 font-medium">Configured headroom</h3>
        <Details entries={dimensions.map(key => [dimensionLabels[key], usage.headroom[key].toLocaleString()])} />
      </div>
    </>}
  </Section>;
}

function NodeDefaults(props: ReadProps) {
  const { client } = props;
  const { result, reload, refreshing } = useClusterRead(signal => client.getNodeDefaults({ signal }), props, { hiddenSingleton: true });
  if (!result) return <Loading />;
  if ("error" in result) return <ViewError error={result.error} reload={reload} />;
  const { data: defaults, hasUnknownFields } = result.data;
  return <Section title="Node defaults" action={<Mutation title="Edit node defaults" submitLabel="Save defaults" rowAction pinOnOpen changed={reload}
    description="Apply these roles and budgets to future enrolments. Existing nodes keep their configuration."
    prepare={(form, signal) => {
      const request = { ...intent(), signal, version: defaults.version, body: readConfiguration(form, defaults.budgets, hasUnknownFields) };
      return { submit: () => client.setNodeDefaults(request) };
    }}>
    <ConfigurationFields roles={defaults.roles} budgets={defaults.budgets} />
  </Mutation>}>
    {refreshing && <Loading />}
    <Details entries={[["Roles", <RoleSummary value={defaults.roles} />], ["Version", defaults.version]]} />
    <BudgetSummary budgets={defaults.budgets} />
  </Section>;
}

function NodeIds({ ids }: { ids: readonly string[] }) {
  return <ul>{ids.map(id => <li key={id}><code>{id}</code></li>)}</ul>;
}

function ControlPosition({ position }: { position: Schemas["ControlLogPosition"] }) {
  return <Details entries={[["Term", position.term], ["Index", position.index], ["Leader", <code>{position.leader}</code>]]} />;
}

function ControlConfirmation({ confirmation }: { confirmation: Schemas["ControlSetConfirmation"] }) {
  return <div className="grid gap-3">
    <p>Epoch {confirmation.epoch}</p>
    <ControlPosition position={confirmation} />
    {confirmation.voterSets.map((voters, index) => <div key={index}>
      <p className="font-medium">{confirmation.voterSets.length === 1 ? "Voters" : `Voter set ${index + 1}`}</p>
      <NodeIds ids={voters} />
    </div>)}
  </div>;
}

function ControlSet(props: ReadProps) {
  const { result, refreshing, reload } = useClusterRead(async signal => (await props.client.getControlSet({ signal })).data, props, { hiddenSingleton: true });
  const report = result && "data" in result ? result.data : undefined;
  const pending = report?.pending;
  return <Section title="Control set" action={<Button variant="outline" disabled={refreshing} onClick={reload}>Refresh control set</Button>}>
    {refreshing ? <Loading /> : result && "error" in result ? <ViewError error={result.error} /> : report && <>
      <Section title="Current voter set"><ControlConfirmation confirmation={report.current} /></Section>
      <Section title="Awaiting confirmation">
        {report.awaitingConfirmation.length ? <ul className="divide-y border-y">{report.awaitingConfirmation.map(member =>
          <li key={member.nodeId} className="grid gap-2 py-3">
            <code>{member.nodeId}</code>
            {member.lastConfirmed ? <details>
              <summary className="cursor-pointer underline">Last confirmed voter set</summary>
              <ControlConfirmation confirmation={member.lastConfirmed} />
            </details> : <p className="text-muted-foreground">No confirmation recorded.</p>}
          </li>)}</ul> : <Empty>No enrolled hosts are awaiting confirmation.</Empty>}
      </Section>
      <Section title="Pending membership change">
        {pending ? <>
          <Details entries={[["Change", stateLabel(pending.kind)], ["Operation ID", <code>{pending.operationId}</code>]]} />
          {pending.nodes.length > 0 && <NodeIds ids={pending.nodes} />}
          <Section title="Intent position"><ControlPosition position={pending.intentPosition} /></Section>
          <Section title="Expected revision"><ControlPosition position={pending.expectedRevision} /></Section>
          {pending.jointRevision && <Section title="Joint revision"><ControlPosition position={pending.jointRevision} /></Section>}
        </> : <p className="text-muted-foreground">No pending membership change.</p>}
      </Section>
    </>}
  </Section>;
}

function JoinTokens(props: ReadProps) {
  const { client } = props;
  const operator = useContext(OperatorAccess);
  const { result, reload, refreshing } = useClusterRead(async signal =>
    (await collectPages(cursor => client.listJoinTokens({ cursor, signal }))).items, props, { hiddenSingleton: true });
  if (!result) return <Loading />;
  if ("error" in result) return <ViewError error={result.error} reload={reload} />;
  return <Section title="Join tokens" action={<div className="flex flex-wrap gap-2">
    <Button variant="outline" onClick={reload}>Refresh join tokens</Button>
    <Mutation title="Create join token" description="Give the node a time-limited credential for enrolment."
      changed={reload} prepare={async (form, signal) => {
        const name = value(form, "name");
        const minutes = Number(value(form, "lifetime"));
        if (!Number.isInteger(minutes) || minutes < 1 || minutes > 1440) {
          throw new InputError("Enter a lifetime from 1 to 1440 minutes.");
        }
        const { data: material } = await client.getJoinMaterial({ signal }).catch(async error => {
          if (!signal.aborted) await resolveOperatorError(operator, error, true);
          throw error;
        });
        signal.throwIfAborted();
        if (!material.endpoints.length || !material.authorities.length) {
          throw new InputError("Configure advertised enrolment addresses and public control authorities before creating a join token.");
        }
        const token = generateCredential("join");
        const secret = composeJoinString(material, token);
        const request = { ...intent(), signal, body: { token, name: name || null, ttlSeconds: minutes * 60 } };
        return {
          submit: () => client.createJoinToken(request),
          credential: {
            secret, label: "join string",
            context: <>Join string for {name || "the new node"}.</>,
            nextStep: <>Save it in an owner-only file on the new node and run <code>canaverald join --offer-file PATH --state-dir PATH</code>.</>,
          },
        };
      }}>
      <Field label="Name (optional)" name="name" maxLength={128} />
      <Field label="Lifetime (minutes)" name="lifetime" type="number" defaultValue={15} min={1} max={1440} step={1} required />
    </Mutation>
  </div>}>
    {refreshing && <Loading />}
    {result.data.length === 0 ? <Empty>No join tokens have been issued.</Empty> :
      <ul className="divide-y border-y">{result.data.map(token => <li key={token.id} className="grid gap-3 py-3">
        <h3 className="font-medium">{token.name ?? "Unnamed join token"}</h3>
        <Details entries={[["Token ID", <code>{token.id}</code>], ["State", <Badge>{stateLabel(token.state)}</Badge>],
          ["Roles", token.roles ? <RoleSummary value={token.roles} /> : "Node defaults"],
          ["Created", <DateTime seconds={token.createdAt} />], ["Expires", <DateTime seconds={token.expiresAt} />],
          ["Used by", token.usedBy ? <code>{token.usedBy}</code> : "Not used"]]} />
        <Mutation title="Revoke join token" subject={token.name ?? token.id} rowAction danger changed={reload} pinOnOpen focusMainOnSuccess
          available={token.state === "available" || token.state === "used"}
          description="Prevent this token from enrolling another node or replaying an enrolment. Existing nodes remain enrolled."
          prepare={(_, signal) => {
            const request = { ...intent(), signal, joinTokenId: token.id, version: token.version };
            return { submit: () => client.revokeJoinToken(request) };
          }} />
      </li>)}</ul>}
  </Section>;
}

function Placement({ client, signedOut }: ReadProps) {
  const operator = useContext(OperatorAccess);
  const [result, setResult] = useState<{ data: Schemas["PlacementExplanation"] } | { error: unknown }>();
  const [busy, setBusy] = useState(false);
  const inFlight = useRef<AbortController | undefined>(undefined);
  useEffect(() => () => inFlight.current?.abort(), []);
  async function submit(event: FormEvent<HTMLFormElement>) {
    event.preventDefault();
    if (inFlight.current) return;
    const form = new FormData(event.currentTarget);
    const abort = new AbortController();
    const signal = operator ? AbortSignal.any([abort.signal, operator.signal]) : abort.signal;
    inFlight.current = abort;
    setBusy(true);
    setResult(undefined);
    try {
      const amounts = readAmounts(form, "request");
      if (!dimensions.some(key => amounts[key] > 0)) throw new InputError("Request a positive amount of at least one resource.");
      const { data } = await client.explainPlacement({
        ...amounts, architecture: value(form, "architecture"),
        bucket: value(form, "bucket") as "permanent" | "ephemeral",
        role: value(form, "role") as Schemas["HostRoleV1"], signal,
      });
      if (!signal.aborted) setResult({ data });
    } catch (error) {
      if (signal.aborted) return;
      await resolveOperatorError(operator, error);
      if (signal.aborted) return;
      if (error instanceof ApiError && error.status === 401) signedOut();
      setResult({ error });
    } finally {
      inFlight.current = undefined;
      if (!signal.aborted) setBusy(false);
    }
  }
  return <Section title="Placement explanation">
    <form className="grid gap-3 rounded-sm border p-4" onSubmit={submit}>
      <p className="text-muted-foreground">Preview a request without reserving any capacity.</p>
      <Field label="Architecture" name="architecture" pattern={/[A-Za-z0-9_\-]+/.source} maxLength={64} required />
      <label className="grid gap-1.5 font-medium">Host role
        <select name="role" className="h-8 rounded-md border border-input bg-card px-2.5 text-ui">
          {roles.map(role => <option value={role} key={role}>{stateLabel(hostLabel(role))}</option>)}
        </select>
      </label>
      <label className="grid gap-1.5 font-medium">Budget
        <select name="bucket" className="h-8 rounded-md border border-input bg-card px-2.5 text-ui">
          <option value="permanent">Permanent</option><option value="ephemeral">Ephemeral</option>
        </select>
      </label>
      <AmountFields group="request" label="Requested" amounts={{ cpuMillicores: 1, memoryBytes: 0, diskBytes: 0, gpuMemoryBytes: 0 }} />
      <Button className="w-fit" disabled={busy} type="submit">Explain placement</Button>
    </form>
    {busy && <Loading />}
    {result && "error" in result && <ViewError error={result.error} />}
    {result && "data" in result && <>
      <p role="status">{result.data.decision.kind === "place" ? "A node can accept this request." : stateLabel(result.data.decision.reason)}</p>
      {result.data.nodes.length ? <ul className="divide-y border-y">{result.data.nodes.map(({ node, decision }) => <li key={node.nodeId} className="py-2">
        <Details entries={[["Node ID", <code>{node.nodeId}</code>], ["Incarnation", node.incarnation],
          ["Decision", decision.kind === "place" ? "Eligible" : stateLabel(decision.reason)]]} />
      </li>)}</ul> : <Empty>No candidate nodes.</Empty>}
    </>}
  </Section>;
}

export function ClusterView({ section, nodeId, ...props }: ReadProps & { section: ClusterSection; nodeId?: string }) {
  return <>
    <ClusterNavigation section={section} />
    {section === "nodes" && <Nodes nodeId={nodeId} {...props} />}
    {section === "node-defaults" && <NodeDefaults {...props} />}
    {section === "control-set" && <ControlSet {...props} />}
    {section === "join-tokens" && <JoinTokens {...props} />}
    {section === "placement" && <Placement {...props} />}
  </>;
}
