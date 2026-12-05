import { ApiError, paginate } from "@canaveral/sdk";
import type { CanaveralClient, Schemas } from "@canaveral/sdk";
import { useEffect, useState } from "react";
import { Field, Loading, ViewError } from "./shared";

export function GrantCandidatePicker({ client, scope, grants }: {
  client: CanaveralClient;
  scope: Schemas["ProjectScope"];
  grants: Schemas["ProjectMember"][];
}) {
  const { organisationId, projectId } = scope;
  const [candidates, setCandidates] = useState<Schemas["GrantCandidate"][]>();
  const [error, setError] = useState<unknown>();
  const [revision, setRevision] = useState(0);
  const [search, setSearch] = useState("");
  const [selected, setSelected] = useState("");
  useEffect(() => {
    const controller = new AbortController();
    const { signal } = controller;

    async function load() {
      setCandidates(undefined);
      setError(undefined);
      setSelected("");
      try {
        const members: Schemas["GrantCandidate"][] = [];
        for await (const candidate of paginate(cursor =>
          client.listGrantCandidates({ organisationId, projectId, cursor, signal }),
        )) members.push(candidate);
        if (!signal.aborted) setCandidates(members);
      } catch (failure) {
        if (!signal.aborted) setError(failure);
      }
    }
    void load();
    return () => controller.abort();
  }, [client, organisationId, projectId, revision]);

  if (error instanceof ApiError && [401, 403, 404].includes(error.status)) {
    return <p role="alert">You don’t have access to list eligible members for this project.</p>;
  }
  if (error) return <ViewError error={error} reload={() => setRevision(value => value + 1)} />;
  if (!candidates) return <Loading />;

  const granted = new Set(grants.map(grant => grant.organisationMemberId));
  const eligible = candidates.filter(candidate => !granted.has(candidate.membershipId));
  if (!eligible.length) return <p role="status">No eligible members are available.</p>;

  const normalise = (name: string) => name.trim().toLocaleLowerCase();
  const names = new Map<string, number>();
  for (const candidate of candidates) {
    const name = normalise(candidate.displayName);
    names.set(name, (names.get(name) ?? 0) + 1);
  }
  const ambiguous = (candidate: Schemas["GrantCandidate"]) => (names.get(normalise(candidate.displayName)) ?? 0) > 1;
  const query = normalise(search);
  const matches = eligible.filter(candidate => normalise(candidate.displayName).includes(query));
  return <>
    <Field label="Search members" type="search" value={search} onChange={event => {
      setSearch(event.currentTarget.value);
      setSelected("");
    }} />
    <label className="grid gap-1.5 font-medium">
      Member
      <select name="memberId" required value={matches.some(member => member.membershipId === selected && !ambiguous(member)) ? selected : ""}
        onChange={event => setSelected(event.currentTarget.value)}
        className="h-8 min-w-0 rounded-md border border-input bg-card px-2.5 text-base md:text-ui">
        <option value="">Select a member</option>
        {matches.map(candidate => <option key={candidate.membershipId} value={candidate.membershipId} disabled={ambiguous(candidate)}>
          {candidate.displayName}
        </option>)}
      </select>
    </label>
    {matches.some(ambiguous) && <p role="status">Some members share a display name. Ask the intended member to choose a distinct name before granting access.</p>}
    {!matches.length && <p role="status">No eligible members match your search.</p>}
  </>;
}
