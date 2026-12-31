// FILE: uiSync.ts
// Purpose: Cross-device N-way real-time workspace UI sync & presence schemas.
// Layer: Shared cross-process contracts (no runtime orchestration).

import { Schema } from "effect";

export const UI_SYNC_WS_METHODS = {
  getSnapshot: "uiSync.getSnapshot",
  applyOps: "uiSync.applyOps",
  seedIfEmpty: "uiSync.seedIfEmpty",
  updatePresence: "uiSync.updatePresence",
  subscribe: "uiSync.subscribe",
} as const;

export const UI_SYNC_WS_CHANNELS = {
  event: "uiSync.event",
} as const;

export const UiSyncDraftPromptEntry = Schema.Struct({
  text: Schema.String,
  updatedAt: Schema.String,
  editorClientId: Schema.String,
});
export type UiSyncDraftPromptEntry = typeof UiSyncDraftPromptEntry.Type;

export const UiSyncDraftThreadEntry = Schema.Struct({
  projectId: Schema.String,
  createdAt: Schema.String,
  envMode: Schema.String,
  branch: Schema.NullOr(Schema.String),
  worktreePath: Schema.NullOr(Schema.String),
  title: Schema.optional(Schema.NullOr(Schema.String)),
});
export type UiSyncDraftThreadEntry = typeof UiSyncDraftThreadEntry.Type;

export const UiSyncQueuedTurnEntry = Schema.Struct({
  id: Schema.String,
  text: Schema.String,
  createdAt: Schema.String,
  ownerClientId: Schema.String,
});
export type UiSyncQueuedTurnEntry = typeof UiSyncQueuedTurnEntry.Type;

export const UiSyncProjectsState = Schema.Struct({
  expandedProjectCwds: Schema.Array(Schema.String),
  projectOrderCwds: Schema.Array(Schema.String),
  projectNamesByCwd: Schema.Record(Schema.String, Schema.String),
  projectAppearanceByCwd: Schema.Record(Schema.String, Schema.Unknown),
  remoteCollapsedKeys: Schema.Array(Schema.String),
});
export type UiSyncProjectsState = typeof UiSyncProjectsState.Type;

export const UiSyncThreadsState = Schema.Struct({
  nestedOpenThreadIds: Schema.Array(Schema.String),
  pinnedProjectIds: Schema.Array(Schema.String),
  pinnedThreadIds: Schema.Array(Schema.String),
  pinnedProjectAgentIds: Schema.Array(Schema.String),
  lastVisitedAtByThreadId: Schema.Record(Schema.String, Schema.String),
  dismissedThreadStatusKeyByThreadId: Schema.Record(Schema.String, Schema.String),
  projectThreadListExtraPagesByCwd: Schema.Record(Schema.String, Schema.Finite),
  chatSectionExpanded: Schema.Boolean,
  chatThreadListExtraPages: Schema.Finite,
});
export type UiSyncThreadsState = typeof UiSyncThreadsState.Type;

export const UiSyncSidebarState = Schema.Struct({
  showAutomationRunThreads: Schema.Boolean,
  showChatsSection: Schema.Boolean,
  showGroupsSection: Schema.Boolean,
  sidebarProjectSortOrder: Schema.Literals(["updated_at", "created_at", "manual"]),
  sidebarThreadSortOrder: Schema.Literals(["updated_at", "created_at"]),
  sidebarThreadAttentionFirst: Schema.Boolean,
  activityViewEnabled: Schema.Boolean,
  activityScope: Schema.NullOr(Schema.String),
  activityGroupMode: Schema.Literals(["time", "project"]),
  activeSpaceId: Schema.NullOr(Schema.String),
  railItemOrder: Schema.Array(Schema.String),
  hiddenRailItems: Schema.Array(Schema.String),
  railShortcuts: Schema.Array(Schema.String),
  /** Absent in states written before it was synced. */
  learnAutomationIds: Schema.optional(Schema.Array(Schema.String)),
});
export type UiSyncSidebarState = typeof UiSyncSidebarState.Type;

export const UiSyncAppearanceState = Schema.Struct({
  themeMode: Schema.NullOr(Schema.Literals(["system", "light", "dark"])),
  themePackId: Schema.NullOr(Schema.String),
});
export type UiSyncAppearanceState = typeof UiSyncAppearanceState.Type;

export const UiSyncDraftsState = Schema.Struct({
  draftPromptByThreadId: Schema.Record(Schema.String, UiSyncDraftPromptEntry),
  draftThreadsByThreadId: Schema.Record(Schema.String, UiSyncDraftThreadEntry),
  queuedTurnsByThreadId: Schema.Record(Schema.String, Schema.Array(UiSyncQueuedTurnEntry)),
});
export type UiSyncDraftsState = typeof UiSyncDraftsState.Type;

