import { collectPages, generateCredential } from "@canaveral/sdk";
import type { CanaveralClient, Schemas } from "@canaveral/sdk";
import { useLiveView } from "../lib/live";
import { DateTime, CopyId, enumLabel, normaliseName, personLabel } from "./presentation";
import { Badge } from "./ui/badge";
import { Button } from "./ui/button";
import { Connection, Details, Empty, Field, intent, invitationExpiry, invitationTtlSeconds, Loading, Mutation, NotAvailable, resourceUnavailable, Picker, Section, value, ViewError } from "./shared";

import { invitationCredential } from "./credential";

const organisationRoles = ["member", "owner"] as const;

export function Organisation({ client, membership, checkAccount, signedOut, openProject }: {
  client: CanaveralClient; membership: Schemas["OrganisationMember"]; checkAccount(): void; signedOut(): void; openProject(id: string): void;
}) {
  const { organisationId } = membership;
  const owner = membership.role === "owner";
  const view = useLiveView(client, { scope: "organisation", organisationId }, async signal => {
    const projects = await collectPages(cursor => client.listProjects({ organisationId, cursor, signal }));
    const [organisation, administration] = await Promise.all([
      client.getOrganisation({ organisationId, signal }),
      owner ? Promise.all([
        collectPages(cursor => client.listOrganisationMembers({ organisationId, cursor, signal })),
        collectPages(cursor => client.listSetupAudit({ organisationId, cursor, signal })),
      ]).catch((error: unknown) => ({ error })) : undefined,
    ]);
    return {
      data: { organisation: organisation.data, projects: projects.items, administration },
      cursor: projects.watchCursor,
    };
  }, checkAccount, signedOut);
  const changed = () => { view.reload(); checkAccount(); };
  const administration = view.data?.administration;
  const members = Array.isArray(administration) ? administration[0].items : [];
  const audit = Array.isArray(administration) ? administration[1].items : [];
  const latestInvitation = new Map<string, Schemas["SetupAudit"]>();
  for (const record of audit) {
    const current = latestInvitation.get(record.memberId);
    // The audit records issuance, so select the most recent record for this seat.
    if (!current || record.createdAt > current.createdAt) latestInvitation.set(record.memberId, record);
  }
  const enrolled = members.filter(member => member.accountId !== null);
  const pending = members.filter(member => member.accountId === null);
  const accountNames = new Map(enrolled.map(member => [member.accountId, member.displayName]));

  const orgName = view.data?.organisation.name ?? "this organisation";
  const label = (member: Schemas["OrganisationMember"], destructive = false) => {
    const name = member.displayName ?? "Pending";
    return personLabel(name, member.id, destructive || enrolled.filter(item => normaliseName(item.displayName ?? "") === normaliseName(name)).length > 1);
  };
  function auditPerson(accountId: string, label: string) {
    const name = accountNames.get(accountId);
    return <div className="grid gap-1">
      {name && <span>{name}</span>}
      <CopyId value={accountId} label={label} showValue={!name} />
    </div>;
  }

  function memberActions(member: Schemas["OrganisationMember"]) {
    const pending = member.accountId === null;
    const soleOwner = !pending && member.role === "owner" && enrolled.filter(item => item.role === "owner").length === 1;
    const path = { organisationId, organisationMemberId: member.id };
    if (soleOwner) return <p className="text-xs text-muted-foreground">Last active owner</p>;
    return <div className="flex flex-wrap gap-2">
      {!pending && <Mutation title="Change role" subject={label(member)} rowAction changed={changed} description={`Choose what this member can do in ${orgName}.`}
        prepare={form => {
          const request = { ...path, ...intent(), version: member.version, body: { role: value(form, "role") as Schemas["OrganisationRole"] } };
          return async () => { await client.editOrganisationMember(request); };
        }}>
        <Picker label="Role" name="role" options={organisationRoles} defaultValue={member.role} />
      </Mutation>}
      {pending && <Mutation title="Replace credential" rowAction changed={changed} description="Issue a new invitation and invalidate the old credential."
        prepare={form => {
          const token = generateCredential("setup");
          const request = { organisationId, ...intent(), setupId: crypto.randomUUID(),
            body: { memberId: member.id, token, ttlSeconds: invitationTtlSeconds,
              note: value(form, "note") || undefined } };
          return { submit: () => client.issueSetupCredential(request), credential: invitationCredential(token, orgName, member.role, invitationExpiry()) };
        }}><Field label="Note (optional)" name="note" maxLength={128} /></Mutation>}
      <Mutation title={pending ? "Revoke invitation" : "Remove member"} subject={pending ? undefined : label(member, true)} rowAction danger changed={changed}
        description={pending ? "Revoke the credential and remove this pending seat." : `They will lose access to ${orgName}.`}
        prepare={() => {
          const request = { ...path, ...intent(), version: member.version };
          return async () => { await client.deleteOrganisationMember(request); };
        }} />
    </div>;
  }

  if (resourceUnavailable(view.error)) return <NotAvailable kind="Organisation" href="/" backLabel="Back to account" />;

  return <>
    <div className="flex items-center justify-between gap-3">
      <h2 className="text-xl font-semibold">{view.data?.organisation.name ?? "Organisation details"}</h2>
      <Connection state={view.connection} />
    </div>
    {!!view.error && <ViewError error={view.error} reload={view.reload} />}
    {!view.error && !view.data && <Loading />}
    {view.data && <>
      <div className="rounded-sm border p-4">
        <Details entries={[
          ["Organisation ID", <code>{organisationId}</code>],
          ["Your role", <Badge>{enumLabel(membership.role)}</Badge>], ["Your membership ID", <code>{membership.id}</code>],
          ["Members", view.data.organisation.memberCount], ["Projects", view.data.organisation.projectCount],
        ]} />
      </div>
      <Section title="Projects" action={owner && <Mutation title="Create project" primary changed={changed}
        description="Create a project with yourself as its first owner." prepare={form => {
          const request = { organisationId, ...intent(), projectId: crypto.randomUUID(),
            body: { name: value(form, "name"), firstOwnerId: crypto.randomUUID() } };
          return async () => { await client.createProject(request); };
        }}>
        <Field label="Project name" name="name" maxLength={128} required />
      </Mutation>}>
        {view.data.projects.length ? <ul className="divide-y border-y">{view.data.projects.map(project => <li key={project.id}
          className="flex flex-wrap items-center justify-between gap-2 py-3">
          <div className="min-w-0"><h3 className="font-medium">{project.name}</h3><code className="text-xs text-muted-foreground">{project.id}</code></div>
          <div className="flex flex-wrap gap-2">
            <Button variant="outline" aria-label={`Open ${project.name}`} onClick={() => openProject(project.id)}>Open</Button>
            {owner && <Mutation title="Delete project" rowAction danger changed={changed}
              description={`Delete ${project.name}. It must have no keys and no grants apart from its sole owner.`}
              prepare={() => {
                const request = { organisationId, projectId: project.id, version: project.version, ...intent() };
                return async () => { await client.deleteProject(request); };
              }} />}
          </div>
        </li>)}</ul> : <Empty>{owner ? "No projects yet. Choose Create project to get started." : "Ask an owner for access to a project."}</Empty>}
      </Section>
      {owner && administration && !Array.isArray(administration) && <ViewError error={administration.error} reload={view.reload} />}
      {owner && Array.isArray(administration) && <>
        <Section title="Members">
          {enrolled.length ? <ul className="divide-y border-y">{enrolled.map(member => <li key={member.id} className="grid gap-3 py-3">
            <h3 className="font-medium">{label(member)}</h3>
            <Details entries={[
              ["Account ID", <CopyId value={member.accountId!} label="Account ID" />], ["Membership ID", <CopyId value={member.id} label="Membership ID" />], ["Role", <Badge>{enumLabel(member.role)}</Badge>],
            ]} />
            {memberActions(member)}
          </li>)}</ul> : <Empty>Use Create invitation to add a member.</Empty>}
        </Section>
        <Section title="Invitations" action={<Mutation title="Create invitation" rowAction changed={changed}
          description="Reserve a seat and issue a credential valid for up to 24 hours." prepare={form => {
            const setup = { id: crypto.randomUUID(), token: generateCredential("setup"), ttlSeconds: invitationTtlSeconds };
            const request = { organisationId, ...intent(), organisationMemberId: crypto.randomUUID(), body: {
              role: value(form, "role") as Schemas["OrganisationRole"], setup,
            } };
            return {
              submit: () => client.createOrganisationMember(request),
              credential: invitationCredential(setup.token, orgName, request.body.role, invitationExpiry()),
            };
          }}>
          <Picker label="Role" name="role" options={organisationRoles} />
        </Mutation>}>
          {pending.length ? <ul className="divide-y border-y">{pending.map(member => {
            const invitation = latestInvitation.get(member.id);
            return <li key={member.id} className="grid gap-3 py-3">
              <Badge>Pending</Badge>
              <Details entries={[
                ["Membership ID", <code>{member.id}</code>], ["Role", <Badge>{enumLabel(member.role)}</Badge>],
                ...(invitation?.note ? [["Note", invitation.note] as [string, string]] : []),
                ["Expires", invitation ? <DateTime seconds={invitation.expiresAt} /> : "Unreported"],
              ]} />
              {memberActions(member)}
            </li>;
          })}</ul> : <Empty>Choose Create invitation to invite someone.</Empty>}
          <details className="rounded-sm border p-4">
            <summary className="cursor-pointer font-medium">Invitation history</summary>
            {audit.length ? <ul className="mt-3 divide-y">{[...audit].sort((a, b) => b.createdAt - a.createdAt).map(record => <li key={record.id} className="py-3">
              <Details entries={[
                ["Invitation ID", <code>{record.id}</code>], ["Issued", <DateTime seconds={record.createdAt} />],
                ["Issued by", auditPerson(record.createdBy, "issuer account ID")],
                ...(record.note ? [["Note", record.note] as [string, string]] : []),
                ...(record.redeemedBy ? [["Redeemed by", auditPerson(record.redeemedBy, "redeemer account ID")] as [string, React.ReactNode]] : []),
                ["Redeemed", record.redeemedAt === null ? "Not yet redeemed" : <DateTime seconds={record.redeemedAt} />],
              ]} />
            </li>)}</ul> : <p className="mt-3 text-muted-foreground">No invitations have been issued.</p>}
          </details>
        </Section>
      </>}
      {!owner && <p className="text-muted-foreground">Organisation owners manage membership, invitations and project creation.</p>}
    </>}
  </>;
}
