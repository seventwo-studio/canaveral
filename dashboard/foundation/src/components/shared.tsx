import { ApiError, UncertainMutationError } from "@canaveral/sdk";
import type { WatchState } from "@canaveral/sdk";
import { Cable, Copy, Inbox } from "lucide-react";
import { useEffect, useId, useRef, useState } from "react";
import type { FormEvent, ReactNode, ComponentProps } from "react";
import { Badge } from "./ui/badge";
import { Button } from "./ui/button";
import { Dialog, DialogClose, DialogContent, DialogDescription, DialogFooter, DialogHeader, DialogTitle, DialogTrigger } from "./ui/dialog";
import { Input } from "./ui/input";

export const date = (seconds: number) => new Date(seconds * 1000).toLocaleString();
export const uuidPattern = "[0-9a-fA-F]{8}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{12}";
export const setupPattern = "cnv_setup_[A-Za-z0-9_\\-]{42}[AEIMQUYcgkosw048]";
export const value = (form: FormData, key: string) => String(form.get(key) ?? "").trim();
export const invitationExpiry = () => Math.floor(Date.now() / 1000) + 23 * 60 * 60;
export const intent = () => ({ operationId: crypto.randomUUID() });

export function problem(error: unknown): string {
  if (error instanceof ApiError) {
    switch (error.code) {
      case "forbidden": return "You don’t have permission to perform this action.";
      case "not_found": return "This resource is unavailable or you no longer have access.";
      case "unauthenticated": return "Your session has ended. Sign in again.";
      case "invalid_credentials": return "The credentials are invalid, expired or already used.";
      case "version_conflict": return "This resource changed. Reload the latest version before trying again.";
      case "last_owner": return "Keep at least one active owner. A pending invitation does not count.";
      case "parent_not_empty": return "Remove dependent grants or keys before trying again.";
      case "receipt_quota_exceeded": return "This account reached its operation quota. Receipt slots become reusable 24 hours after their operations were recorded.";
      case "rate_limited": {
        const seconds = Number(error.retryAfter);
        return seconds > 0 ? `Too many attempts. Try again in ${seconds} seconds.` : "Too many attempts. Wait and try again.";
      }
      case "already_exists": return "This resource or membership already exists.";
      case "operation_conflict": return "This operation ID was already used for a different request.";
      case "invalid_request": return "Some details were rejected. Check the form and try again.";
      default: return "Canaveral could not complete the request.";
    }
  }
  if (error instanceof InputError) return error.message;
  return "Could not reach Canaveral. Check the connection and try again.";
}

export class InputError extends Error {}
export class ReloadRequiredError extends InputError {}

export function ViewError({ error, reload }: { error: unknown; reload?: () => void }) {
  return <div role="alert" className="flex flex-wrap items-center gap-3 rounded-sm border bg-card p-4">
    <span>{problem(error)}</span>
    {reload && <Button variant="outline" onClick={reload}>Reload</Button>}
  </div>;
}

export function Empty({ children }: { children: ReactNode }) {
  return <div className="grid justify-items-center gap-2 rounded-sm border border-dashed px-4 py-8 text-muted-foreground">
    <Inbox size={20} aria-hidden="true" />{children}
  </div>;
}

export function Loading() {
  return <p role="status" className="text-muted-foreground">Loading…</p>;
}

export function Connection({ state }: { state: WatchState }) {
  const labels: Record<WatchState, string> = {
    connecting: "Connecting", live: "Live", reconnecting: "Reconnecting",
    relisting: "Refreshing", revoked: "Access changed", incompatible: "Watch unavailable",
  };
  return <span role="status" className="shrink-0">
    <Badge variant={state === "live" ? "success" : "secondary"}>
      <Cable aria-hidden="true" />{labels[state]}
    </Badge>
  </span>;
}

export function Section({ title, action, children }: { title: string; action?: ReactNode; children: ReactNode }) {
  const id = useId();
  return <section aria-labelledby={id} className="grid gap-3">
    <div className="flex flex-wrap items-center justify-between gap-2">
      <h2 id={id} className="text-sm font-semibold">{title}</h2>{action}
    </div>
    {children}
  </section>;
}

export function Details({ entries }: { entries: [string, ReactNode][] }) {
  return <dl className="grid grid-cols-[repeat(auto-fit,minmax(min(100%,9rem),1fr))] gap-x-4 gap-y-3">
    {entries.map(([label, content]) => <div key={label} className="min-w-0">
      <dt className="text-xs text-muted-foreground">{label}</dt>
      <dd className="mt-1 tabular-nums">{content}</dd>
    </div>)}
  </dl>;
}

export function Field({ label, ...props }: ComponentProps<typeof Input> & { label: string }) {
  return <label className="grid min-w-0 gap-1.5 font-medium">
    <span>{label}</span><Input {...props} />
  </label>;
}

