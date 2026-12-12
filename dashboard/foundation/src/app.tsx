import { watchView } from "./lib/watch";
import { OperatorAccess } from "./lib/operator-access";
import { collectPages, UncertainMutationError } from "@canaveral/sdk";
import type { CanaveralClient, Schemas } from "@canaveral/sdk";
import { Building2, Menu, Server, UserRound } from "lucide-react";
import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { Account, Auth, authFailure, Brand } from "./components/account";
import { CredentialConfirmation } from "./components/credential";
import { Installation } from "./components/installation";
import { ClusterNavigation, ClusterView, isClusterSection } from "./components/cluster";
import type { ClusterSection } from "./components/cluster";
import { Organisation } from "./components/organisation";
import { Project } from "./components/project";
import { Button } from "./components/ui/button";
import { Dialog, DialogContent, DialogDescription, DialogHeader, DialogTitle, DialogTrigger } from "./components/ui/dialog";
import { Empty, Loading, NotAvailable, ViewError, uuidPattern } from "./components/shared";

type Destination = "account" | "installation" | "organisation";
type Route = { destination: Destination; active: string; project: string; operatorOrganisation?: string; clusterSection?: ClusterSection; nodeId?: string };

const accountRoute: Route = { destination: "account", active: "", project: "" };
const tenantPath = new RegExp("^/organisations/(" + uuidPattern + ")(?:/projects/(" + uuidPattern + "))?/?$");
const operatorPath = new RegExp("^/installation/organisations/(" + uuidPattern + ")/?$");
const nodePath = new RegExp("^/installation/nodes/(" + uuidPattern + ")/?$");

function currentRoute(): Route {
  const match = location.pathname.match(tenantPath);
  if (match) return { destination: "organisation", active: match[1]!.toLowerCase(), project: match[2]?.toLowerCase() ?? "" };
  const operatorMatch = location.pathname.match(operatorPath);
  if (operatorMatch) return { ...accountRoute, destination: "installation", operatorOrganisation: operatorMatch[1]!.toLowerCase() };
  const nodeMatch = location.pathname.match(nodePath);
  if (nodeMatch) return { ...accountRoute, destination: "installation", clusterSection: "nodes", nodeId: nodeMatch[1]!.toLowerCase() };
  const [, parent, section, extra] = location.pathname.replace(/\/$/, "").split("/");
  if (parent === "installation" && section && !extra && isClusterSection(section)) {
    return { ...accountRoute, destination: "installation", clusterSection: section };
  }
  if (location.pathname === "/installation") return { ...accountRoute, destination: "installation" };
  if (location.pathname === "/organisations") return { ...accountRoute, destination: "organisation" };
  return accountRoute;
}

function routePath({ destination, active, project, operatorOrganisation }: Route) {
  if (destination === "installation") return operatorOrganisation ? `/installation/organisations/${operatorOrganisation}` : "/installation";
  if (destination === "account") return "/";
  if (!active) return "/organisations";
  return "/organisations/" + active + (project ? "/projects/" + project : "");
}

