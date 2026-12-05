import { collectPages, generateCredential } from "@canaveral/sdk";
import type { CanaveralClient, Schemas } from "@canaveral/sdk";
import { useEffect, useState } from "react";
import { useLiveView } from "../lib/live";
import { Badge } from "./ui/badge";
import { Diagnostics } from "./diagnostics";
import { Connection, date, Details, Empty, Field, intent, invitationExpiry, Loading, Mutation, Section, value, ViewError } from "./shared";

function bytes(value: number) {
  const format = new Intl.NumberFormat(undefined, { maximumFractionDigits: 1 });
  if (value >= 1024 ** 3) return `${format.format(value / 1024 ** 3)} GiB`;
  if (value >= 1024 ** 2) return `${format.format(value / 1024 ** 2)} MiB`;
  return `${format.format(value)} B`;
}

// The daemon normally reports inventory every 15 seconds. Allow four intervals.
const maxReportAge = 60;
type NodeHealth = "Unreported" | "Stale" | "Healthy" | "Unhealthy";

function nodeHealth(node: Schemas["Node"], now: number): NodeHealth {
  const health = node.inventory.health;
  if (!health) return "Unreported";
  if (now - Math.min(node.inventory.reportedAt, health.reportedAt) > maxReportAge) return "Stale";
  return health.healthy ? "Healthy" : "Unhealthy";
}

function Inventory({ node, health }: { node: Schemas["Node"]; health: NodeHealth }) {
  const inv = node.inventory;
  const virt = inv.virtualisation;
  const flag = (value: boolean | undefined) => value === undefined ? "Unreported" : value ? "Available" : "Unavailable";
  return <li className="grid gap-3 p-4">
    <div className="flex flex-wrap items-center gap-2">
      <h3 className="font-semibold">{node.name}</h3>
      <Badge variant={health === "Healthy" ? "success" : health === "Unhealthy" ? "destructive" : "secondary"}>
        {health === "Stale" ? "Health report stale" : health === "Unreported" ? "Health unreported" : health}
      </Badge>
    </div>
    <Details entries={[
      ["Node ID", <code>{node.id}</code>], ["CPU", `${inv.logicalCpus} logical · ${inv.architecture}`],
      ["Memory", bytes(inv.memoryBytes)],
      ["State disk", inv.disk ? `${bytes(inv.disk.availableBytes)} free of ${bytes(inv.disk.totalBytes)}` : "Unreported"],
      ["OS", [inv.osName ?? inv.platform, inv.osVersion].filter(Boolean).join(" ")],
      ["KVM", flag(virt?.kvm)], ["Apple Virtualization", flag(virt?.appleVirtualization)], ["Nested virtualisation", flag(virt?.nested)],
      ["Last report", date(inv.reportedAt)], ["Last health report", inv.health ? date(inv.health.reportedAt) : "Unreported"],
    ]} />
  </li>;
}

export function Installation({ client, checkAccount, signedOut }: { client: CanaveralClient; checkAccount(): void; signedOut(): void }) {
  const view = useLiveView(client, { scope: "installation" }, async signal => {
    const nodes = await collectPages(cursor => client.listNodes({ cursor, signal }));
    const [installation, organisations] = await Promise.all([
      client.getInstallation({ signal }),
      collectPages(cursor => client.listOrganisations({ cursor, signal })),
    ]);
    return { cursor: nodes.watchCursor ?? organisations.watchCursor, data: {
      installation: installation.data, nodes: nodes.items, organisations: organisations.items,
    } };
  }, checkAccount, signedOut);
  const [now, setNow] = useState(() => Date.now() / 1000);
  useEffect(() => {
    const timer = setInterval(() => setNow(Date.now() / 1000), 15_000);
    return () => clearInterval(timer);
  }, []);
  const nodes = view.data?.nodes.map(node => ({ node, health: nodeHealth(node, now) })) ?? [];
  const healthSummary = (["Healthy", "Unhealthy", "Stale", "Unreported"] as const)
    .map(state => `${nodes.filter(item => item.health === state).length} ${state.toLowerCase()}`)
    .join(" · ");
  const changed = () => { view.reload(); checkAccount(); };

  return <>
    <div className="flex items-center justify-between gap-3">
      <h2 className="text-xl font-semibold">{view.data?.installation.name ?? "Installation status"}</h2>
      <Connection state={view.connection} />
    </div>
    {!!view.error && <ViewError error={view.error} reload={view.reload} />}
    {!view.error && !view.data && <Loading />}
    {view.data && <>
      <div className="rounded-sm border p-4">
        <Details entries={[
          ["Installation ID", <code>{view.data.installation.id}</code>], ["Created", date(view.data.installation.createdAt)],
          ["Node health", healthSummary],
        ]} />
      </div>
      <Diagnostics client={client} />
      <Section title="Nodes">
        {nodes.length ? <ul className="divide-y rounded-sm border">{nodes.map(({ node, health }) => <Inventory key={node.id} node={node} health={health} />)}</ul> :
          <Empty>No nodes have reported inventory.</Empty>}
      </Section>
      <Section title="Organisations" action={<Mutation title="Create organisation" primary changed={changed}
        description="Create an organisation and choose its first owner." prepare={form => {
          const setup = form.get("firstOwner") === "on" ? undefined : {
            id: crypto.randomUUID(), token: generateCredential("setup"), expiresAt: invitationExpiry(),
          };
          const request = { ...intent(), organisationId: crypto.randomUUID(), body: {
            name: value(form, "name"), firstOwnerId: crypto.randomUUID(), setup,
          } };
          return {
            submit: () => client.createOrganisation(request),
            credential: setup ? { secret: setup.token, label: "first-owner invitation" } : undefined,
          };
        }}>
        <Field label="Organisation name" name="name" maxLength={128} required />
        <label className="flex items-center gap-2"><input name="firstOwner" type="checkbox" defaultChecked /> Make me the first owner</label>
      </Mutation>}>
        {view.data.organisations.length ? <ul className="divide-y border-y">{view.data.organisations.map(org => {
          const state: Schemas["OrganisationState"] = org.state === "active" ? "disabled" : "active";
          const title = state === "disabled" ? "Disable organisation" : "Re-enable organisation";
          return <li key={org.id} className="grid gap-3 py-3">
            <div className="flex flex-wrap items-center justify-between gap-2">
              <h3 className="font-semibold">{org.name}</h3>
              <Mutation title={title} trigger={`${state === "disabled" ? "Disable" : "Re-enable"} ${org.name}`}
                description={state === "disabled" ? `Disabling ${org.name} blocks tenant access.` : `Restore tenant access to ${org.name}.`}
                rowAction danger={state === "disabled"} changed={changed} prepare={() => {
                  const request = { ...intent(), organisationId: org.id, body: { state }, version: org.version };
                  return async () => { await client.editOrganisation(request); };
                }} />
            </div>
            <Details entries={[
              ["ID", <code>{org.id}</code>],
              ["State", <Badge variant={org.state === "active" ? "success" : "secondary"}>{org.state}</Badge>],
              ["Created", date(org.createdAt)], ["Members", org.memberCount], ["Projects", org.projectCount],
            ]} />
          </li>;
        })}</ul> : <Empty>No organisations have been created.</Empty>}
      </Section>
    </>}
  </>;
}
