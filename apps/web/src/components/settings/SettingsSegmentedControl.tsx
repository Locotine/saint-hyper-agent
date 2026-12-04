// FILE: SettingsSegmentedControl.tsx
// Purpose: Inline row of radio buttons for a handful of mutually exclusive options. Lives
//          apart from SettingControls so surfaces outside Settings (the app rail, transcript
//          cards) can use it without loading the Settings panel primitives.
// Layer: Settings UI primitive

import { Button } from "~/components/ui/button";
import { useRadioGroupKeyboardNav } from "~/hooks/useRadioGroupKeyboardNav";
import { cn } from "~/lib/utils";
import { SETTINGS_CONTROL_RADIUS_CLASS_NAME } from "~/settingsPanelStyles";

export type SettingsSegmentedOption<T extends string> = {
  value: T;
  label: string;
};

/** Inline row of toggle buttons used in place of a select when there are only a
 *  handful of mutually exclusive options (e.g. UI density, follow-up behavior).
 *  The active option reads as a filled pill; the rest stay quiet until hovered. */
export function SettingsSegmentedControl<T extends string>({
  value,
  onValueChange,
  options,
  ariaLabel,
}: {
  value: T;
  onValueChange: (value: T) => void;
  options: readonly SettingsSegmentedOption<T>[];
  ariaLabel: string;
}) {
  const radioItemProps = useRadioGroupKeyboardNav({
    values: options.map((option) => option.value),
    value,
    onValueChange,
  });
  return (
    <div
      role="radiogroup"
      aria-label={ariaLabel}
      className="inline-flex w-full items-center gap-1 sm:w-auto"
    >
      {options.map((option) => {
        const isActive = option.value === value;
        return (
          <Button
            key={option.value}
            role="radio"
            aria-checked={isActive}
            size="sm"
            variant={isActive ? "secondary" : "ghost"}
            className={cn(
              SETTINGS_CONTROL_RADIUS_CLASS_NAME,
              "flex-1 sm:flex-none",
              !isActive && "text-muted-foreground",
            )}
            onClick={() => onValueChange(option.value)}
            {...radioItemProps(option.value)}
          >
            {option.label}
          </Button>
        );
      })}
    </div>
  );
}
