// FILE: NewAutomationDialog.tsx
// Purpose: "New automation" for the Automations page and the rail panel: its project menu lists
//          this computer's projects and each connected host's, and the automation is created on
//          the computer that owns the chosen project.
// Layer: Automation UI component
// Exports: NewAutomationDialog, useCanCreateAutomation

import { LOCAL_HOST_ID, type HostId } from "@saint/shared/hostId";
import { useMemo, useState, useSyncExternalStore } from "react";

import { HostScope } from "~/hosts/hostScope";
import { hostStores, useAllHostProjects } from "~/hosts/hostStores";
import { AutomationCreateDialog } from "~/routes/-automations.list";
import { useAutomations, type AutomationProjectGroup } from "~/routes/-automations.shared";

const liveHostIdsKey = () =>
  hostStores
    .hostIds()
    .filter((hostId) => hostId === LOCAL_HOST_ID || hostStores.status(hostId).status === "live")
    .join("|");

/** Projects an automation can be created in right now, by computer; empty ones are left out. */
function useAutomationProjectGroups(): readonly AutomationProjectGroup[] {
  const rows = useAllHostProjects();
  const liveHostIds = useSyncExternalStore(hostStores.subscribe, liveHostIdsKey);
  return useMemo(
    () =>
      (liveHostIds.split("|") as HostId[]).flatMap((hostId) => {
        const projects = rows.filter((row) => row.hostId === hostId).map((row) => row.project);
        return projects.length > 0 ? [{ hostId, projects }] : [];
      }),
    [liveHostIds, rows],
  );
}

/** Whether this computer or a connected host has a project to run an automation in. */
export function useCanCreateAutomation(): boolean {
  return useAutomationProjectGroups().length > 0;
}

export function NewAutomationDialog(props: {
  readonly open: boolean;
  readonly onOpenChange: (open: boolean) => void;
}) {
  const projectGroups = useAutomationProjectGroups();
  const [hostId, setHostId] = useState<HostId>(LOCAL_HOST_ID);
  // Every open starts on this computer, or on the first host when this one has no project.
  const [wasOpen, setWasOpen] = useState(props.open);
  if (props.open !== wasOpen) {
    setWasOpen(props.open);
    if (props.open) setHostId(projectGroups[0]?.hostId ?? LOCAL_HOST_ID);
  }
  return (
    <HostScope hostId={hostId}>
      <NewAutomationForm {...props} projectGroups={projectGroups} onHostChange={setHostId} />
    </HostScope>
  );
}

function NewAutomationForm(props: {
  readonly open: boolean;
  readonly onOpenChange: (open: boolean) => void;
  readonly projectGroups: readonly AutomationProjectGroup[];
  readonly onHostChange: (hostId: HostId) => void;
}) {
  const { createMutation } = useAutomations();
  return (
    <AutomationCreateDialog
      open={props.open}
      onOpenChange={props.onOpenChange}
      projectGroups={props.projectGroups}
      onHostChange={props.onHostChange}
      createAutomation={(input, onCreated) =>
        createMutation.mutate(input, { onSuccess: onCreated })
      }
      busy={createMutation.isPending}
    />
  );
}
