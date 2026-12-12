import { ApiError, UncertainMutationError } from "@canaveral/sdk";
import type { WatchState } from "@canaveral/sdk";
import { Inbox } from "lucide-react";
import { useContext, useEffect, useId, useLayoutEffect, useRef, useState } from "react";
import { OperatorAccess, resolveOperatorError } from "../lib/operator-access";
import type { FormEvent, ReactNode, ComponentProps } from "react";
import { Badge } from "./ui/badge";
import { Button } from "./ui/button";
import { Dialog, DialogClose, DialogContent, DialogDescription, DialogFooter, DialogHeader, DialogTitle, DialogTrigger } from "./ui/dialog";
import { Input } from "./ui/input";
import { enumLabel } from "./presentation";
import { ShowCredential } from "./credential";
import type { OneTimeCredential } from "./credential";

export const uuidPattern = "[0-9a-fA-F]{8}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{12}";
export const setupPattern = "cnv_setup_[A-Za-z0-9_\\-]{42}[AEIMQUYcgkosw048]";
export const value = (form: FormData, key: string) => String(form.get(key) ?? "").trim();
/** How long an invitation credential lasts, counted by the daemon from when it applies the request. */
export const invitationTtlSeconds = 23 * 60 * 60;
/** When an invitation issued now expires, for display. The daemon's clock decides the exact time. */
export const invitationExpiry = () => Math.floor(Date.now() / 1000) + invitationTtlSeconds;
export const intent = () => ({ operationId: crypto.randomUUID() });

export function problem(error: unknown): string {
  if (error instanceof ApiError) {
    switch (error.code) {
      case "forbidden": return "You don’t have permission to perform this action.";
      case "not_found": return unavailableMessage;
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
      case "membership_fanout_exceeded": return "This account belongs to too many organisations and projects to change its display name.";
      case "last_control_node": return "Keep at least one active control node.";
      case "node_has_reservations": return "This node still has reservations and cannot be removed.";
      case "role_has_reservations": return "This role cannot be removed while it has reservations.";
      case "node_not_active": return "This node is no longer active. Reload its current state.";
      case "stale_incarnation": return "This node has rejoined. Reload its configuration before trying again.";
      case "budget_cpu_exceeded": return "The combined budgets exceed the node’s reported CPU capacity.";
      case "budget_memory_exceeded": return "The combined budgets exceed the node’s reported memory capacity.";
      case "budget_disk_exceeded": return "The combined budgets exceed the node’s reported disk capacity.";
      case "budget_gpu_memory_exceeded": return "The combined budgets exceed the node’s reported GPU memory capacity.";
      case "invalid_failover_reserve": return "The configured reserve exceeds the ephemeral budget.";
      case "operation_conflict": return "This operation ID was already used for a different request.";
      case "invalid_request": return "Some details were rejected. Check the form and try again.";
      default: return "Canaveral could not complete the request.";
    }
  }
  if (error instanceof InputError) return error.message;
  if (error instanceof UncertainMutationError && error.reason === "refused") {
    return error.status === 401
      ? "The change may already have been applied, and the retry was refused because the session ended. Sign in again, then reload to check."
      : "The change may already have been applied, and the retry was refused. Reload to check before trying again.";
  }
  if (error instanceof UncertainMutationError) return "The response was lost, so the change may already have been applied. Reload to check before trying again.";
  return "Could not reach Canaveral. Check the connection and try again.";
}

export class InputError extends Error {}

export const unavailableMessage = "This page is unavailable or you no longer have access.";
export const resourceUnavailable = (error: unknown) => error instanceof ApiError && [403, 404].includes(error.status);

