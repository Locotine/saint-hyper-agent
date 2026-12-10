// FILE: UiSyncService.ts
// Purpose: Service contract for server-authoritative N-device workspace UI sync & presence.
// Layer: Server service interface

import type {
  UiSyncApplyOpsInput,
  UiSyncApplyOpsResult,
  UiSyncSeedInput,
  UiSyncSnapshotResult,
  UiSyncStreamEvent,
  UiSyncUpdatePresenceInput,
} from "@saint/contracts";
import { Effect, Scope, ServiceMap, Stream } from "effect";

export interface UiSyncServiceShape {
  readonly getSnapshot: () => Effect.Effect<UiSyncSnapshotResult>;
  readonly seedIfEmpty: (input: UiSyncSeedInput) => Effect.Effect<UiSyncSnapshotResult>;
  readonly applyOps: (input: UiSyncApplyOpsInput) => Effect.Effect<UiSyncApplyOpsResult>;
  readonly updatePresence: (input: UiSyncUpdatePresenceInput) => Effect.Effect<void>;
  readonly removePresence: (clientId: string) => Effect.Effect<void>;
  readonly subscribe: Effect.Effect<Stream.Stream<UiSyncStreamEvent>, never, Scope.Scope>;
}

export class UiSyncService extends ServiceMap.Service<UiSyncService, UiSyncServiceShape>()(
  "saint/uiSync/UiSyncService",
) {}
