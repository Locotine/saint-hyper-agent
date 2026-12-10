// FILE: UiSyncService.ts
// Purpose: Durable, serialized N-device workspace UI sync & ephemeral presence broadcast service.
// Layer: Server service implementation

import {
  DEFAULT_UI_SYNC_STATE,
  UiSyncState,
  type UiSyncClientPresence,
  type UiSyncOp,
  type UiSyncSnapshotResult,
  type UiSyncStreamEvent,
} from "@saint/contracts";
import { Effect, FileSystem, Layer, Path, PubSub, Ref, Schema, Stream } from "effect";
import * as Semaphore from "effect/Semaphore";

import { writeFileStringAtomically } from "../../atomicWrite";
import { ServerConfig } from "../../config";
import { UiSyncService, type UiSyncServiceShape } from "../Services/UiSyncService";

const UI_SYNC_FILE_NAME = "ui-sync-state.json";
const PRESENCE_TTL_MS = 90_000;
const MAX_VISITED_ENTRIES = 10_000;
const MAX_DRAFT_PROMPTS = 500;
const MAX_DRAFT_THREADS = 200;

function uniqueStrings(values: ReadonlyArray<string>): string[] {
  const seen = new Set<string>();
  const out: string[] = [];
  for (const value of values) {
    if (value.length === 0 || seen.has(value)) continue;
    seen.add(value);
    out.push(value);
  }
  return out;
}

function toggleInList(list: ReadonlyArray<string>, item: string, present: boolean): string[] {
  const filtered = list.filter((value) => value !== item);
  return present ? [...filtered, item] : filtered;
}

function capRecordByRecent<T>(
  record: Readonly<Record<string, T>>,
  maxEntries: number,
  getOrderKey?: (value: T) => string,
): Record<string, T> {
  const entries = Object.entries(record);
  if (entries.length <= maxEntries) return { ...record };
  if (getOrderKey) {
    entries.sort((a, b) => getOrderKey(b[1]).localeCompare(getOrderKey(a[1])));
    return Object.fromEntries(entries.slice(0, maxEntries));
  }
  return Object.fromEntries(entries.slice(entries.length - maxEntries));
}

