import { ApiError, collectPages, generateCredential } from "@canaveral/sdk";
import type { CanaveralClient, Schemas } from "@canaveral/sdk";
import { useLiveView } from "../lib/live";
import { GrantCandidatePicker } from "./grant-candidates";
import { DateTime, CopyId, enumLabel, normaliseName, personLabel } from "./presentation";
import { Badge } from "./ui/badge";
import { Connection, Details, Empty, Field, InputError, intent, Loading, Mutation, NotAvailable, resourceUnavailable, Picker, Section, value, ViewError } from "./shared";

const roles = ["viewer", "member", "owner"] as const;

export function Project({ client, organisationId, projectId, membership, organisationName, checkAccount, signedOut, onDelete }: {
  client: CanaveralClient; organisationId: string; projectId: string; organisationName?: string; membership: Schemas["OrganisationMember"];
  checkAccount(): void; signedOut(): void; onDelete(): void;
}) {
  const path = { organisationId, projectId };
  // An organisation owner can see project metadata without holding a project grant.
  // The aggregate watch covers the project and any readable administrative data.
  const view = useLiveView(client, { scope: "organisation", organisationId }, async signal => {
    const { data: first } = await client.listProjects({ organisationId, limit: 1, signal });
    const [project, administration] = await Promise.all([
      client.getProject({ ...path, signal }),
      Promise.all([
        collectPages(cursor => client.listProjectMembers({ ...path, cursor, signal })),
        collectPages(cursor => client.listProjectKeys({ ...path, cursor, signal })),
      ]).catch((error: unknown) => ({ error })),
    ]);
    return { cursor: first.watchCursor, data: { project: project.data, administration } };
  }, checkAccount, signedOut);
  const admin = view.data?.administration;
  const grants = Array.isArray(admin) ? admin[0].items : [];
  const keys = Array.isArray(admin) ? admin[1].items : [];
  const denied = admin && !Array.isArray(admin) && admin.error instanceof ApiError && [403, 404].includes(admin.error.status);

  const organisationHref = "/organisations/" + organisationId;
  const parentName = organisationName ?? "Organisation";
  if (resourceUnavailable(view.error)) return <NotAvailable kind="Project" href={organisationHref} backLabel={"Back to " + parentName} />;

  const label = (grant: Schemas["ProjectMember"], destructive = false) => {
    const name = grant.displayName;
    return personLabel(name, grant.organisationMemberId, destructive || grants.filter(item => normaliseName(item.displayName) === normaliseName(name)).length > 1);
  };

  return <>
    {view.data && <nav aria-label="Breadcrumb" className="flex flex-wrap gap-2 text-sm text-muted-foreground">
      <a className="underline underline-offset-4" href={organisationHref}>{parentName}</a>
      <span aria-hidden="true">/</span><span aria-current="page">{view.data.project.name}</span>
    </nav>}
    <div className="flex items-center justify-between gap-3">
      <h2 className="text-xl font-semibold">{view.data?.project.name ?? "Project details"}</h2>
      <Connection state={view.connection} />
    </div>
    {!!view.error && <ViewError error={view.error} reload={view.reload} />}
    {!view.error && !view.data && <Loading />}
    {view.data && <Section title="Project" action={membership.role === "owner" && <Mutation
      title="Delete project" rowAction danger changed={onDelete} reload={view.reload}
      description={`Delete ${view.data.project.name}. It must have no keys and no grants apart from its sole owner.`}
      prepare={() => {
        const request = { ...path, ...intent(), version: view.data!.project.version };
        return async () => { await client.deleteProject(request); };
      }} />}>
      <div className="rounded-sm border p-4">
        <Details entries={[["Project ID", <code>{projectId}</code>], ["Organisation ID", <code>{organisationId}</code>],
          ["Created", <DateTime seconds={view.data.project.createdAt} />]]} />
      </div>
    </Section>}
    {denied ? <p className="text-muted-foreground">Project owners can view and manage grants and keys.</p> :
      admin && !Array.isArray(admin) && <ViewError error={admin.error} reload={view.reload} />}
    {Array.isArray(admin) && <>
      <Section title="Project grants" action={<Mutation title="Grant access" primary changed={view.reload}
        description="Choose a member and a role for this project." prepare={form => {
          const membershipId = value(form, "memberId");
          if (!membershipId) throw new InputError("Select an eligible member before granting access.");
          const request = { ...path, ...intent(), projectMemberId: crypto.randomUUID(), body: {
            organisationMemberId: membershipId, role: value(form, "role") as Schemas["ProjectRole"],
          } };
          return async () => { await client.createProjectMember(request); };
        }}>
        <GrantCandidatePicker client={client} scope={path} grants={grants} />
        <Picker label="Project role" name="role" options={roles} />
      </Mutation>}>
        {grants.length ? <ul className="divide-y border-y">{grants.map(grant => {
          const last = grant.role === "owner" && grants.filter(item => item.role === "owner").length === 1;
          const item = { ...path, projectMemberId: grant.id };
          return <li key={grant.id} className="grid gap-3 py-3">
            <h3 className="font-medium">{label(grant)}</h3>
            <Details entries={[
              ["Membership ID", <CopyId value={grant.organisationMemberId} label="Membership ID" />],
              ["Grant ID", <CopyId value={grant.id} label="Grant ID" />], ["Role", <Badge>{enumLabel(grant.role)}</Badge>],
            ]} />
            {last ? <p className="text-xs text-muted-foreground">Last project owner</p> :
              <div className="flex flex-wrap gap-2">
                <Mutation title="Change role" subject={label(grant)} rowAction changed={view.reload} description="Choose what this member can do in the project." prepare={form => {
                  const request = { ...item, ...intent(), version: grant.version, body: { role: value(form, "role") as Schemas["ProjectRole"] } };
                  return async () => { await client.editProjectMember(request); };
                }}><Picker label="Project role" name="role" options={roles} defaultValue={grant.role} /></Mutation>
                <Mutation title="Remove grant" subject={label(grant, true)} rowAction danger changed={view.reload} description={`They will lose access to ${view.data?.project.name ?? "this project"}.`} prepare={() => {
                  const request = { ...item, ...intent(), version: grant.version };
                  return async () => { await client.deleteProjectMember(request); };
                }} />
              </div>}
          </li>;
        })}</ul> : <Empty>Choose Grant access to add someone to this project.</Empty>}
      </Section>
      <Section title="Project keys" action={<Mutation title="Create key" rowAction changed={view.reload}
        description="Generate a credential for an integration that uses this project." prepare={form => {
          const token = generateCredential("projectKey");
          const actions: Schemas["KeyAction"][] = form.get("read") === "on" ? ["project:read"] : [];
          const request = { ...path, ...intent(), keyId: crypto.randomUUID(), body: { name: value(form, "name"), token, actions } };
          return { submit: () => client.createProjectKey(request), credential: { secret: token, label: "project key",
            context: `Project key for ${view.data?.project.name ?? "this project"} with ${actions.length ? "read access" : "no permissions"}. It does not expire.`,
            nextStep: "Use this key to authenticate with the CLI or SDK.",
          } };
        }}>
        <Field label="Key name" name="name" maxLength={128} required />
        <label className="flex items-center gap-2">
          <input type="checkbox" name="read" defaultChecked /> Allow project read access
        </label>
      </Mutation>}>
        {keys.length ? <ul className="divide-y border-y">{keys.map(key => <li key={key.id} className="grid gap-3 py-3">
          <div className="flex flex-wrap items-center justify-between gap-2">
            <h3 className="font-medium">{key.name}</h3>
            <Mutation title="Revoke key" rowAction danger changed={view.reload} description={`Revoke ${key.name}. Its credential will lose access.`} prepare={() => {
              const request = { ...path, ...intent(), keyId: key.id, version: key.version };
              return async () => { await client.deleteProjectKey(request); };
            }} />
          </div>
          <Details entries={[["Key ID", <code>{key.id}</code>], ["Created", <DateTime seconds={key.createdAt} />],
            ["Actions", key.actions.length ? key.actions.join(", ") : "No access"]]} />
        </li>)}</ul> : <Empty>Choose Create key to connect an integration to this project.</Empty>}
      </Section>
    </>}
  </>;
}
