// FILE: serverClock.ts
// Purpose: The time on the computer that runs Saint. A phone's clock can be minutes off, and what
//          it stamps or counts would not fit the times the server writes.
// Layer: Web utility
// Exports: noteServerTime, serverNowMs, serverNowIso

/** Below this the difference is the way the message took, not the clock. */
const SAME_CLOCK_MS = 1_000;

let aheadMs = 0;

/** Called with the time the server sends at every connection. */
export function noteServerTime(iso: string): void {
  const difference = Date.parse(iso) - Date.now();
  if (Number.isFinite(difference)) {
    aheadMs = Math.abs(difference) < SAME_CLOCK_MS ? 0 : difference;
  }
}

export function serverNowMs(): number {
  return Date.now() + aheadMs;
}

export function serverNowIso(): string {
  return new Date(serverNowMs()).toISOString();
}