export function App({ client }: { client: CanaveralClient }) {
  const [me, setMe] = useState<Schemas["Me"] | null>();
  const [names, setNames] = useState<Record<string, string>>({});
  const [error, setError] = useState<unknown>();
  const [expired, setExpired] = useState(false);
  const [sessionExpiry, setSessionExpiry] = useState<number>();
  const [route, setRoute] = useState(currentRoute);
  const { destination, active, project, operatorOrganisation, clusterSection, nodeId } = route;
  const [menu, setMenu] = useState(false);
  const [signingOut, setSigningOut] = useState(false);
  const accountRead = useRef(0);
  const operatorGate = useRef<AbortController | undefined>(undefined);
  const signedIn = useRef(false);
  const heading = useRef<HTMLHeadingElement>(null);

  const clearSession = useCallback((wasExpired: boolean) => {
    accountRead.current++;
    operatorGate.current?.abort();
    operatorGate.current = undefined;
    signedIn.current = false;
    setExpired(wasExpired);
    setError(undefined);
    setSessionExpiry(undefined);
    setMe(null);
    setNames({});
    history.replaceState(null, "", "/");
    setRoute(accountRoute);
  }, []);

  const loadAccount = useCallback(async () => {
    const current = ++accountRead.current;
    try {
      const { data } = await client.getMe();
      if (accountRead.current !== current) return;
      signedIn.current = true;
      if (data.account.operator) operatorGate.current ??= new AbortController();
      else {
        operatorGate.current?.abort();
        operatorGate.current = undefined;
      }
      setMe(data);
      setError(undefined);
      if (data.memberships.length) {
        try {
          // Operators' root list includes all organisations. Resolve only this account's memberships.
          const summaries = data.account.operator
            ? await Promise.all(data.memberships.map(member =>
              client.getOrganisation({ organisationId: member.organisationId }).then(response => response.data).catch(() => undefined)))
            : (await collectPages(cursor => client.listOrganisations({ cursor }))).items;
          if (accountRead.current === current) {
            setNames(Object.fromEntries(summaries.flatMap(org => org ? [[org.id, org.name]] : [])));
          }
        } catch {
          if (accountRead.current === current) setNames({});
        }
      } else {
        setNames({});
      }
    } catch (failure) {
      if (accountRead.current !== current) return;
      if (authFailure(failure)) {
        if (signedIn.current) clearSession(true);
        else setMe(null);
        setError(undefined);
      } else {
        setError(failure);
      }
    }
  }, [client, clearSession]);

  const handleSignedOut = useCallback(() => clearSession(true), [clearSession]);
  const denyOperator = useCallback(() => {
    if (!operatorGate.current) return;
    accountRead.current++;
    operatorGate.current.abort();
    operatorGate.current = undefined;
    setMe(previous => previous && { ...previous, account: { ...previous.account, operator: false } });
    setNames({});
  }, []);
  useEffect(() => {
    const readRoute = () => { setRoute(currentRoute()); setMenu(false); };
    window.addEventListener("popstate", readRoute);
    return () => window.removeEventListener("popstate", readRoute);
  }, []);
  const checkAccount = useCallback(() => { void loadAccount(); }, [loadAccount]);
  useEffect(() => { checkAccount(); }, [checkAccount]);
  const accountId = me?.account.id;
  const operatorSignal = operatorGate.current?.signal;
  const operatorAccess = useMemo(() => operatorSignal && {
    signal: operatorSignal, deny: denyOperator, checkAccount: loadAccount,
  }, [operatorSignal, denyOperator, loadAccount]);
  useEffect(() => {
    if (!operatorSignal || !clusterSection || clusterSection === "nodes" || destination !== "installation") return;
    return client.watchResources({
      scope: "installation", cursor: null,
      async relist(signal) {
        return (await client.listNodes({ limit: 1, signal })).data.watchCursor;
      },
      onChange: () => {},
      onState(state) {
        if (operatorSignal.aborted) return;
        if (state === "access-lost") denyOperator();
        if (state === "signed-out") handleSignedOut();
      },
    });
  }, [client, clusterSection, destination, denyOperator, handleSignedOut, operatorSignal]);
  const watchedMembership = me?.memberships.find(member => member.organisationId === active) ?? me?.memberships[0];
  const watchedOrg = watchedMembership?.organisationId;
  const watchedMember = watchedMembership?.id;
  useEffect(() => {
    if (destination !== "account" || !watchedOrg) return;
    return watchView(client, {
      scope: "organisation", organisationId: watchedOrg,
      async relist(signal) {
        checkAccount();
        const { data } = await client.listProjects({ organisationId: watchedOrg, limit: 1, signal });
        return data.watchCursor;
      },
      onChange(message) {
        if (message.subject.kind === "organisation" || message.subject.id === watchedMember) checkAccount();
      },
      onState(state) {
        if (state === "signed-out") handleSignedOut();
      },
    });
  }, [client, destination, watchedOrg, watchedMember, checkAccount, handleSignedOut]);
  useEffect(() => {
    if (!accountId) return;
    const timer = setInterval(checkAccount, 30_000);
    window.addEventListener("focus", checkAccount);
    return () => {
      clearInterval(timer);
      window.removeEventListener("focus", checkAccount);
    };
  }, [accountId, checkAccount]);
  useEffect(() => {
    if (!sessionExpiry) return;
    const timer = setTimeout(() => clearSession(true), Math.max(0, sessionExpiry * 1000 - Date.now()));
    return () => clearTimeout(timer);
  }, [sessionExpiry, clearSession]);
  useEffect(() => { heading.current?.focus(); }, [destination, project, active, operatorOrganisation, clusterSection, nodeId]);

  async function signOut() {
    setSigningOut(true);
    setError(undefined);
    try {
      await client.signOut();
      clearSession(false);
    } catch (failure) {
      if (authFailure(failure)) clearSession(false);
      else if (failure instanceof UncertainMutationError) {
        // A revoked session cannot replay. Verify before claiming sign-out.
        await loadAccount();
        if (signedIn.current) setError(failure);
        else clearSession(false);
      } else setError(failure);
    } finally {
      setSigningOut(false);
    }
  }

  if (me === undefined) return <main className="p-6 text-ui">{error ? <ViewError error={error} reload={checkAccount} /> : <Loading />}</main>;
  if (me === null) return <Auth client={client} expired={expired} onSignIn={async expiry => {
    setSessionExpiry(expiry);
    await loadAccount();
  }} />;

  function visit(next: Route) {
    const path = routePath(next);
    if (location.pathname !== path) history.pushState(null, "", path);
    setRoute(next);
    setMenu(false);
  }
  function navigate(next: Destination) {
    const selected = me?.memberships.find(member => member.organisationId === active) ?? me?.memberships[0];
    visit({ destination: next, active: selected?.organisationId ?? "", project: "" });
  }
  function openOrganisation(id: string) {
    visit({ destination: "organisation", active: id, project: "" });
  }

  const membership = active ? me.memberships.find(member => member.organisationId === active) : me.memberships[0];
  const organisationId = membership?.organisationId;
  const fallbackOrg = project ? me.memberships[0]?.organisationId : undefined;
  const title = destination === "installation" ? "Installation" : destination === "account" ? "Account"
    : project ? "Project" : "Organisation";

  const navigation = <div className="flex min-h-0 flex-1 flex-col gap-5">
    <nav aria-label="Navigation" className="grid gap-1">
      <Button className="justify-start" variant="ghost" aria-current={destination === "account" ? "page" : undefined}
        onClick={() => navigate("account")}><UserRound aria-hidden="true" /> Account</Button>
      {me.account.operator && <Button className="justify-start" variant="ghost" aria-current={destination === "installation" ? "page" : undefined}
        onClick={() => navigate("installation")}><Server aria-hidden="true" /> Installation</Button>}
      {me.memberships.length > 0 && <Button className="justify-start" variant="ghost" aria-current={destination === "organisation" ? "page" : undefined}
        onClick={() => navigate("organisation")}><Building2 aria-hidden="true" /> Organisation</Button>}
    </nav>
    {me.memberships.length > 0 && <label className="grid gap-1.5 px-2">
      <span className="text-xs text-muted-foreground">Active organisation</span>
      <select value={organisationId} onChange={event => openOrganisation(event.target.value)}
        className="h-8 w-full truncate rounded-md border border-input bg-card px-2 text-base md:text-ui">
        {me.memberships.map(item => <option key={item.organisationId} value={item.organisationId}>
          {names[item.organisationId] ?? item.organisationId}
        </option>)}
      </select>
    </label>}
    <div className="mt-auto grid items-start justify-items-start gap-2 border-t px-2 pt-4">
      <span className="max-w-full font-medium [overflow-wrap:anywhere]">{me.account.displayName}</span>
      <Button variant="outline" disabled={signingOut} onClick={() => void signOut()}>{signingOut ? "Signing out…" : "Sign out"}</Button>
    </div>
  </div>;

  return <CredentialConfirmation key={me.account.id}><div className="min-h-dvh text-ui md:grid md:grid-cols-[256px_minmax(0,1fr)]">
    <a className="sr-only focus:not-sr-only focus:absolute focus:z-50 focus:bg-card focus:p-3" href="#main">Skip to content</a>
    <aside className="sticky top-0 hidden h-dvh flex-col gap-5 overflow-y-auto border-r bg-sidebar p-3 md:flex">
      <div className="px-2"><Brand /></div>{navigation}
    </aside>
    <div className="min-w-0">
      <header className="sticky top-0 z-10 flex min-h-12 flex-wrap items-center gap-3 border-b bg-sidebar px-4 md:px-6">
        <div className="md:hidden">
          <Dialog open={menu} onOpenChange={setMenu}>
            <DialogTrigger asChild><Button variant="outline" size="icon" aria-label="Open navigation"><Menu aria-hidden="true" /></Button></DialogTrigger>
            <DialogContent>
              <DialogHeader><DialogTitle>Canaveral</DialogTitle><DialogDescription>Go to a page or sign out</DialogDescription></DialogHeader>
              {navigation}
            </DialogContent>
          </Dialog>
        </div>
        <h1 className="font-medium outline-none" ref={heading} tabIndex={-1}>{title}</h1>
      </header>
      <main id="main" tabIndex={-1} className="mx-auto grid max-w-7xl gap-6 px-4 py-6 md:px-6">
        {!!error && <ViewError error={error} reload={checkAccount} />}
        {destination === "account" && <Account client={client} me={me} names={names} openOrganisation={openOrganisation} reload={loadAccount} />}
        {destination === "installation" && (me.account.operator && operatorAccess ?
          <OperatorAccess.Provider value={operatorAccess}>
          <CredentialConfirmation signal={operatorAccess.signal}>
          {clusterSection ? <ClusterView key={nodeId ?? clusterSection} section={clusterSection} nodeId={nodeId}
            client={client} checkAccount={checkAccount} signedOut={handleSignedOut} /> :
            <><ClusterNavigation /><Installation key={operatorOrganisation ?? "installation"} client={client} organisationId={operatorOrganisation}
              checkAccount={checkAccount} signedOut={handleSignedOut} /></>}
          </CredentialConfirmation></OperatorAccess.Provider> :
          <Empty>Installation access requires the operator role.</Empty>)}
        {destination === "organisation" && (membership ?
          project && active === organisationId
            ? <Project key={`${organisationId}/${project}`} client={client} organisationId={membership.organisationId}
                projectId={project} organisationName={names[membership.organisationId]} membership={membership} checkAccount={checkAccount} signedOut={handleSignedOut} onDelete={() => openOrganisation(active)} />
            : <Organisation key={membership.organisationId} client={client} membership={membership}
                checkAccount={checkAccount} signedOut={handleSignedOut} openProject={id => visit({ destination: "organisation", active: membership.organisationId, project: id })} />
          : active ? <NotAvailable kind={project ? "Project" : "Organisation"}
              href={fallbackOrg ? `/organisations/${fallbackOrg}` : "/"}
              backLabel={fallbackOrg ? (names[fallbackOrg] ? `Back to ${names[fallbackOrg]}` : "Back to organisation") : "Back to account"} />
            : <Empty>Join an organisation to view its projects.</Empty>)}
      </main>
    </div>
  </div></CredentialConfirmation>;
}
