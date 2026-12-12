import { ApiError, setupAccountId, UncertainMutationError } from "@canaveral/sdk";
import type { CanaveralClient, Schemas } from "@canaveral/sdk";
import { useEffect, useRef, useState } from "react";
import type { FormEvent } from "react";
import { DateTime, CopyId, enumLabel } from "./presentation";
import { Badge } from "./ui/badge";
import { Button } from "./ui/button";
import { Details, Empty, Field, InputError, intent, Mutation, problem, Section, setupPattern, uuidPattern, value } from "./shared";

export function Brand() {
  return <div className="flex items-center gap-2 font-semibold">
    <img width="24" height="24" src="/favicon.svg" alt="" />Canaveral
  </div>;
}

function setupRateLimit(error: unknown) {
  if (!(error instanceof ApiError) || error.code !== "rate_limited") return error;
  const seconds = Number(error.retryAfter);
  return new InputError(Number.isFinite(seconds) && seconds > 0
    ? `Too many setup attempts. Try again in ${seconds} ${seconds === 1 ? "second" : "seconds"}.`
    : "Too many setup attempts. Wait a moment and try again.");
}

export function Auth({ client, onSignIn, expired }: {
  client: CanaveralClient; onSignIn(expiresAt: number): Promise<void>; expired: boolean;
}) {
  const [setup, setSetup] = useState(false);
  const [loginId, setLoginId] = useState("");
  const [notice, setNotice] = useState("");
  const [error, setError] = useState<unknown>();
  const [busy, setBusy] = useState(false);
  const pending = useRef(false);
  const heading = useRef<HTMLHeadingElement>(null);
  useEffect(() => { heading.current?.focus(); }, [setup]);

  async function submit(event: FormEvent<HTMLFormElement>) {
    event.preventDefault();
    if (pending.current) return;
    const element = event.currentTarget;
    const form = new FormData(element);
    const password = String(form.get("password") ?? "");
    const bytes = new TextEncoder().encode(password).length;
    if (bytes > 1024 || (setup && bytes < 12)) {
      setError(new InputError(setup ? "Use a password of 12 to 1,024 UTF-8 bytes." : "Use at most 1,024 UTF-8 bytes."));
      return;
    }
    pending.current = true;
    setBusy(true);
    setError(undefined);
    try {
      if (setup) {
        const token = value(form, "token");
        const recoveredId = await setupAccountId(token);
        try {
          const { data } = await client.redeemSetup({ body: { token, displayName: value(form, "name"), password } });
          setLoginId(data.id);
          setNotice("Account created. Save your account ID. You use it to sign in.");
        } catch (failure) {
          if (!(failure instanceof UncertainMutationError)) throw failure;
          setLoginId(recoveredId);
          setNotice("The setup response was lost. Try signing in with the recovered account ID and the password you entered.");
        }
        element.reset();
        setSetup(false);
      } else {
        const accountId = value(form, "id");
        if (!new RegExp("^" + uuidPattern + "$").test(accountId)) throw new InputError("Enter your account ID.");
        const { data } = await client.signIn({ body: { accountId, password, delivery: "cookie" } });
        element.reset();
        await onSignIn(data.session.expiresAt);
      }
    } catch (failure) {
      setError(failure instanceof UncertainMutationError
        ? new InputError("The sign-in response was lost. Submit again to create a fresh session.")
        : setup ? setupRateLimit(failure) : failure);
    } finally {
      pending.current = false;
      setBusy(false);
    }
  }

  return <main className="grid min-h-dvh grid-cols-[minmax(0,1fr)] place-items-center bg-sidebar px-4 py-8 text-ui">
    <div className="grid w-full min-w-0 max-w-sm gap-5 rounded-sm border bg-card p-5 sm:p-6">
      <Brand />
      <h1 ref={heading} tabIndex={-1} className="text-xl font-semibold">{setup ? "Set up your account" : "Sign in"}</h1>
      {expired && !notice && <p role="status">Your session has ended. Sign in again to continue.</p>}
      <div className={notice ? "grid gap-2 rounded-sm bg-muted p-3" : "hidden"}>
        <p role="status">{notice}</p>
        {loginId && <CopyId value={loginId} label="Account ID" />}
      </div>
      {!!error && <p role="alert" className="text-destructive">{problem(error)}</p>}
      <form key={String(setup)} className="grid gap-4" onSubmit={submit}>
        <fieldset className="grid min-w-0 gap-4" disabled={busy}>
          {setup ? <>
            <Field label="Setup credential" name="token" autoComplete="off" type="password" pattern={setupPattern} required />
            <Field label="Display name" name="name" autoComplete="name" maxLength={128} required />
          </> : <Field label="Account ID" name="id" autoComplete="username" defaultValue={loginId} required />}
          <Field label="Password" name="password" type="password" autoComplete={setup ? "new-password" : "current-password"} required />
        </fieldset>
        <Button data-header-primary type="submit" disabled={busy}>
          {busy ? "Working…" : setup ? "Create account" : "Sign in"}
        </Button>
      </form>
      <Button variant="link" className="h-auto min-h-8 whitespace-normal" disabled={busy} onClick={() => {
        setSetup(!setup);
        setError(undefined);
        setNotice("");
      }}>{setup ? "Back to sign in" : "New account with a setup credential or invitation"}</Button>
      {!setup && <p className="text-muted-foreground">Already have an account? Sign in first, then choose Accept invitation.</p>}
    </div>
  </main>;
}

