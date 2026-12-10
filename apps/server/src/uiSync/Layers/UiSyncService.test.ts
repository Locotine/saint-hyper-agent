import { DEFAULT_UI_SYNC_STATE } from "@saint/contracts";
import { Effect, Fiber, Stream } from "effect";
import { describe, expect, it } from "vitest";

import { UiSyncServiceTest, applyUiSyncOpsToState } from "./UiSyncService";
import { UiSyncService } from "../Services/UiSyncService";

describe("UiSyncService", () => {
  it("merges concurrent granular ops across N clients without clobbering", () => {
    const t1 = "2026-12-10T10:00:00.000Z";
    const t2 = "2026-12-10T10:01:00.000Z";
    const tOlder = "2026-12-10T09:00:00.000Z";

    const s1 = applyUiSyncOpsToState(
      DEFAULT_UI_SYNC_STATE,
      [
        { kind: "projects.setExpanded", cwd: "/repo/a", expanded: true },
        { kind: "threads.setNestedOpen", scopedThreadId: "local:t-1", open: true },
        { kind: "threads.markVisited", threadId: "t-1", visitedAt: t2 },
        { kind: "drafts.setPrompt", scopedThreadId: "local:t-1", text: "hello", updatedAt: t1 },
      ],
      "client-desktop",
      t1,
    );
    expect(s1.changed).toBe(true);
    expect(s1.next.revision).toBe(1);

    const s2 = applyUiSyncOpsToState(
      s1.next,
      [
        { kind: "projects.setExpanded", cwd: "/repo/b", expanded: true },
        // Older visited timestamp from a sleeping tab must NOT regress newer read state.
        { kind: "threads.markVisited", threadId: "t-1", visitedAt: tOlder },
        { kind: "threads.setPinnedThreads", pinnedThreadIds: ["local:t-1"] },
      ],
      "client-iphone",
      t2,
    );
    expect(s2.changed).toBe(true);
    expect(s2.next.revision).toBe(2);
    expect(s2.next.projects.expandedProjectCwds).toEqual(["/repo/a", "/repo/b"]);
    expect(s2.next.threads.nestedOpenThreadIds).toEqual(["local:t-1"]);
    expect(s2.next.threads.lastVisitedAtByThreadId["t-1"]).toBe(t2);
    expect(s2.next.threads.pinnedThreadIds).toEqual(["local:t-1"]);
    expect(s2.next.drafts.draftPromptByThreadId["local:t-1"]?.text).toBe("hello");
  });

  it("broadcasts ops and presence updates live to all N subscribed clients", async () => {
    await Effect.runPromise(
      Effect.scoped(
        Effect.gen(function* () {
          const service = yield* UiSyncService;
          const streamA = yield* service.subscribe;
          const streamB = yield* service.subscribe;

          const fiberA = yield* Stream.take(streamA, 3).pipe(Stream.runCollect, Effect.forkChild);
          const fiberB = yield* Stream.take(streamB, 3).pipe(Stream.runCollect, Effect.forkChild);

          yield* Effect.yieldNow;
          yield* service.applyOps({
            clientId: "client-a",
            ops: [{ kind: "threads.setNestedOpen", scopedThreadId: "local:thread-9", open: true }],
          });
          yield* service.updatePresence({
            clientId: "client-a",
            deviceLabel: "iPhone · Safari",
            deviceType: "iPhone",
            isPwa: true,
            activeThreadId: "thread-9",
            activeRoute: "/thread-9",
            typingInThreadId: "thread-9",
          });

          const eventsA = [...(yield* Fiber.join(fiberA))];
          const eventsB = [...(yield* Fiber.join(fiberB))];

          expect(eventsA[0]?.type).toBe("snapshot");
          expect(eventsA[1]?.type).toBe("opsApplied");
          expect(eventsA[2]?.type).toBe("presenceUpdated");
          expect(eventsB[1]?.type).toBe("opsApplied");
          expect(eventsB[2]?.type).toBe("presenceUpdated");
          if (eventsB[2]?.type === "presenceUpdated") {
            expect(eventsB[2].presences).toHaveLength(1);
            expect(eventsB[2].presences[0]?.deviceLabel).toBe("iPhone · Safari");
          }

          yield* service.removePresence("client-a");
          const snap = yield* service.getSnapshot();
          expect(snap.presences).toHaveLength(0);
          expect(snap.state.threads.nestedOpenThreadIds).toEqual(["local:thread-9"]);
        }).pipe(Effect.provide(UiSyncServiceTest)),
      ),
    );
  });
});
