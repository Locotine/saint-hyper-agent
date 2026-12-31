// FILE: uiSyncSidebarSettings.ts
// Purpose: Finds which synced workspace settings a device changed, so it sends only those and
//          never overwrites a value it has not heard about yet with its own default.
// Layer: Web sync engine
// Exports: changedSidebarSettings

/** The entries of `next` that differ from `previous`; null when none does. */
export function changedSidebarSettings<T extends object>(previous: T, next: T): Partial<T> | null {
  const changed: Partial<T> = {};
  let any = false;
  for (const key of Object.keys(next) as Array<keyof T>) {
    if (JSON.stringify(previous[key]) === JSON.stringify(next[key])) continue;
    changed[key] = next[key];
    any = true;
  }
  return any ? changed : null;
}