export function NotAvailable({ kind, href, backLabel }: { kind: "Organisation" | "Project" | "Node"; href: string; backLabel: string }) {
  return <section className="grid gap-3">
    <h2 className="text-xl font-semibold">{kind} not available</h2>
    <p role="alert">{unavailableMessage}</p>
    <a className="w-fit underline underline-offset-4" href={href}>{backLabel}</a>
  </section>;
}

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
    connecting: "Connecting", live: "Live updates", reconnecting: "Reconnecting",
    relisting: "Refreshing", "access-lost": "Access changed", "signed-out": "Signed out", incompatible: "Watch unavailable",
  };
  return <span role="status" className="shrink-0">
    {["live", "connecting", "relisting"].includes(state)
      ? <span className="text-xs text-muted-foreground">{labels[state]}</span>
      : <Badge>{labels[state]}</Badge>}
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
    <select name={name} defaultValue={defaultValue} className="h-8 rounded-md border border-input bg-card px-2.5 text-ui">
      {options.map(option => <option key={option} value={option}>{enumLabel(option)}</option>)}
    </select>
  </label>;
}


interface PreparedAction { submit: () => Promise<unknown>; credential?: OneTimeCredential }
type Attempt = PreparedAction | (() => Promise<void>);


export function Mutation({ title, subject, trigger, submitLabel = title, description, children, prepare, changed, reload = changed, handleError, danger, primary, rowAction, pinOnOpen, available = true, focusMainOnSuccess }: {
  title: string; subject?: string; trigger?: string; submitLabel?: string; description: string; children?: ReactNode;
  prepare(form: FormData, signal: AbortSignal): Attempt | Promise<Attempt>;
  pinOnOpen?: boolean;
  handleError?(error: unknown): boolean;
  changed: () => void; reload?: () => void; danger?: boolean; primary?: boolean; rowAction?: boolean;
  available?: boolean; focusMainOnSuccess?: boolean;
}) {
  const [open, setOpen] = useState(false);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<{ message: string; stale: boolean }>();
  const showCredential = useContext(ShowCredential);
  const operator = useContext(OperatorAccess);
  const operatorSignal = operator?.signal;
  const lifetime = useRef<AbortController | undefined>(undefined);
  const triggerRef = useRef<HTMLButtonElement>(null);
  const reloadRef = useRef<HTMLButtonElement>(null);
  const handedOff = useRef(false);
  const focusMain = useRef(false);
  const retryAction = useRef<PreparedAction | undefined>(undefined);
  const pending = useRef(false);
  const openedPrepare = useRef<typeof prepare | undefined>(undefined);
  const unconfirmedCredential = useRef<OneTimeCredential | undefined>(undefined);
  useLayoutEffect(() => {
    const controller = new AbortController();
    lifetime.current = controller;
    const clear = () => {
      if (unconfirmedCredential.current) unconfirmedCredential.current.secret = "";
      unconfirmedCredential.current = undefined;
      retryAction.current = undefined;
      openedPrepare.current = undefined;
    };
    operatorSignal?.addEventListener("abort", clear);
    return () => {
      controller.abort();
      operatorSignal?.removeEventListener("abort", clear);
      clear();
    };
  }, [operatorSignal]);

  function close() {
    setOpen(false);
    setError(undefined);
    if (retryAction.current?.credential) retryAction.current.credential.secret = "";
    retryAction.current = undefined;
    unconfirmedCredential.current = undefined;
    openedPrepare.current = undefined;
  }

  async function run(prepareAction: (signal: AbortSignal) => Attempt | Promise<Attempt>) {
    if (pending.current || !lifetime.current) return;
    const signal = operatorSignal ? AbortSignal.any([lifetime.current.signal, operatorSignal]) : lifetime.current.signal;
    if (signal.aborted) return;
    pending.current = true;
    retryAction.current = undefined;
    setBusy(true);
    setError(undefined);
    let action: PreparedAction | undefined;
    try {
      const attempt = await prepareAction(signal);
      action = typeof attempt === "function" ? { submit: attempt } : attempt;
      if (signal.aborted) {
        if (action.credential) action.credential.secret = "";
        return;
      }
      unconfirmedCredential.current = action.credential;
      await action.submit();
      if (signal.aborted) return;
      if (action.credential) {
        handedOff.current = true;
        showCredential({ value: action.credential, returnTo: triggerRef.current });
      }
      focusMain.current = !!focusMainOnSuccess;
      close();
      changed();
    } catch (failure) {
      if (signal.aborted) return;
      await resolveOperatorError(operator, failure);
      if (signal.aborted) return;
      if (handleError?.(failure)) {
        close();
        return;
      }
      if (action && failure instanceof UncertainMutationError && failure.canRetry) {
        retryAction.current = { ...action, submit: () => failure.retry(signal) };
      } else if (action?.credential) {
        action.credential.secret = "";
      }
      setError({ message: problem(failure), stale: failure instanceof ApiError && failure.status === 412 });
    } finally {
      pending.current = false;
      if (!signal.aborted) setBusy(false);
    }
  }

  function submit(event: FormEvent<HTMLFormElement>) {
    event.preventDefault();
    if (!available || retryAction.current) return;
    const form = new FormData(event.currentTarget);
    void run(signal => (openedPrepare.current ?? prepare)(form, signal));
  }

  const stale = error?.stale;
  const retrying = !!retryAction.current;
  useEffect(() => {
    if (stale) reloadRef.current?.focus();
  }, [stale]);
  return <Dialog open={open} onOpenChange={next => {
    if (next) {
      handedOff.current = false;
      focusMain.current = false;
      openedPrepare.current = pinOnOpen ? prepare : undefined;
      setOpen(true);
    }
    else if (!pending.current) {
      close();
      if (retrying) changed();
    }
  }}>
    <DialogTrigger asChild>
      <Button ref={triggerRef} hidden={!available} variant={danger ? "danger-outline" : rowAction ? "outline" : "default"} className="h-auto min-h-8 max-w-full whitespace-normal text-left [overflow-wrap:anywhere] aria-hidden:hidden" aria-hidden={!available || undefined} data-header-primary={primary || undefined}>{trigger ?? title}</Button>
    </DialogTrigger>
    <DialogContent showCloseButton={!busy}
      onEscapeKeyDown={event => { if (busy) event.preventDefault(); }}
      onPointerDownOutside={event => { if (busy) event.preventDefault(); }}
      onCloseAutoFocus={event => {
        if (handedOff.current) event.preventDefault();
        else if (focusMain.current || !available) {
          event.preventDefault();
          document.getElementById("main")?.focus();
        }
      }}>
      <DialogHeader className={!children ? "border-b-0 pb-0" : undefined}><DialogTitle>{subject ? title + " for " + subject : title}</DialogTitle><DialogDescription>{description}</DialogDescription></DialogHeader>
      <form onSubmit={submit} className="grid gap-4">
        {children && !stale && <fieldset disabled={busy || retrying || !available} className="grid min-w-0 gap-4">{children}</fieldset>}
        {!!error && <div role="alert" className="rounded-sm bg-destructive-surface p-3 text-destructive">
          {retrying ? "The response was lost. Retry sends the same request and operation ID." : error.message}
        </div>}
        {!available && !retrying && !busy && <p role="status">This action is unavailable for the current resource state.</p>}
        <DialogFooter>
          <DialogClose asChild><Button disabled={busy} type="button" variant="outline">Cancel</Button></DialogClose>
          {retrying ? <Button type="button" disabled={busy} onClick={() => {
            const retry = retryAction.current;
            if (retry) void run(() => retry);
          }}>Retry safely</Button> :
            stale ? <Button key="reload" ref={reloadRef} type="button" onClick={() => { close(); reload(); }}>Reload</Button> :
            <Button type="submit" disabled={busy || !available} variant={danger ? "destructive" : "default"}>{busy ? "Saving…" : submitLabel}</Button>}
        </DialogFooter>
      </form>
    </DialogContent>
  </Dialog>;
}
