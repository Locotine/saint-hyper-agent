// FILE: RemoteHostOffline.tsx
// Purpose: What a page of a connected host shows while that host is out of reach: why nothing
//          loaded yet, or a note that the last loaded content is read-only.
// Layer: Shared web UI
// Exports: RemoteHostUnavailable, RemoteHostReadOnlyNote

import type { HostId } from "@saint/shared/hostId";

import { useRemoteHostAlias } from "~/hooks/useRemoteSshState";
import { Alert, AlertDescription } from "./ui/alert";
import { Empty, EmptyDescription, EmptyHeader, EmptyTitle } from "./ui/empty";

const RECONNECT_HINT = "Reconnect it in Settings → Remote hosts.";

type HostSubject = "chat" | "automation" | "settings page";

function useHostAlias(hostId: HostId): string {
  return useRemoteHostAlias(hostId) ?? "This host";
}

export function RemoteHostUnavailable(props: {
  hostId: HostId;
  subject: HostSubject;
  connecting: boolean;
}) {
  const alias = useHostAlias(props.hostId);
  return (
    <Empty className="flex-1">
      <EmptyHeader>
        <EmptyTitle>
          {props.connecting ? `Connecting to ${alias}…` : `${alias} is offline`}
        </EmptyTitle>
        <EmptyDescription>
          {props.connecting
            ? "Waiting for the remote host to finish connecting."
            : `This ${props.subject} has not loaded yet. ${RECONNECT_HINT}`}
        </EmptyDescription>
      </EmptyHeader>
    </Empty>
  );
}

export function RemoteHostReadOnlyNote(props: { hostId: HostId; subject: HostSubject }) {
  const alias = useHostAlias(props.hostId);
  return (
    <Alert variant="warning" size="sm" className="m-2 w-auto">
      <AlertDescription>{`${alias} is offline, so this ${props.subject} is read-only. ${RECONNECT_HINT}`}</AlertDescription>
    </Alert>
  );
}
