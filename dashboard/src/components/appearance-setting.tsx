import { Monitor, Moon, Sun } from "lucide-react";
import {
  parseAppearance,
  setAppearance,
  useAppearance,
  type Appearance,
} from "@/lib/appearance";
import { ToggleGroup, ToggleGroupItem } from "./ui/toggle-group";

const options: { value: Appearance; label: string; icon: typeof Sun }[] = [
  { value: "system", label: "System", icon: Monitor },
  { value: "light", label: "Light", icon: Sun },
  { value: "dark", label: "Dark", icon: Moon },
];

/** Applies at once with no Save step; the choice belongs to this browser, not the account. */
export function AppearanceSetting() {
  const appearance = useAppearance();
  return (
    <section aria-labelledby="appearance-heading" className="space-y-3">
      <div className="space-y-1.5 border-t pt-4">
        <h2 id="appearance-heading" className="text-sm font-semibold">
          Appearance
        </h2>
        <p
          id="appearance-description"
          className="max-w-prose text-ui text-muted-foreground"
        >
          Canaveral follows your device’s light or dark setting. Choose Light or
          Dark to keep one appearance in this browser, for example on a shared
          display.
        </p>
      </div>
      <ToggleGroup
        type="single"
        value={appearance}
        onValueChange={(value) => {
          if (value) setAppearance(parseAppearance(value));
        }}
        size="sm"
        spacing={0}
        aria-labelledby="appearance-heading"
        aria-describedby="appearance-description"
        className="max-w-full flex-wrap rounded-md border bg-muted p-0.5"
      >
        {options.map(({ value, label, icon: Icon }) => (
          <ToggleGroupItem
            key={value}
            value={value}
            className="px-2.5 text-muted-foreground data-[state=on]:bg-raised data-[state=on]:text-foreground data-[state=on]:shadow-xs"
          >
            <Icon aria-hidden="true" />
            {label}
          </ToggleGroupItem>
        ))}
      </ToggleGroup>
    </section>
  );
}
