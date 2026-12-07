// FILE: settingsNavigation.ts
// Purpose: Share the settings topic taxonomy between the main sidebar and the settings screen.
// Layer: Route/UI support
// Exports: section ids, nav items, and search normalization helper

import { MCP_CONNECTORS_BETA_FEATURE, REMOTE_SSH_BETA_FEATURE } from "@saint/shared/betaFeatures";

import { isBetaFeatureOn } from "~/betaFeatures";
import { KEYBINDINGS_ICON_NAME } from "~/lib/icons";
import { useSyncExternalStore } from "react";
import { remoteSshBridge } from "./lib/devLoopbackHosts";
import { subscribeLanRelayRemoteSshAvailability } from "./lib/lanRelayRemoteSshBridge";

export const SETTINGS_SECTION_IDS = [
  "general",
  "profile",
  "appearance",
  "notifications",
  "behavior",
  "appsnap",
  "computer",
  "shortcuts",
  "worktrees",
  "archived",
  "models",
  "providers",
  "skills",
  "usage",
  "connectors",
  "integrations",
  "remote-hosts",
  "updates",
  "advanced",
] as const;

export type SettingsSectionId = (typeof SETTINGS_SECTION_IDS)[number];
export type SettingsNavGroupId = "personal" | "integrations" | "coding" | "system" | "archived";

/**
 * Deep-link scroll targets inside settings panels. Each id is shared by its DOM owner and callers
 * that navigate with `?target=…`; the settings route resolves every target after the active panel
 * mounts.
 */
export const SETTINGS_TARGETS = {
  providerUpdates: "provider-updates",
  providerInstalls: "provider-installs",
  environmentPanel: "environment-panel",
} as const;

export type SettingsNavItem = {
  id: SettingsSectionId;
  group: SettingsNavGroupId;
  label: string;
  description: string;
  /** Basename of a SVG under `/central-icons-reversed`. */
  icon: string;
  eyebrow: string;
  /**
   * Maturity label shown beside the section name, in the sidebar and on the
   * panel's own heading. Absent for a settled feature; one source so the two
   * places can never disagree about what is still in beta.
   */
  badge?: string;
};

export const SETTINGS_NAV_GROUPS: ReadonlyArray<{
  id: SettingsNavGroupId;
  label: string;
}> = [
  { id: "personal", label: "Personal" },
  { id: "integrations", label: "Integrations" },
  { id: "coding", label: "Coding" },
  { id: "system", label: "System" },
  { id: "archived", label: "Archived" },
] as const;

/** Sections that exist only where their Beta-only feature is on. */
const SETTINGS_SECTION_BETA_FEATURES: Partial<Record<SettingsSectionId, string>> = {
  connectors: MCP_CONNECTORS_BETA_FEATURE,
  "remote-hosts": REMOTE_SSH_BETA_FEATURE,
};

/**
 * Remote hosts run in the desktop main process, whose preload exposes them only
 * in the local app window of a build that ships them.
 */
function hasRemoteSshBridge(): boolean {
  return Boolean(remoteSshBridge());
}

/** The app updater lives in the desktop main process; browsers have no bridge for it. */
function hasDesktopUpdaterBridge(): boolean {
  return (
    typeof window !== "undefined" && typeof window.desktopBridge?.getUpdateState === "function"
  );
}

/**
 * False for a Beta-only section on Stable, or a desktop-only section in a browser:
 * no nav entry, search result, or deep link.
 */
export function isSettingsSectionAvailable(
  section: SettingsSectionId,
  isOn: (feature: string) => boolean = isBetaFeatureOn,
  hasDesktopRemoteSsh: () => boolean = hasRemoteSshBridge,
  hasDesktopUpdater: () => boolean = hasDesktopUpdaterBridge,
): boolean {
  if (section === "remote-hosts" && !hasDesktopRemoteSsh()) return false;
  if (section === "updates" && !hasDesktopUpdater()) return false;
  const feature = SETTINGS_SECTION_BETA_FEATURES[section];
  return feature === undefined || isOn(feature);
}

