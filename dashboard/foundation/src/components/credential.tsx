import { Copy } from "lucide-react";
import { createContext, useLayoutEffect, useRef, useState } from "react";
import type { ReactNode } from "react";
import { DateTime } from "./presentation";
import { Button } from "./ui/button";
import { Dialog, DialogContent, DialogDescription, DialogFooter, DialogHeader, DialogTitle } from "./ui/dialog";

export interface OneTimeCredential { secret: string; label: string; context: ReactNode; nextStep: ReactNode }

export function invitationCredential(secret: string, organisation: string, role: "owner" | "member" | "first owner", expiresAt: number): OneTimeCredential {
  const firstOwner = role === "first owner";
  return {
    secret,
    label: firstOwner ? "first-owner invitation" : "invitation credential",
    context: <>Invitation to join {organisation} as {role === "member" ? "a member" : firstOwner ? "its first owner" : "an owner"}. Valid until <DateTime seconds={expiresAt} />.</>,
    nextStep: <>The invitee opens the sign-in page and chooses “New account with a setup credential or invitation”. If they already have an account, they sign in and choose “Accept invitation”.{firstOwner && " The organisation has no owner until they redeem the invitation."}</>,
  };
}
interface PendingCredential { value: OneTimeCredential; returnTo: HTMLElement | null }

export const ShowCredential = createContext<(credential: PendingCredential) => void>(() => {
  throw new Error("Missing credential confirmation provider.");
});

export function CredentialConfirmation({ children, signal }: { children: ReactNode; signal?: AbortSignal }) {
  const queue = useRef<PendingCredential[]>([]);
  const [credential, setCredential] = useState<PendingCredential>();
  const mounted = useRef(false);
  useLayoutEffect(() => {
    mounted.current = true;
    const clear = () => {
      for (const pending of queue.current) pending.value.secret = "";
      queue.current = [];
    };
    const revoked = () => { clear(); setCredential(undefined); };
    signal?.addEventListener("abort", revoked);
    return () => {
      mounted.current = false;
      signal?.removeEventListener("abort", revoked);
      clear();
    };
  }, [signal]);
  return <ShowCredential.Provider value={next => {
    if (!mounted.current || signal?.aborted) { next.value.secret = ""; return; }
    queue.current.push(next);
    setCredential(queue.current[0]);
  }}>
    {children}
    {credential && <Confirmation credential={credential} signal={signal} acknowledge={() => {
      credential.value.secret = "";
      queue.current.shift();
      setCredential(queue.current[0]);
    }} />}
  </ShowCredential.Provider>;
}

function Confirmation({ credential, signal, acknowledge }: { credential: PendingCredential; signal?: AbortSignal; acknowledge(): void }) {
  const { value, returnTo } = credential;
  const warning = useRef<HTMLParagraphElement>(null);
  const secretText = useRef<HTMLElement | null>(null);
  const [copyStatus, setCopyStatus] = useState("");
  function clearText() { if (secretText.current) secretText.current.textContent = ""; }
  useLayoutEffect(() => {
    signal?.addEventListener("abort", clearText);
    return () => signal?.removeEventListener("abort", clearText);
  }, [signal]);

  return <Dialog open>
    <DialogContent showCloseButton={false}
      onOpenAutoFocus={event => {
        event.preventDefault();
        warning.current?.focus();
      }}
      onEscapeKeyDown={event => event.preventDefault()}
      onInteractOutside={event => event.preventDefault()}
      onCloseAutoFocus={event => {
        event.preventDefault();
        if (returnTo?.isConnected) returnTo.focus();
        else document.getElementById("main")?.focus();
      }}>
      <DialogHeader>
        <DialogTitle>Save your {value.label}</DialogTitle>
        <DialogDescription>{value.context}</DialogDescription>
      </DialogHeader>
      <p>{value.nextStep}</p>
      <p ref={warning} tabIndex={-1} className="rounded-sm bg-warning-surface p-3 text-warning">
        Copy this {value.label} now. It cannot be shown again after you close this dialog.
      </p>
      <code ref={element => {
        if (secretText.current) secretText.current.textContent = "";
        secretText.current = element;
        if (element) element.textContent = value.secret;
      }} tabIndex={0} className="block max-h-40 overflow-auto rounded-sm border bg-muted p-3 [overflow-wrap:anywhere]" />
      <p role="status">{copyStatus}</p>
      <DialogFooter>
        <Button variant="outline" onClick={async () => {
          if (signal?.aborted || !value.secret) return;
          try {
            await navigator.clipboard.writeText(value.secret);
            setCopyStatus("Copied.");
          } catch {
            setCopyStatus("Clipboard unavailable. Select and copy the credential.");
          }
        }}><Copy aria-hidden="true" /> Copy credential</Button>
        <Button onClick={() => {
          clearText();
          setCopyStatus("");
          warning.current?.focus();
          acknowledge();
        }}>I have copied it</Button>
      </DialogFooter>
    </DialogContent>
  </Dialog>;
}
