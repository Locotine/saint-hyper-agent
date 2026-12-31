// FILE: RailAutomationsPanel.tsx
// Purpose: The rail layout's Automations panel: title, "New automation", and every automation
//          (active, then paused; this computer's first, then each connected host's) as compact
//          rows that open its detail page in the content area.
// Layer: App shell panel (rendered by ThreadSidebar while the Automations section is active)
// Depends on: the shared automation list pieces and create dialog (routes/-automations.list).

import type { AutomationDefinition } from "@saint/contracts";
import { LOCAL_HOST_ID } from "@saint/shared/hostId";
import { useNavigate, useParams, useSearch } from "@tanstack/react-router";

import { useHostAutomationEvents } from "~/hooks/useHostAutomations";
import { useRemoteHostAlias } from "~/hooks/useRemoteSshState";
import { HostScope, useHostId } from "~/hosts/hostScope";
import { useRemoteHostIds } from "~/hosts/hostStores";
import { CentralIcon } from "~/lib/central-icons";
import { AddPlusIcon } from "~/lib/icons";
import { cn } from "~/lib/utils";
import {
  AutomationListRow,
  automationRowSubtitle,
  hasUnreadResult,
  useAutomationListClock,
} from "~/routes/-automations.list";
import { automationListRowIcon, useAutomations } from "~/routes/-automations.shared";
import { SIDEBAR_SECTION_LABEL_CLASS_NAME } from "~/sidebarRowStyles";
import { NewAutomationDialog, useCanCreateAutomation } from "./automation/NewAutomationDialog";
import { SidebarPanelTitle } from "./SidebarPanelTitle";
import { SidebarPrimaryAction } from "./SidebarPrimaryAction";
import { SidebarGroup, SidebarMenu, useOptionalSidebar } from "./ui/sidebar";

export function RailAutomationsPanel({
  createOpen,
  onCreateOpenChange,
}: {
  createOpen: boolean;
  onCreateOpenChange: (open: boolean) => void;
}) {
  const navigate = useNavigate();
  const sidebar = useOptionalSidebar();
  const canCreate = useCanCreateAutomation();

  return (
    <>
      <SidebarPanelTitle title="Automations" showMobileClose />
      <SidebarGroup className="px-1.5 pt-1 pb-1.5">
        <SidebarMenu className="gap-0.5">
          <SidebarPrimaryAction
            icon={AddPlusIcon}
            label="New automation"
            disabled={!canCreate}
            onClick={() => {
              onCreateOpenChange(true);
              if (!sidebar?.isMobile) return;
              // The drawer closes with the panel in it, so the Automations page shows the dialog.
              void navigate({ to: "/automations" });
              sidebar.setOpenMobile(false);
            }}
          />
        </SidebarMenu>
      </SidebarGroup>
      <SidebarGroup className="gap-2 px-1.5 py-1.5">
        <AllAutomationSections />
      </SidebarGroup>
      {sidebar?.isMobile ? null : (
        <NewAutomationDialog open={createOpen} onOpenChange={onCreateOpenChange} />
      )}
    </>
  );
}

/** Every computer's automations; the caller's box holds nothing else, for the empty line. */
export function AllAutomationSections() {
  const remoteHostIds = useRemoteHostIds();
  return (
    <>
      <AutomationSections />
      {remoteHostIds.map((hostId) => (
        <HostScope key={hostId} hostId={hostId}>
          <HostAutomationSections />
        </HostScope>
      ))}
      {/* Shown only while no computer has a row or a loading line of its own. */}
      <div className="hidden px-2 pt-4 text-center text-ui text-muted-foreground/58 only:block">
        No automations yet
      </div>
    </>
  );
}

/** A host pushes its automation changes only to a client that listens, so the panel does. */
function HostAutomationSections() {
  const hostId = useHostId();
  useHostAutomationEvents(hostId);
  return <AutomationSections />;
}

/** The automations of the computer this renders for; nothing when it has none. */
function AutomationSections() {
  const navigate = useNavigate();
  const sidebar = useOptionalSidebar();
  const hostId = useHostId();
  const hostAlias = useRemoteHostAlias(hostId);
  const openAutomationId = useParams({
    strict: false,
    select: (params) => (typeof params.automationId === "string" ? params.automationId : null),
  });
  const openHostId = useSearch({
    strict: false,
    select: (search) => ("host" in search && search.host ? search.host : LOCAL_HOST_ID),
  });
  const { data, isLoading, runsByAutomationId } = useAutomations();
  const now = useAutomationListClock();

  const active = data.definitions.filter((definition) => definition.enabled);
  const paused = data.definitions.filter((definition) => !definition.enabled);

  const renderRow = (definition: AutomationDefinition) => {
    const latestRun = runsByAutomationId.get(definition.id)?.[0] ?? null;
    const icon = automationListRowIcon(definition, latestRun);
    return (
      <AutomationListRow
        key={definition.id}
        density="panel"
        active={openAutomationId === definition.id && openHostId === hostId}
        dimmed={!definition.enabled}
        onClick={() => {
          void navigate({
            to: "/automations/$automationId",
            params: { automationId: definition.id },
            ...(hostId === LOCAL_HOST_ID ? {} : { search: { host: hostId } }),
          });
          if (sidebar?.isMobile) {
            sidebar.setOpenMobile(false);
          }
        }}
        leading={<CentralIcon name={icon.name} className={icon.className} />}
        title={definition.name}
        detail={automationRowSubtitle(definition, latestRun, now)}
        meta={
          hasUnreadResult(latestRun) ? (
            <span
              aria-label="New result"
              className="block size-1.5 rounded-full bg-[var(--color-text-accent)]"
            />
          ) : undefined
        }
      />
    );
  };

  const renderSection = (label: string, definitions: readonly AutomationDefinition[]) =>
    definitions.length === 0 ? null : (
      <section className="flex flex-col">
        <div className={cn("flex h-7 items-center px-2", SIDEBAR_SECTION_LABEL_CLASS_NAME)}>
          <span className="min-w-0 truncate">
            {hostId === LOCAL_HOST_ID ? label : `${label} on ${hostAlias ?? "host"}`}
          </span>
        </div>
        <div className="flex flex-col gap-0.5">{definitions.map(renderRow)}</div>
      </section>
    );

  // A host that cannot be read right now adds no line of its own; its sidebar row says why.
  if (isLoading && hostId === LOCAL_HOST_ID) {
    return (
      <div className="px-2 pt-4 text-center text-ui text-muted-foreground/58">
        Loading automations...
      </div>
    );
  }
  return (
    <>
      {renderSection("Active", active)}
      {renderSection("Paused", paused)}
    </>
  );
}