export function applyUiSyncOpsToState(
  current: UiSyncState,
  ops: ReadonlyArray<UiSyncOp>,
  originClientId: string,
  nowIso: string,
): { readonly next: UiSyncState; readonly changed: boolean } {
  if (ops.length === 0) {
    return { next: current, changed: false };
  }

  let projects = { ...current.projects };
  let threads = { ...current.threads };
  let sidebar = { ...current.sidebar };
  let appearance = { ...current.appearance };
  let drafts = { ...current.drafts };
  let changed = false;

  for (const op of ops) {
    switch (op.kind) {
      case "projects.setExpanded": {
        const nextList = toggleInList(projects.expandedProjectCwds, op.cwd, op.expanded);
        projects = { ...projects, expandedProjectCwds: nextList };
        changed = true;
        break;
      }
      case "projects.setAllExpanded": {
        projects = { ...projects, expandedProjectCwds: uniqueStrings(op.expandedProjectCwds) };
        changed = true;
        break;
      }
      case "projects.setOrder": {
        projects = { ...projects, projectOrderCwds: uniqueStrings(op.projectOrderCwds) };
        changed = true;
        break;
      }
      case "projects.setName": {
        const nextNames = { ...projects.projectNamesByCwd };
        const trimmed = op.name?.trim() ?? "";
        if (trimmed.length > 0) {
          nextNames[op.cwd] = trimmed;
        } else {
          delete nextNames[op.cwd];
        }
        projects = { ...projects, projectNamesByCwd: nextNames };
        changed = true;
        break;
      }
      case "projects.setAppearance": {
        const nextAppearance = { ...projects.projectAppearanceByCwd };
        if (op.appearance !== null && op.appearance !== undefined) {
          nextAppearance[op.cwd] = op.appearance;
        } else {
          delete nextAppearance[op.cwd];
        }
        projects = { ...projects, projectAppearanceByCwd: nextAppearance };
        changed = true;
        break;
      }
      case "projects.setRemoteCollapsed": {
        projects = {
          ...projects,
          remoteCollapsedKeys: toggleInList(projects.remoteCollapsedKeys, op.key, op.collapsed),
        };
        changed = true;
        break;
      }
      case "projects.setRemoteCollapsedAll": {
        projects = { ...projects, remoteCollapsedKeys: uniqueStrings(op.remoteCollapsedKeys) };
        changed = true;
        break;
      }
      case "threads.setNestedOpen": {
        threads = {
          ...threads,
          nestedOpenThreadIds: toggleInList(
            threads.nestedOpenThreadIds,
            op.scopedThreadId,
            op.open,
          ),
        };
        changed = true;
        break;
      }
      case "threads.setNestedOpenAll": {
        threads = { ...threads, nestedOpenThreadIds: uniqueStrings(op.nestedOpenThreadIds) };
        changed = true;
        break;
      }
      case "threads.setPinnedProjects": {
        threads = { ...threads, pinnedProjectIds: uniqueStrings(op.pinnedProjectIds) };
        changed = true;
        break;
      }
      case "threads.setPinnedThreads": {
        threads = { ...threads, pinnedThreadIds: uniqueStrings(op.pinnedThreadIds) };
        changed = true;
        break;
      }
      case "threads.setPinnedProjectAgents": {
        threads = { ...threads, pinnedProjectAgentIds: uniqueStrings(op.pinnedProjectAgentIds) };
        changed = true;
        break;
      }
      case "threads.markVisited": {
        const existing = threads.lastVisitedAtByThreadId[op.threadId];
        const existingMs = existing ? Date.parse(existing) : Number.NaN;
        const incomingMs = Date.parse(op.visitedAt);
        if (!Number.isNaN(incomingMs) && (Number.isNaN(existingMs) || incomingMs > existingMs)) {
          const nextVisited = capRecordByRecent(
            { ...threads.lastVisitedAtByThreadId, [op.threadId]: op.visitedAt },
            MAX_VISITED_ENTRIES,
            (iso) => iso,
          );
          threads = { ...threads, lastVisitedAtByThreadId: nextVisited };
          changed = true;
        }
        break;
      }
      case "threads.markUnread": {
        const nextVisited = capRecordByRecent(
          { ...threads.lastVisitedAtByThreadId, [op.threadId]: op.visitedAt },
          MAX_VISITED_ENTRIES,
          (iso) => iso,
        );
        threads = { ...threads, lastVisitedAtByThreadId: nextVisited };
        changed = true;
        break;
      }
      case "threads.setDismissedStatus": {
        const nextDismissed = { ...threads.dismissedThreadStatusKeyByThreadId };
        if (op.statusKey && op.statusKey.length > 0) {
          nextDismissed[op.threadId] = op.statusKey;
        } else {
          delete nextDismissed[op.threadId];
        }
        threads = { ...threads, dismissedThreadStatusKeyByThreadId: nextDismissed };
        changed = true;
        break;
      }
      case "threads.setDismissedStatusAll": {
        threads = {
          ...threads,
          dismissedThreadStatusKeyByThreadId: { ...op.dismissedThreadStatusKeyByThreadId },
        };
        changed = true;
        break;
      }
      case "threads.setProjectExtraPages": {
        const nextPages = { ...threads.projectThreadListExtraPagesByCwd };
        const clamped = Math.max(0, Math.min(1000, Math.floor(op.extraPages)));
        if (clamped > 0) {
          nextPages[op.cwd] = clamped;
        } else {
          delete nextPages[op.cwd];
        }
        threads = { ...threads, projectThreadListExtraPagesByCwd: nextPages };
        changed = true;
        break;
      }
      case "threads.setChatSection": {
        threads = {
          ...threads,
          ...(op.expanded !== undefined ? { chatSectionExpanded: op.expanded } : {}),
          ...(op.extraPages !== undefined
            ? {
                chatThreadListExtraPages: Math.max(0, Math.min(1000, Math.floor(op.extraPages))),
              }
            : {}),
        };
        changed = true;
        break;
      }
      case "sidebar.patch": {
        const nextSidebar = { ...sidebar };
        if (op.patch.showAutomationRunThreads !== undefined) {
          nextSidebar.showAutomationRunThreads = op.patch.showAutomationRunThreads;
        }
        if (op.patch.showChatsSection !== undefined) {
          nextSidebar.showChatsSection = op.patch.showChatsSection;
        }
        if (op.patch.showGroupsSection !== undefined) {
          nextSidebar.showGroupsSection = op.patch.showGroupsSection;
        }
        if (op.patch.sidebarProjectSortOrder !== undefined) {
          nextSidebar.sidebarProjectSortOrder = op.patch.sidebarProjectSortOrder;
        }
        if (op.patch.sidebarThreadSortOrder !== undefined) {
          nextSidebar.sidebarThreadSortOrder = op.patch.sidebarThreadSortOrder;
        }
        if (op.patch.sidebarThreadAttentionFirst !== undefined) {
          nextSidebar.sidebarThreadAttentionFirst = op.patch.sidebarThreadAttentionFirst;
        }
        if (op.patch.activityViewEnabled !== undefined) {
          nextSidebar.activityViewEnabled = op.patch.activityViewEnabled;
        }
        if (op.patch.activityScope !== undefined) {
          nextSidebar.activityScope = op.patch.activityScope;
        }
        if (op.patch.activityGroupMode !== undefined) {
          nextSidebar.activityGroupMode = op.patch.activityGroupMode;
        }
        if (op.patch.activeSpaceId !== undefined) {
          nextSidebar.activeSpaceId = op.patch.activeSpaceId;
        }
        if (op.patch.railItemOrder !== undefined) {
          nextSidebar.railItemOrder = uniqueStrings(op.patch.railItemOrder);
        }
        if (op.patch.hiddenRailItems !== undefined) {
          nextSidebar.hiddenRailItems = uniqueStrings(op.patch.hiddenRailItems);
        }
        if (op.patch.railShortcuts !== undefined) {
          nextSidebar.railShortcuts = uniqueStrings(op.patch.railShortcuts);
        }
        sidebar = nextSidebar;
        changed = true;
        break;
      }
      case "appearance.patch": {
        appearance = {
          themeMode: op.patch.themeMode !== undefined ? op.patch.themeMode : appearance.themeMode,
          themePackId:
            op.patch.themePackId !== undefined ? op.patch.themePackId : appearance.themePackId,
        };
        changed = true;
        break;
      }
      case "drafts.setPrompt": {
        const existing = drafts.draftPromptByThreadId[op.scopedThreadId];
        const existingMs = existing ? Date.parse(existing.updatedAt) : Number.NaN;
        const incomingMs = Date.parse(op.updatedAt);
        const allowOverwrite =
          !existing ||
          existing.editorClientId === originClientId ||
          Number.isNaN(existingMs) ||
          Number.isNaN(incomingMs) ||
          incomingMs >= existingMs;
        if (allowOverwrite) {
          const nextPrompts = { ...drafts.draftPromptByThreadId };
          if (op.text.length === 0) {
            delete nextPrompts[op.scopedThreadId];
          } else {
            nextPrompts[op.scopedThreadId] = {
              text: op.text,
              updatedAt: op.updatedAt,
              editorClientId: originClientId,
            };
          }
          drafts = {
            ...drafts,
            draftPromptByThreadId: capRecordByRecent(
              nextPrompts,
              MAX_DRAFT_PROMPTS,
              (entry) => entry.updatedAt,
            ),
          };
          changed = true;
        }
        break;
      }
      case "drafts.upsertDraftThread": {
        const nextDraftThreads = { ...drafts.draftThreadsByThreadId };
        if (op.draftThread === null) {
          delete nextDraftThreads[op.scopedThreadId];
        } else {
          nextDraftThreads[op.scopedThreadId] = op.draftThread;
        }
        drafts = {
          ...drafts,
          draftThreadsByThreadId: capRecordByRecent(
            nextDraftThreads,
            MAX_DRAFT_THREADS,
            (entry) => entry.createdAt,
          ),
        };
        changed = true;
        break;
      }
      case "drafts.setQueuedTurns": {
        const nextQueued = { ...drafts.queuedTurnsByThreadId };
        if (op.turns.length === 0) {
          delete nextQueued[op.scopedThreadId];
        } else {
          nextQueued[op.scopedThreadId] = [...op.turns];
        }
        drafts = { ...drafts, queuedTurnsByThreadId: nextQueued };
        changed = true;
        break;
      }
    }
  }

  if (!changed) {
    return { next: current, changed: false };
  }

  return {
    changed: true,
    next: {
      version: 1,
      seeded: true,
      revision: current.revision + 1,
      updatedAt: nowIso,
      projects,
      threads,
      sidebar,
      appearance,
      drafts,
    },
  };
}

