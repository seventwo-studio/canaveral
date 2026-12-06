import { ApiError, collectPages, generateCredential } from "@canaveral/sdk";
import type { CanaveralClient, Schemas } from "@canaveral/sdk";
import { useEffect, useId, useState } from "react";
import { useLiveView } from "../lib/live";
import { DateTime, bytes, enumLabel } from "./presentation";
import { Badge } from "./ui/badge";
import { invitationCredential } from "./credential";
import { Diagnostics } from "./diagnostics";
import { Connection, Details, Empty, Field, intent, invitationExpiry, Loading, Mutation, InputError, Section, value, ViewError } from "./shared";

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
      ["Last report", <DateTime seconds={inv.reportedAt} />], ["Last health report", inv.health ? <DateTime seconds={inv.health.reportedAt} /> : "Unreported"],
    ]} />
  </li>;
}

type FirstOwner = { memberId: string; expiresAt: number };

export function Installation({ client, accountId, checkAccount, signedOut }: {
  client: CanaveralClient; accountId: string; checkAccount(): void; signedOut(): void;
}) {
  const ownerHelp = useId();
  const storageKey = "canaveral:first-owner-invitations:" + accountId;
  const [firstOwners, setFirstOwners] = useState<Record<string, FirstOwner>>(() => {
    try {
      return JSON.parse(sessionStorage.getItem(storageKey) ?? "{}") ?? {};
    } catch { return {}; }
  });
  function track(organisationId: string, invitation?: FirstOwner) {
    setFirstOwners(current => {
      const updated = { ...current };
      if (invitation) updated[organisationId] = invitation;
      else delete updated[organisationId];
      try { sessionStorage.setItem(storageKey, JSON.stringify(updated)); } catch {}
      return updated;
    });
  }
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
          ["Installation ID", <code>{view.data.installation.id}</code>], ["Created", <DateTime seconds={view.data.installation.createdAt} />],
          ["Node health", healthSummary],
        ]} />
      </div>
      <Diagnostics client={client} />
      <Section title="Nodes">
        {nodes.length ? <ul className="divide-y rounded-sm border">{nodes.map(({ node, health }) => <Inventory key={node.id} node={node} health={health} />)}</ul> :
          <Empty>Waiting for inventory. Check that the host role is running.</Empty>}
      </Section>
      <Section title="Organisations" action={<Mutation title="Create organisation" primary changed={changed}
        description="Create an organisation for your team." prepare={form => {
          const setup = form.get("firstOwner") === "on" ? undefined : {
            id: crypto.randomUUID(), token: generateCredential("setup"), expiresAt: invitationExpiry(),
          };
          const request = { ...intent(), organisationId: crypto.randomUUID(), body: {
            name: value(form, "name"), firstOwnerId: crypto.randomUUID(), setup,
          } };
          return {
            submit: () => client.createOrganisation(request),
            credential: setup ? invitationCredential(setup.token, request.body.name, "first owner", setup.expiresAt) : undefined,
            onSuccess: setup ? () => track(request.organisationId, { memberId: request.body.firstOwnerId, expiresAt: setup.expiresAt }) : undefined,
          };
        }}>
        <Field label="Organisation name" name="name" maxLength={128} required />
        <div className="grid gap-1">
          <label className="flex items-center gap-2"><input name="firstOwner" type="checkbox" aria-describedby={ownerHelp} defaultChecked /> Make me the first owner</label>
          <p id={ownerHelp} className="text-muted-foreground">Select this to become the owner now. Clear it to create an invitation for someone else.</p>
        </div>
      </Mutation>}>
        {view.data.organisations.length ? <ul className="divide-y border-y">{view.data.organisations.map(org => {
          const state: Schemas["OrganisationState"] = org.state === "active" ? "disabled" : "active";
          const title = state === "disabled" ? "Disable organisation" : "Re-enable organisation";
          const firstOwner = firstOwners[org.id];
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
              ["State", <Badge variant={org.state === "active" ? "success" : "secondary"}>{enumLabel(org.state)}</Badge>],
              ["Created", <DateTime seconds={org.createdAt} />], ["Members", org.memberCount], ["Projects", org.projectCount],
            ]} />
            {firstOwner && <div className="flex flex-wrap items-center gap-2 text-muted-foreground">
              <p>First-owner invitation issued here. {firstOwner.expiresAt <= now ? "Expired " : "Valid until "}<DateTime seconds={firstOwner.expiresAt} />.</p>
              <Mutation title="Replace first-owner invitation" rowAction changed={changed}
                description="Issue a new invitation if the first owner has not redeemed the original."
                prepare={() => {
                  const token = generateCredential("setup");
                  const expiresAt = invitationExpiry();
                  const request = { ...intent(), organisationId: org.id, setupId: crypto.randomUUID(),
                    body: { memberId: firstOwner.memberId, token, expiresAt } };
                  return {
                    submit: async () => {
                      try { await client.issueSetupCredential(request); }
                      catch (error) {
                        if (error instanceof ApiError && [403, 404].includes(error.status)) {
                          track(org.id);
                          throw new InputError("The first-owner invitation can no longer be replaced.");
                        }
                        throw error;
                      }
                    },
                    credential: invitationCredential(token, org.name, "first owner", expiresAt),
                    onSuccess: () => track(org.id, { memberId: firstOwner.memberId, expiresAt }),
                  };
                }} />
            </div>}
          </li>;
        })}</ul> : <Empty>Choose Create organisation to add your first organisation.</Empty>}
      </Section>
    </>}
  </>;
}
