// FILE: SettingsHost.tsx
// Purpose: Lets a Settings page that a host keeps for itself (its provider accounts, its
//          connectors) show a connected host instead of this computer.
// Layer: Settings UI components
// Exports: SettingsHostPicker, SettingsHostScope

import { LOCAL_HOST_ID, type HostId } from "@saint/shared/hostId";
import { type ReactNode, useSyncExternalStore } from "react";

import { HostScope } from "~/hosts/hostScope";
import { hostStores, useRemoteHostIds } from "~/hosts/hostStores";
import { HostName } from "../HostName";
import { RemoteHostUnavailable } from "../RemoteHostOffline";
import { SelectItem } from "../ui/select";
import { SettingsSelectControl } from "./SettingControls";

/** Nothing until a host is connected: then this computer is the only choice. */
export function SettingsHostPicker(props: {
  hostId: HostId;
  onHostChange: (hostId: HostId) => void;
}) {
  const hostIds = useRemoteHostIds();
  if (hostIds.length === 0) return null;
  return (
    <SettingsSelectControl
      value={props.hostId}
      onValueChange={(hostId) => props.onHostChange(hostId as HostId)}
      ariaLabel="Computer these settings belong to"
      valueContent={<HostName hostId={props.hostId} />}
    >
      {[LOCAL_HOST_ID as HostId, ...hostIds].map((hostId) => (
        <SelectItem hideIndicator key={hostId} value={hostId}>
          <HostName hostId={hostId} />
        </SelectItem>
      ))}
    </SettingsSelectControl>
  );
}

/** Runs the page for a connected host, and says so when that host is out of reach. */
export function SettingsHostScope(props: { hostId: HostId; children: ReactNode }) {
  const { hostId } = props;
  const status = useSyncExternalStore(hostStores.subscribe, () => hostStores.status(hostId).status);
  if (status !== "live") {
    return (
      <RemoteHostUnavailable
        hostId={hostId}
        subject="settings page"
        connecting={status === "connecting"}
      />
    );
  }
  return (
    <HostScope key={hostId} hostId={hostId}>
      {props.children}
    </HostScope>
  );
}
