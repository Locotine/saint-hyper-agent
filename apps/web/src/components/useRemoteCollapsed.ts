// FILE: useRemoteCollapsed.ts
// Purpose: What is folded in the sidebar's remote lists, and how far each thread list is paged.
// Layer: Sidebar UI
// Exports: useRemoteCollapsed

import { Schema } from "effect";

import { useLocalStorage } from "~/hooks/useLocalStorage";

const COLLAPSED_STORAGE_KEY = "saint:sidebar:remote-collapsed";
const CollapsedKeys = Schema.Array(Schema.String);
const EXTRA_PAGES_STORAGE_KEY = "saint:sidebar:remote-extra-pages";
const ExtraPages = Schema.Record(Schema.String, Schema.Finite);

/** Collapsed host groups, projects and hubs, and each thread list's pages; both persist. */
export function useRemoteCollapsed() {
  const [collapsed, setCollapsed] = useLocalStorage(COLLAPSED_STORAGE_KEY, [], CollapsedKeys);
  const toggle = (key: string) =>
    setCollapsed((current) =>
      current.includes(key) ? current.filter((entry) => entry !== key) : [...current, key],
    );
  const [extraPages, setExtraPages] = useLocalStorage(EXTRA_PAGES_STORAGE_KEY, {}, ExtraPages);
  return {
    isCollapsed: (key: string) => collapsed.includes(key),
    toggle,
    /** "Show more" pages open in a project's thread list. */
    extraPages: (key: string) => extraPages[key] ?? 0,
    setExtraPages: (key: string, pages: number) =>
      setExtraPages((current) => ({ ...current, [key]: Math.max(0, pages) })),
  };
}
