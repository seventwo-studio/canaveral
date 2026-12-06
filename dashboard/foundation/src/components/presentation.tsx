import { useState } from "react";
import { Button } from "./ui/button";

const dates = new Intl.DateTimeFormat("en-GB", { dateStyle: "medium", timeStyle: "short" });

export function DateTime({ seconds }: { seconds: number }) {
  const date = new Date(seconds * 1000);
  return <time dateTime={date.toISOString()} title={date.toISOString()}>{dates.format(date)}</time>;
}

export function bytes(value: number) {
  const format = new Intl.NumberFormat("en-GB", { maximumFractionDigits: 1 });
  if (value >= 1e9) return `${format.format(value / 1e9)} GB`;
  if (value >= 1e6) return `${format.format(value / 1e6)} MB`;
  if (value >= 1e3) return `${format.format(value / 1e3)} KB`;
  return `${format.format(value)} B`;
}

export const enumLabel = (label: string) => label.charAt(0).toUpperCase() + label.slice(1);
export const normaliseName = (name: string) => name.trim().toLowerCase();
export const shortId = (id: string) => id.slice(0, 8);
export const personLabel = (name: string, membershipId: string, showSuffix: boolean) =>
  showSuffix ? `${name} · ${shortId(membershipId)}` : name;

export function CopyId({ value, label, showValue = true }: { value: string; label: string; showValue?: boolean }) {
  const [status, setStatus] = useState("");
  const [showFallback, setShowFallback] = useState(false);
  return <div className="flex min-w-0 flex-wrap items-center gap-2">
    {(showValue || showFallback) && <code className="text-xs text-muted-foreground">{value}</code>}
    <Button size="sm" variant="outline" aria-label={`Copy ${label.charAt(0).toLowerCase() + label.slice(1)}`} onClick={async () => {
      try {
        await navigator.clipboard.writeText(value);
        setStatus("Copied.");
      } catch {
        setShowFallback(true);
        setStatus("Select the ID text to copy it.");
      }
    }}>Copy</Button>
    <span role="status" className={status ? "text-xs" : "sr-only"}>{status}</span>
  </div>;
}