export function Picker<T extends string>({ label, name, options, defaultValue }: {
  label: string; name: string; options: readonly T[]; defaultValue?: T;
}) {
  return <label className="grid gap-1.5 font-medium">
    {label}
    <select name={name} defaultValue={defaultValue} className="h-8 rounded-md border border-input bg-card px-2.5 text-base md:text-ui">
      {options.map(option => <option key={option} value={option}>{option}</option>)}
    </select>
  </label>;
}

type Attempt = () => Promise<void | { secret: string; label: string }>;

export function Mutation({ title, trigger, description, children, prepare, changed, reload = changed, danger, primary, rowAction }: {
  title: string; trigger?: string; description: string; children?: ReactNode;
  prepare(form: FormData): Attempt;
  changed: () => void; reload?: () => void; danger?: boolean; primary?: boolean; rowAction?: boolean;
}) {
  const [open, setOpen] = useState(false);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<unknown>();
  const [secret, setSecret] = useState<{ secret: string; label: string }>();
  const [copyStatus, setCopyStatus] = useState("");
  const [retry, setRetry] = useState<{ attempt: Attempt; expires: number }>();
  const pending = useRef(false);
  const secretHeading = useRef<HTMLParagraphElement>(null);

  useEffect(() => { if (secret) secretHeading.current?.focus(); }, [secret]);

  function close() {
    setOpen(false);
    setError(undefined);
    setSecret(undefined);
    setRetry(undefined);
    setCopyStatus("");
  }

  async function run(attempt: Attempt, expires: number) {
    if (pending.current) return;
    pending.current = true;
    setBusy(true);
    setError(undefined);
    try {
      const result = await attempt();
      setRetry(undefined);
      if (result) setSecret(result);
      else {
        close();
        changed();
      }
    } catch (failure) {
      setError(failure);
      setRetry(failure instanceof UncertainMutationError ? { attempt, expires } : undefined);
    } finally {
      pending.current = false;
      setBusy(false);
    }
  }

  function submit(event: FormEvent<HTMLFormElement>) {
    event.preventDefault();
    try {
      void run(prepare(new FormData(event.currentTarget)), Date.now() + 24 * 60 * 60 * 1000);
    } catch (failure) {
      setError(failure);
    }
  }

  function submitRetry() {
    if (!retry) return;
    if (Date.now() >= retry.expires) {
      setRetry(undefined);
      setError(new InputError("The safe retry window has ended. Reload and verify the outcome before issuing a new request."));
      return;
    }
    void run(retry.attempt, retry.expires);
  }

  const stale = error instanceof ReloadRequiredError || (error instanceof ApiError && error.status === 412);
  return <Dialog open={open} onOpenChange={next => {
    if (next) setOpen(true);
    else if (!pending.current) {
      close();
      if (secret || retry) changed();
    }
  }}>
    <DialogTrigger asChild>
      <Button variant={rowAction ? "outline" : "default"} className="h-auto min-h-8 max-w-full whitespace-normal text-left [overflow-wrap:anywhere]" data-header-primary={primary || undefined}>{trigger ?? title}</Button>
    </DialogTrigger>
    <DialogContent showCloseButton={!busy} onPointerDownOutside={event => { if (busy || secret) event.preventDefault(); }}>
      <DialogHeader><DialogTitle>{title}</DialogTitle><DialogDescription>{description}</DialogDescription></DialogHeader>
      {secret ? <>
        <p ref={secretHeading} tabIndex={-1} className="rounded-sm bg-warning-surface p-3 text-warning">
          Copy this {secret.label} now. It cannot be shown again after you close this dialog.
        </p>
        <code className="rounded-sm border bg-muted p-3">{secret.secret}</code>
        <p role="status">{copyStatus}</p>
        <DialogFooter>
          <Button variant="outline" onClick={async () => {
            try {
              await navigator.clipboard.writeText(secret.secret);
              setCopyStatus("Copied.");
            } catch {
              setCopyStatus("Clipboard unavailable. Select and copy the credential.");
            }
          }}><Copy aria-hidden="true" /> Copy credential</Button>
          <DialogClose asChild><Button>Done</Button></DialogClose>
        </DialogFooter>
      </> : <form onSubmit={submit} className="grid gap-4">
        {children && <fieldset disabled={busy || !!retry || stale} className="grid min-w-0 gap-4">{children}</fieldset>}
        {!!error && <div role="alert" className="rounded-sm bg-destructive-surface p-3 text-destructive">
          {retry ? "The response was lost. Retry sends the same request and operation ID." : problem(error)}
        </div>}
        <DialogFooter>
          <DialogClose asChild><Button disabled={busy} type="button" variant="outline">Cancel</Button></DialogClose>
          {retry ? <Button type="button" disabled={busy} onClick={submitRetry}>{busy ? "Retrying…" : "Retry safely"}</Button> :
            stale ? <Button type="button" onClick={() => { close(); reload(); }}>Reload</Button> :
            <Button type="submit" disabled={busy} variant={danger ? "destructive" : "default"}>{busy ? "Saving…" : title}</Button>}
        </DialogFooter>
      </form>}
    </DialogContent>
  </Dialog>;
}