function pruneStalePresences(
  map: ReadonlyMap<string, UiSyncClientPresence>,
  nowMs: number,
): Map<string, UiSyncClientPresence> {
  const next = new Map<string, UiSyncClientPresence>();
  for (const [clientId, presence] of map) {
    const updatedMs = Date.parse(presence.updatedAt);
    if (!Number.isNaN(updatedMs) && nowMs - updatedMs <= PRESENCE_TTL_MS) {
      next.set(clientId, presence);
    }
  }
  return next;
}

function sortedPresences(map: ReadonlyMap<string, UiSyncClientPresence>): UiSyncClientPresence[] {
  return [...map.values()].toSorted((a, b) => a.clientId.localeCompare(b.clientId));
}

function presencesEqual(
  left: ReadonlyArray<UiSyncClientPresence>,
  right: ReadonlyArray<UiSyncClientPresence>,
): boolean {
  if (left.length !== right.length) return false;
  for (let i = 0; i < left.length; i += 1) {
    const a = left[i]!;
    const b = right[i]!;
    if (
      a.clientId !== b.clientId ||
      a.deviceLabel !== b.deviceLabel ||
      a.deviceType !== b.deviceType ||
      a.isPwa !== b.isPwa ||
      a.activeThreadId !== b.activeThreadId ||
      a.activeRoute !== b.activeRoute ||
      a.typingInThreadId !== b.typingInThreadId
    ) {
      return false;
    }
  }
  return true;
}