export const UiSyncState = Schema.Struct({
  version: Schema.Literal(1),
  seeded: Schema.Boolean,
  revision: Schema.Finite,
  updatedAt: Schema.String,
  projects: UiSyncProjectsState,
  threads: UiSyncThreadsState,
  sidebar: UiSyncSidebarState,
  appearance: UiSyncAppearanceState,
  drafts: UiSyncDraftsState,
});
export type UiSyncState = typeof UiSyncState.Type;

export const DEFAULT_UI_SYNC_STATE: UiSyncState = {
  version: 1,
  seeded: false,
  revision: 0,
  updatedAt: "",
  projects: {
    expandedProjectCwds: [],
    projectOrderCwds: [],
    projectNamesByCwd: {},
    projectAppearanceByCwd: {},
    remoteCollapsedKeys: [],
  },
  threads: {
    nestedOpenThreadIds: [],
    pinnedProjectIds: [],
    pinnedThreadIds: [],
    pinnedProjectAgentIds: [],
    lastVisitedAtByThreadId: {},
    dismissedThreadStatusKeyByThreadId: {},
    projectThreadListExtraPagesByCwd: {},
    chatSectionExpanded: false,
    chatThreadListExtraPages: 0,
  },
  sidebar: {
    showAutomationRunThreads: false,
    showChatsSection: true,
    showGroupsSection: true,
    sidebarProjectSortOrder: "manual",
    sidebarThreadSortOrder: "created_at",
    sidebarThreadAttentionFirst: false,
    activityViewEnabled: false,
    activityScope: null,
    activityGroupMode: "time",
    activeSpaceId: null,
    railItemOrder: [],
    hiddenRailItems: [],
    railShortcuts: [],
  },
  appearance: {
    themeMode: null,
    themePackId: null,
  },
  drafts: {
    draftPromptByThreadId: {},
    draftThreadsByThreadId: {},
    queuedTurnsByThreadId: {},
  },
};

// Granular operations so concurrent actions across N devices merge without clobbering.
export const UiSyncOp = Schema.Union([
  Schema.Struct({
    kind: Schema.Literal("projects.setExpanded"),
    cwd: Schema.String,
    expanded: Schema.Boolean,
  }),
  Schema.Struct({
    kind: Schema.Literal("projects.setAllExpanded"),
    expandedProjectCwds: Schema.Array(Schema.String),
  }),
  Schema.Struct({
    kind: Schema.Literal("projects.setOrder"),
    projectOrderCwds: Schema.Array(Schema.String),
  }),
  Schema.Struct({
    kind: Schema.Literal("projects.setName"),
    cwd: Schema.String,
    name: Schema.NullOr(Schema.String),
  }),
  Schema.Struct({
    kind: Schema.Literal("projects.setAppearance"),
    cwd: Schema.String,
    appearance: Schema.NullOr(Schema.Unknown),
  }),
  Schema.Struct({
    kind: Schema.Literal("projects.setRemoteCollapsed"),
    key: Schema.String,
    collapsed: Schema.Boolean,
  }),
  Schema.Struct({
    kind: Schema.Literal("projects.setRemoteCollapsedAll"),
    remoteCollapsedKeys: Schema.Array(Schema.String),
  }),
  Schema.Struct({
    kind: Schema.Literal("threads.setNestedOpen"),
    scopedThreadId: Schema.String,
    open: Schema.Boolean,
  }),
  Schema.Struct({
    kind: Schema.Literal("threads.setNestedOpenAll"),
    nestedOpenThreadIds: Schema.Array(Schema.String),
  }),
  Schema.Struct({
    kind: Schema.Literal("threads.setPinnedProjects"),
    pinnedProjectIds: Schema.Array(Schema.String),
  }),
  Schema.Struct({
    kind: Schema.Literal("threads.setPinnedThreads"),
    pinnedThreadIds: Schema.Array(Schema.String),
  }),
  Schema.Struct({
    kind: Schema.Literal("threads.setPinnedProjectAgents"),
    pinnedProjectAgentIds: Schema.Array(Schema.String),
  }),
  Schema.Struct({
    kind: Schema.Literal("threads.markVisited"),
    threadId: Schema.String,
    visitedAt: Schema.String,
  }),
  Schema.Struct({
    kind: Schema.Literal("threads.markUnread"),
    threadId: Schema.String,
    visitedAt: Schema.String,
  }),
  Schema.Struct({
    kind: Schema.Literal("threads.setDismissedStatus"),
    threadId: Schema.String,
    statusKey: Schema.NullOr(Schema.String),
  }),
  Schema.Struct({
    kind: Schema.Literal("threads.setDismissedStatusAll"),
    dismissedThreadStatusKeyByThreadId: Schema.Record(Schema.String, Schema.String),
  }),
  Schema.Struct({
    kind: Schema.Literal("threads.setProjectExtraPages"),
    cwd: Schema.String,
    extraPages: Schema.Finite,
  }),
  Schema.Struct({
    kind: Schema.Literal("threads.setChatSection"),
    expanded: Schema.optional(Schema.Boolean),
    extraPages: Schema.optional(Schema.Finite),
  }),
  Schema.Struct({
    kind: Schema.Literal("sidebar.patch"),
    patch: Schema.Struct({
      showAutomationRunThreads: Schema.optional(Schema.Boolean),
      showChatsSection: Schema.optional(Schema.Boolean),
      showGroupsSection: Schema.optional(Schema.Boolean),
      sidebarProjectSortOrder: Schema.optional(
        Schema.Literals(["updated_at", "created_at", "manual"]),
      ),
      sidebarThreadSortOrder: Schema.optional(Schema.Literals(["updated_at", "created_at"])),
      sidebarThreadAttentionFirst: Schema.optional(Schema.Boolean),
      activityViewEnabled: Schema.optional(Schema.Boolean),
      activityScope: Schema.optional(Schema.NullOr(Schema.String)),
      activityGroupMode: Schema.optional(Schema.Literals(["time", "project"])),
      activeSpaceId: Schema.optional(Schema.NullOr(Schema.String)),
      railItemOrder: Schema.optional(Schema.Array(Schema.String)),
      hiddenRailItems: Schema.optional(Schema.Array(Schema.String)),
      railShortcuts: Schema.optional(Schema.Array(Schema.String)),
      learnAutomationIds: Schema.optional(Schema.Array(Schema.String)),
    }),
  }),
  Schema.Struct({
    kind: Schema.Literal("appearance.patch"),
    patch: Schema.Struct({
      themeMode: Schema.optional(Schema.NullOr(Schema.Literals(["system", "light", "dark"]))),
      themePackId: Schema.optional(Schema.NullOr(Schema.String)),
    }),
  }),
  Schema.Struct({
    kind: Schema.Literal("drafts.setPrompt"),
    scopedThreadId: Schema.String,
    text: Schema.String,
    updatedAt: Schema.String,
  }),
  Schema.Struct({
    kind: Schema.Literal("drafts.upsertDraftThread"),
    scopedThreadId: Schema.String,
    draftThread: Schema.NullOr(UiSyncDraftThreadEntry),
  }),
  Schema.Struct({
    kind: Schema.Literal("drafts.setQueuedTurns"),
    scopedThreadId: Schema.String,
    turns: Schema.Array(UiSyncQueuedTurnEntry),
  }),
]);
export type UiSyncOp = typeof UiSyncOp.Type;

