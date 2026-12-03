// FILE: SidebarLazyHoverCard.tsx
// Purpose: Lazy-mount Tooltip and PreviewCard wrappers for sidebar rows so unhovered rows
//          skip building rich hover-card metadata and popups until hovered/opened, while
//          preserving exit animations via Base UI's `onOpenChangeComplete`.
// Layer: Sidebar UI primitive
// Exports: LazySidebarTooltip, LazySidebarPreviewCard

import { useState, type ReactNode } from "react";

import { PreviewCard } from "./ui/preview-card";
import { Tooltip } from "./ui/tooltip";

export function LazySidebarTooltip({
  children,
  renderPopup,
}: {
  readonly children: ReactNode;
  readonly renderPopup: () => ReactNode;
}) {
  const [mounted, setMounted] = useState(false);

  return (
    <Tooltip
      onOpenChange={(open) => {
        if (open) {
          setMounted(true);
        }
      }}
      onOpenChangeComplete={(open) => {
        if (!open) {
          setMounted(false);
        }
      }}
    >
      {children}
      {mounted ? renderPopup() : null}
    </Tooltip>
  );
}

export function LazySidebarPreviewCard({
  children,
  renderPopup,
}: {
  readonly children: ReactNode;
  readonly renderPopup: () => ReactNode;
}) {
  const [mounted, setMounted] = useState(false);

  return (
    <PreviewCard
      onOpenChange={(open) => {
        if (open) {
          setMounted(true);
        }
      }}
      onOpenChangeComplete={(open) => {
        if (!open) {
          setMounted(false);
        }
      }}
    >
      {children}
      {mounted ? renderPopup() : null}
    </PreviewCard>
  );
}