const ALL_SETTINGS_NAV_ITEMS: readonly SettingsNavItem[] = [
  {
    id: "general",
    group: "personal",
    label: "General",
    description: "Choose defaults for new chats, navigation, and the Environment panel.",
    icon: "settings-gear-4",
    eyebrow: "Workflow defaults",
  },
  {
    id: "profile",
    group: "personal",
    label: "Profile",
    description: "Your local activity, streaks, and a shareable stats card.",
    icon: "user",
    eyebrow: "Your stats",
  },
  {
    id: "appearance",
    group: "personal",
    label: "Appearance",
    description: "Customize the theme, typography, density, and time format.",
    icon: "color-palette",
    eyebrow: "Visual language",
  },
  {
    id: "notifications",
    group: "personal",
    label: "Notifications",
    description: "Choose how Saint tells you when work finishes or needs attention.",
    icon: "bell",
    eyebrow: "Alerts",
  },
  {
    id: "behavior",
    group: "personal",
    label: "Chat behavior",
    description: "Control live responses, follow-ups, review defaults, and safety confirmations.",
    icon: "settings-slider-hor",
    eyebrow: "Interaction rules",
  },
  {
    id: "shortcuts",
    group: "personal",
    label: "Keybindings",
    description: "Change, add, or remove the shortcut for every Saint command.",
    icon: KEYBINDINGS_ICON_NAME,
    eyebrow: "Key bindings",
  },
  {
    id: "usage",
    group: "personal",
    label: "Usage & limits",
    description: "See remaining quota and credits for every signed-in provider.",
    icon: "gauge",
    eyebrow: "Provider limits",
  },
  {
    id: "appsnap",
    group: "integrations",
    label: "AppSnap",
    description: "Capture another app's frontmost window directly into a task.",
    icon: "screen-capture",
    eyebrow: "Screen capture",
  },
  {
    id: "computer",
    group: "integrations",
    label: "Computer use",
    description: "Let agents see and control this computer's desktop, and check backend status.",
    icon: "computer-use",
    eyebrow: "Desktop control",
    badge: "Beta",
  },
  {
    id: "connectors",
    group: "integrations",
    label: "Connectors",
    description: "Sign in to Supabase, Linear, Notion, and other services your agents can use.",
    icon: "connectors-1",
    eyebrow: "Remote MCP servers",
  },
  {
    id: "integrations",
    group: "integrations",
    label: "MCP connections",
    description: "Give Codex, Claude, and other local agents scoped access to Saint tasks.",
    icon: "plugin-1",
    eyebrow: "External agents",
  },
  {
    id: "remote-hosts",
    group: "integrations",
    label: "Remote hosts",
    description: "Run Saint on another machine over SSH and use it from the sidebar.",
    icon: "server",
    eyebrow: "SSH remotes",
  },
  {
    id: "providers",
    group: "coding",
    label: "Agent providers",
    description: "Choose visible coding agents and manage their installed CLI tools.",
    icon: "puzzle",
    eyebrow: "Coding agents",
  },
  {
    id: "models",
    group: "coding",
    label: "Models & writing",
    description:
      "Choose the source control writing style, Git writing model, and custom model slugs.",
    icon: "brain",
    eyebrow: "Model configuration",
  },
  {
    id: "skills",
    group: "coding",
    label: "Agent skills",
    description: "Review reusable workflows discovered across all configured providers.",
    icon: "building-blocks",
    eyebrow: "Reusable workflows",
  },
  {
    id: "worktrees",
    group: "coding",
    label: "Managed worktrees",
    description: "Review and clean up isolated workspaces created by Saint.",
    icon: "branch-simple",
    eyebrow: "Workspace management",
  },
  {
    id: "updates",
    group: "system",
    label: "Updates",
    description: "Check for new versions of Saint and read the release notes.",
    icon: "cloud-download",
    eyebrow: "App updates",
  },
  {
    id: "advanced",
    group: "system",
    label: "System tools",
    description: "Manage sessions, recovery tools, low-level keybindings, and version details.",
    icon: "toolbox",
    eyebrow: "System tools",
  },
  {
    id: "archived",
    group: "archived",
    label: "Archived threads",
    description: "Find, restore, and clean up archived or inactive threads.",
    icon: "archive",
    eyebrow: "Thread management",
  },
] as const;

export const ALL_SETTINGS_NAV_ITEMS_LIST: readonly SettingsNavItem[] = ALL_SETTINGS_NAV_ITEMS;

export const SETTINGS_NAV_ITEMS: readonly SettingsNavItem[] = ALL_SETTINGS_NAV_ITEMS.filter(
  (item) => isSettingsSectionAvailable(item.id),
);

let cachedSettingsNavKey: string | null = null;
let cachedSettingsNavItems: readonly SettingsNavItem[] = SETTINGS_NAV_ITEMS;

export function getSettingsNavItems(): readonly SettingsNavItem[] {
  const key = `${hasRemoteSshBridge() ? 1 : 0}:${hasDesktopUpdaterBridge() ? 1 : 0}`;
  if (cachedSettingsNavKey === key) return cachedSettingsNavItems;
  cachedSettingsNavKey = key;
  cachedSettingsNavItems = ALL_SETTINGS_NAV_ITEMS.filter((item) =>
    isSettingsSectionAvailable(item.id),
  );
  return cachedSettingsNavItems;
}

export function useSettingsNavItems(): readonly SettingsNavItem[] {
  return useSyncExternalStore(
    subscribeLanRelayRemoteSshAvailability,
    getSettingsNavItems,
    () => SETTINGS_NAV_ITEMS,
  );
}

/**
 * Stable DOM id for a settings row, derived from its (string) title. Shared by the row that
 * renders the anchor and by the search index that deep-links to it via `?target=…`, so the
 * two can't drift. Panels stay mounted and render null while inactive, so the slug only needs
 * to be unique within a section.
 */
export function settingRowAnchorId(title: string): string {
  const slug = title
    .toLowerCase()
    .replace(/[^a-z0-9]+/g, "-")
    .replace(/^-+|-+$/g, "");
  return `setting-${slug}`;
}

export function normalizeSettingsSection(value: unknown): SettingsSectionId {
  if (typeof value !== "string") {
    return "general";
  }
  return (
    SETTINGS_SECTION_IDS.find(
      (candidate) => candidate === value && isSettingsSectionAvailable(candidate),
    ) ?? "general"
  );
}