export const UiSyncClientPresence = Schema.Struct({
  clientId: Schema.String,
  deviceLabel: Schema.String,
  deviceType: Schema.String,
  isPwa: Schema.Boolean,
  activeThreadId: Schema.NullOr(Schema.String),
  activeRoute: Schema.String,
  typingInThreadId: Schema.NullOr(Schema.String),
  updatedAt: Schema.String,
});
export type UiSyncClientPresence = typeof UiSyncClientPresence.Type;

export const UiSyncSnapshotResult = Schema.Struct({
  state: UiSyncState,
  presences: Schema.Array(UiSyncClientPresence),
});
export type UiSyncSnapshotResult = typeof UiSyncSnapshotResult.Type;

export const UiSyncApplyOpsInput = Schema.Struct({
  clientId: Schema.String,
  ops: Schema.Array(UiSyncOp),
});
export type UiSyncApplyOpsInput = typeof UiSyncApplyOpsInput.Type;

export const UiSyncApplyOpsResult = Schema.Struct({
  revision: Schema.Finite,
  updatedAt: Schema.String,
});
export type UiSyncApplyOpsResult = typeof UiSyncApplyOpsResult.Type;

export const UiSyncSeedInput = Schema.Struct({
  clientId: Schema.String,
  projects: UiSyncProjectsState,
  threads: UiSyncThreadsState,
  sidebar: UiSyncSidebarState,
  appearance: UiSyncAppearanceState,
  drafts: UiSyncDraftsState,
});
export type UiSyncSeedInput = typeof UiSyncSeedInput.Type;

export const UiSyncUpdatePresenceInput = Schema.Struct({
  clientId: Schema.String,
  deviceLabel: Schema.String,
  deviceType: Schema.String,
  isPwa: Schema.Boolean,
  activeThreadId: Schema.NullOr(Schema.String),
  activeRoute: Schema.String,
  typingInThreadId: Schema.NullOr(Schema.String),
});
export type UiSyncUpdatePresenceInput = typeof UiSyncUpdatePresenceInput.Type;

export const UiSyncStreamEvent = Schema.Union([
  Schema.Struct({
    type: Schema.Literal("snapshot"),
    state: UiSyncState,
    presences: Schema.Array(UiSyncClientPresence),
  }),
  Schema.Struct({
    type: Schema.Literal("opsApplied"),
    revision: Schema.Finite,
    updatedAt: Schema.String,
    originClientId: Schema.String,
    ops: Schema.Array(UiSyncOp),
  }),
  Schema.Struct({
    type: Schema.Literal("presenceUpdated"),
    presences: Schema.Array(UiSyncClientPresence),
  }),
]);
export type UiSyncStreamEvent = typeof UiSyncStreamEvent.Type;
