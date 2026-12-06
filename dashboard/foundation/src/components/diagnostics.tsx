import { useEffect, useState } from "react";
import type { CanaveralClient, Schemas } from "@canaveral/sdk";
import { Details, Loading, Section, ViewError } from "./shared";
import { bytes, enumLabel } from "./presentation";
import { Button } from "./ui/button";

type Result = { data: Schemas["InstallationDiagnostics"] } | { error: unknown };

export function Diagnostics({ client }: { client: CanaveralClient }) {
  const [result, setResult] = useState<Result>();
  const [revision, setRevision] = useState(0);
  const number = new Intl.NumberFormat();
  useEffect(() => {
    const controller = new AbortController();
    setResult(undefined);
    void client.getInstallationDiagnostics({ signal: controller.signal }).then(
      ({ data }) => { if (!controller.signal.aborted) setResult({ data }); },
      error => { if (!controller.signal.aborted) setResult({ error }); },
    );
    return () => controller.abort();
  }, [client, revision]);
  const data = result && "data" in result ? result.data : undefined;
  return <Section title="Control node diagnostics" action={
    <Button variant="outline" disabled={!result} onClick={() => setRevision(value => value + 1)}>Refresh diagnostics</Button>
  }>
    <p className="text-muted-foreground">These values are from the node that answered this request.</p>
    {!result && <Loading />}
    {result && "error" in result && <ViewError error={result.error} />}
    {data && <div className="rounded-sm border p-4">
      <Details entries={[
        ["Answering node", <code>{data.nodeId}</code>], ["Daemon version", data.daemonVersion],
        ["Uptime", `${number.format(data.uptimeSeconds)} s`], ["Roles", data.roles.map(enumLabel).join(", ") || "None"],
        ["Store schema version", data.store.schemaVersion], ["Store size", bytes(data.store.sizeBytes)],
        ["Last applied index", data.store.lastApplied == null ? "None" : number.format(data.store.lastApplied)],
      ]} />
    </div>}
  </Section>;
}
