// FILE: useNowMs.ts
// Purpose: Shared lightweight tick of the server's clock for live elapsed labels.
// Layer: Web hook
// Exports: useNowMs

import { useEffect, useState } from "react";
import { startVisibleInterval } from "../lib/visibleInterval";
import { serverNowMs } from "../lib/serverClock";

export function useNowMs(enabled: boolean, intervalMs = 1_000): number {
  const [nowMs, setNowMs] = useState(() => serverNowMs());

  useEffect(() => {
    if (!enabled) {
      return;
    }
    return startVisibleInterval(() => {
      setNowMs(serverNowMs());
    }, intervalMs);
  }, [enabled, intervalMs]);

  return nowMs;
}