const decodeUiSyncState = Schema.decodeUnknownSync(UiSyncState);

function makeUiSyncServiceFromStorage(input: {
  readonly readInitial: Effect.Effect<UiSyncState>;
  readonly persistState: (state: UiSyncState) => Effect.Effect<void>;
}): Effect.Effect<UiSyncServiceShape> {
  return Effect.gen(function* () {
    const initialState = yield* input.readInitial;
    const stateRef = yield* Ref.make<UiSyncState>(initialState);
    const presenceRef = yield* Ref.make<Map<string, UiSyncClientPresence>>(new Map());
    const pubsub = yield* PubSub.unbounded<UiSyncStreamEvent>();
    const writeLock = Semaphore.makeUnsafe(1);

    const readLivePresences = Effect.gen(function* () {
      const nowMs = Date.now();
      const map = yield* Ref.modify(presenceRef, (current) => {
        const pruned = pruneStalePresences(current, nowMs);
        return [pruned, pruned] as const;
      });
      return sortedPresences(map);
    });

    const getSnapshot: UiSyncServiceShape["getSnapshot"] = () =>
      Effect.gen(function* () {
        const [state, presences] = yield* Effect.all([Ref.get(stateRef), readLivePresences]);
        return { state, presences } satisfies UiSyncSnapshotResult;
      });

    const seedIfEmpty: UiSyncServiceShape["seedIfEmpty"] = (seedInput) =>
      writeLock.withPermits(1)(
        Effect.gen(function* () {
          const current = yield* Ref.get(stateRef);
          if (current.seeded) {
            const presences = yield* readLivePresences;
            return { state: current, presences };
          }
          const nowIso = new Date().toISOString();
          const next: UiSyncState = {
            version: 1,
            seeded: true,
            revision: current.revision + 1,
            updatedAt: nowIso,
            projects: {
              expandedProjectCwds: uniqueStrings(seedInput.projects.expandedProjectCwds),
              projectOrderCwds: uniqueStrings(seedInput.projects.projectOrderCwds),
              projectNamesByCwd: { ...seedInput.projects.projectNamesByCwd },
              projectAppearanceByCwd: { ...seedInput.projects.projectAppearanceByCwd },
              remoteCollapsedKeys: uniqueStrings(seedInput.projects.remoteCollapsedKeys),
            },
            threads: {
              nestedOpenThreadIds: uniqueStrings(seedInput.threads.nestedOpenThreadIds),
              pinnedProjectIds: uniqueStrings(seedInput.threads.pinnedProjectIds),
              pinnedThreadIds: uniqueStrings(seedInput.threads.pinnedThreadIds),
              pinnedProjectAgentIds: uniqueStrings(seedInput.threads.pinnedProjectAgentIds),
              lastVisitedAtByThreadId: capRecordByRecent(
                seedInput.threads.lastVisitedAtByThreadId,
                MAX_VISITED_ENTRIES,
                (iso) => iso,
              ),
              dismissedThreadStatusKeyByThreadId: {
                ...seedInput.threads.dismissedThreadStatusKeyByThreadId,
              },
              projectThreadListExtraPagesByCwd: {
                ...seedInput.threads.projectThreadListExtraPagesByCwd,
              },
              chatSectionExpanded: seedInput.threads.chatSectionExpanded,
              chatThreadListExtraPages: seedInput.threads.chatThreadListExtraPages,
            },
            sidebar: {
              ...seedInput.sidebar,
              railItemOrder: uniqueStrings(seedInput.sidebar.railItemOrder),
              hiddenRailItems: uniqueStrings(seedInput.sidebar.hiddenRailItems),
              railShortcuts: uniqueStrings(seedInput.sidebar.railShortcuts),
            },
            appearance: { ...seedInput.appearance },
            drafts: {
              draftPromptByThreadId: capRecordByRecent(
                seedInput.drafts.draftPromptByThreadId,
                MAX_DRAFT_PROMPTS,
                (entry) => entry.updatedAt,
              ),
              draftThreadsByThreadId: capRecordByRecent(
                seedInput.drafts.draftThreadsByThreadId,
                MAX_DRAFT_THREADS,
                (entry) => entry.createdAt,
              ),
              queuedTurnsByThreadId: { ...seedInput.drafts.queuedTurnsByThreadId },
            },
          };
          yield* Ref.set(stateRef, next);
          yield* input.persistState(next);
          const presences = yield* readLivePresences;
          yield* PubSub.publish(pubsub, {
            type: "snapshot",
            state: next,
            presences,
          });
          return { state: next, presences };
        }),
      );

    const applyOps: UiSyncServiceShape["applyOps"] = (applyInput) =>
      writeLock.withPermits(1)(
        Effect.gen(function* () {
          const current = yield* Ref.get(stateRef);
          const nowIso = new Date().toISOString();
          const { next, changed } = applyUiSyncOpsToState(
            current,
            applyInput.ops,
            applyInput.clientId,
            nowIso,
          );
          if (!changed) {
            return { revision: current.revision, updatedAt: current.updatedAt };
          }
          yield* Ref.set(stateRef, next);
          yield* input.persistState(next);
          yield* PubSub.publish(pubsub, {
            type: "opsApplied",
            revision: next.revision,
            updatedAt: next.updatedAt,
            originClientId: applyInput.clientId,
            ops: applyInput.ops,
          });
          return { revision: next.revision, updatedAt: next.updatedAt };
        }),
      );

    const updatePresence: UiSyncServiceShape["updatePresence"] = (presenceInput) =>
      Effect.gen(function* () {
        const nowMs = Date.now();
        const nowIso = new Date(nowMs).toISOString();
        const entry: UiSyncClientPresence = {
          clientId: presenceInput.clientId,
          deviceLabel: presenceInput.deviceLabel,
          deviceType: presenceInput.deviceType,
          isPwa: presenceInput.isPwa,
          activeThreadId: presenceInput.activeThreadId,
          activeRoute: presenceInput.activeRoute,
          typingInThreadId: presenceInput.typingInThreadId,
          updatedAt: nowIso,
        };
        const { changed, presences } = yield* Ref.modify(presenceRef, (current) => {
          const prevList = sortedPresences(current);
          const nextMap = pruneStalePresences(current, nowMs);
          nextMap.set(entry.clientId, entry);
          const nextList = sortedPresences(nextMap);
          return [
            { changed: !presencesEqual(prevList, nextList), presences: nextList },
            nextMap,
          ] as const;
        });
        if (changed) {
          yield* PubSub.publish(pubsub, {
            type: "presenceUpdated",
            presences,
          });
        }
      });

    const removePresence: UiSyncServiceShape["removePresence"] = (clientId) =>
      Effect.gen(function* () {
        const nowMs = Date.now();
        const { changed, presences } = yield* Ref.modify(presenceRef, (current) => {
          const nextMap = pruneStalePresences(current, nowMs);
          const existed = nextMap.delete(clientId);
          return [{ changed: existed, presences: sortedPresences(nextMap) }, nextMap] as const;
        });
        if (changed) {
          yield* PubSub.publish(pubsub, {
            type: "presenceUpdated",
            presences,
          });
        }
      });

    const subscribe: UiSyncServiceShape["subscribe"] = Effect.gen(function* () {
      // Attach subscription before capturing snapshot so zero ops are lost in the gap.
      const subscription = yield* PubSub.subscribe(pubsub);
      const snapshot = yield* getSnapshot();
      const snapshotEvent: UiSyncStreamEvent = {
        type: "snapshot",
        state: snapshot.state,
        presences: snapshot.presences,
      };
      return Stream.concat(Stream.make(snapshotEvent), Stream.fromSubscription(subscription));
    });

    return {
      getSnapshot,
      seedIfEmpty,
      applyOps,
      updatePresence,
      removePresence,
      subscribe,
    } satisfies UiSyncServiceShape;
  });
}

