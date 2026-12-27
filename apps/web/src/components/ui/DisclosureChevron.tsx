// FILE: DisclosureChevron.tsx
// Purpose: Shared rotating chevron used by collapsible headers across chat and sidebar surfaces.
// Layer: UI primitive
// Exports: DisclosureChevron

import { ChevronDownIcon, ChevronRightIcon } from "~/lib/icons";
import {
  DISCLOSURE_CHEVRON_MOTION_CLASS,
  disclosureChevronClassName,
} from "~/lib/disclosureMotion";
import { cn } from "~/lib/utils";

export function DisclosureChevron(props: {
  open: boolean;
  /** Where it points while closed; `down` suits a trailing chevron after a "Show more" label. */
  direction?: "right" | "down";
  className?: string | undefined;
}) {
  const { open, className } = props;

  if (props.direction === "down") {
    return (
      <ChevronDownIcon
        aria-hidden="true"
        className={cn(DISCLOSURE_CHEVRON_MOTION_CLASS, open && "rotate-180", className)}
      />
    );
  }

  return (
    <ChevronRightIcon
      aria-hidden="true"
      className={cn(disclosureChevronClassName(open), className)}
    />
  );
}