export function Account({ client, me, names, openOrganisation, reload }: {
  client: CanaveralClient; me: Schemas["Me"]; names: Record<string, string>;
  openOrganisation(id: string): void; reload(): Promise<void>;
}) {
  return <div className="grid max-w-2xl gap-6">
    <Section title="Profile" action={<Mutation title="Edit profile" submitLabel="Save name" description="Change your display name."
      changed={() => void reload()} prepare={form => {
        const request = { ...intent(), version: me.account.version, body: { displayName: value(form, "name") } };
        return async () => { await client.editMe(request); };
      }}>
      <Field label="Display name" name="name" defaultValue={me.account.displayName} maxLength={128} required />
    </Mutation>}>
      <div className="rounded-sm border p-4">
        <Details entries={[["Display name", me.account.displayName], ["Account ID", <CopyId value={me.account.id} label="Account ID" />],
          ["Created", <DateTime seconds={me.account.createdAt} />], ["Installation role", me.account.operator ? "Operator" : "Member"]]} />
      </div>
    </Section>
    <Section title="Memberships" action={<Mutation title="Accept invitation" primary
      description="Join an organisation using the invitation credential." changed={() => void reload()} prepare={form => {
        const request = { ...intent(), body: { token: value(form, "token") } };
        return async () => {
          try {
            await client.redeemSetup(request);
          } catch (error) {
            if (!(error instanceof UncertainMutationError)) throw setupRateLimit(error);
            await reload();
            throw new InputError("The response was lost. Check your memberships before submitting the invitation again.");
          }
        };
      }}>
      <Field label="Invitation credential" name="token" type="password" autoComplete="off" pattern={setupPattern} required />
    </Mutation>}>
      {me.memberships.length === 0 ? <Empty>Accept an invitation to join your first organisation.</Empty> :
        <ul className="divide-y border-y">{me.memberships.map(member => <li key={member.organisationId} className="flex flex-wrap items-center justify-between gap-3 py-3">
          <div className="min-w-0">
            <p className="font-medium">{names[member.organisationId] ?? "Organisation"}</p>
            <code className="text-xs text-muted-foreground">{member.organisationId}</code>
          </div>
          <div className="flex items-center gap-2">
            <Badge>{enumLabel(member.role)}</Badge>
            <Button variant="outline" aria-label={`Open ${names[member.organisationId] ?? member.organisationId}`}
              onClick={() => openOrganisation(member.organisationId)}>Open</Button>
          </div>
        </li>)}</ul>}
    </Section>
  </div>;
}

export function authFailure(error: unknown) {
  return error instanceof ApiError && error.status === 401;
}
