// FILE: HostName.tsx
// Purpose: The name of a computer as the user knows it: a connected host's SSH alias, or this one.
// Layer: UI component
// Exports: HostName, THIS_COMPUTER_LABEL

import { LOCAL_HOST_ID, type HostId } from "@saint/shared/hostId";

import { useRemoteHostAlias } from "~/hooks/useRemoteSshState";

export const THIS_COMPUTER_LABEL = "This computer";

export function HostName({ hostId }: { hostId: HostId }) {
  const alias = useRemoteHostAlias(hostId);
  return <>{hostId === LOCAL_HOST_ID ? THIS_COMPUTER_LABEL : (alias ?? "Host")}</>;
}
