import { useQueryClient } from "@tanstack/react-query";
import { createFileRoute } from "@tanstack/react-router";
import { useState } from "react";

import {
  NewAutomationDialog,
  useCanCreateAutomation,
} from "~/components/automation/NewAutomationDialog";
import { CHAT_BACKGROUND_CLASS_NAME } from "~/components/chat/composerPickerStyles";
import { Button } from "~/components/ui/button";
import { AllAutomationSections } from "~/components/RailAutomationsPanel";
import { RouteInsetSurface } from "~/components/RouteInsetSurface";
import { RouteSurfaceHeader } from "~/components/RouteSurface";
import { useIsMobile } from "~/hooks/useMediaQuery";
import { CentralIcon } from "~/lib/central-icons";
import { ClockIcon } from "~/lib/icons";
import { cn } from "~/lib/utils";
import { useRailShellStore } from "~/railShellStore";
import { automationQueryKey } from "./-automations.shared";

export const Route = createFileRoute("/_chat/automations/")({
  component: AutomationsRouteView,
});

// The Automations panel lists every automation, so this page is the "pick one or create
// one" landing instead of a second copy of the list. A phone has the panel only inside the
// drawer, which closes on navigation, so there the page is the list.
function AutomationsRouteView() {
  const queryClient = useQueryClient();
  const canCreate = useCanCreateAutomation();
  const isMobile = useIsMobile();
  const [pageDialogOpen, setPageDialogOpen] = useState(false);
  // Search and the drawer's panel ask for the dialog too; on a phone only the page can show it.
  const panelDialogOpen = useRailShellStore((store) => store.automationCreateOpen) && isMobile;
  const setPanelDialogOpen = useRailShellStore((store) => store.setAutomationCreateOpen);
  const setDialogOpen = (open: boolean) => {
    setPageDialogOpen(open);
    if (!open && isMobile) setPanelDialogOpen(false);
  };

  const openCreateDialog = () => setDialogOpen(true);

  return (
    <RouteInsetSurface>
      <div
        className={cn(
          "flex min-h-0 min-w-0 flex-1 flex-col overflow-hidden",
          CHAT_BACKGROUND_CLASS_NAME,
        )}
      >
        <RouteSurfaceHeader>
          <div className="min-w-0 flex-1" />
          <div className="flex shrink-0 items-center gap-1 [-webkit-app-region:no-drag]">
            <Button
              type="button"
              size="icon-sm"
              variant="ghost"
              aria-label="Refresh"
              title="Refresh"
              // Connected hosts' lists share this key's start, so they are read again too.
              onClick={() => void queryClient.invalidateQueries({ queryKey: automationQueryKey })}
            >
              <CentralIcon name="arrow-rotate-clockwise" className="size-4" />
            </Button>
          </div>
        </RouteSurfaceHeader>

        {isMobile ? (
          <div className="flex min-h-0 flex-1 flex-col overflow-y-auto px-3 py-4">
            <div className="flex items-center justify-between gap-2 px-2 pb-3">
              <h1 className="text-ui-lg font-medium text-foreground">Automations</h1>
              <Button type="button" size="sm" onClick={openCreateDialog} disabled={!canCreate}>
                New automation
              </Button>
            </div>
            <div className="flex flex-col gap-2">
              <AllAutomationSections />
            </div>
          </div>
        ) : (
          <main className="flex min-h-0 flex-1 flex-col items-center justify-center gap-1 px-6 pb-16 text-center">
            <ClockIcon className="mb-3 size-8 text-muted-foreground" />
            <p className="text-ui-lg font-medium text-foreground">Automations</p>
            <p className="max-w-xs text-ui leading-snug text-muted-foreground">
              Pick an automation in the panel to see its runs, or schedule a new one.
            </p>
            <Button
              type="button"
              size="sm"
              className="mt-4"
              onClick={openCreateDialog}
              disabled={!canCreate}
            >
              New automation
            </Button>
          </main>
        )}
      </div>

      <NewAutomationDialog open={pageDialogOpen || panelDialogOpen} onOpenChange={setDialogOpen} />
    </RouteInsetSurface>
  );
}