export const UiSyncServiceLive = Layer.effect(
  UiSyncService,
  Effect.gen(function* () {
    const config = yield* ServerConfig;
    const fs = yield* FileSystem.FileSystem;
    const path = yield* Path.Path;
    const filePath = path.join(config.stateDir, UI_SYNC_FILE_NAME);

    const readInitial = fs.readFileString(filePath).pipe(
      Effect.map((raw) => {
        try {
          return decodeUiSyncState(JSON.parse(raw));
        } catch {
          return DEFAULT_UI_SYNC_STATE;
        }
      }),
      Effect.catch(() => Effect.succeed(DEFAULT_UI_SYNC_STATE)),
    );

    const persistState = (state: UiSyncState) =>
      writeFileStringAtomically({
        filePath,
        contents: `${JSON.stringify(state, null, 2)}\n`,
      }).pipe(Effect.ignore);

    return yield* makeUiSyncServiceFromStorage({ readInitial, persistState });
  }),
);

export const makeInMemoryUiSyncService = (): Effect.Effect<UiSyncServiceShape> =>
  makeUiSyncServiceFromStorage({
    readInitial: Effect.succeed(DEFAULT_UI_SYNC_STATE),
    persistState: () => Effect.void,
  });

export const UiSyncServiceTest = Layer.effect(UiSyncService, makeInMemoryUiSyncService());
