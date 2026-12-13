import { ProjectId, ThreadId, TurnId } from "@saint/contracts";
import { describe, expect, it } from "vitest";

import {
  checkpointRefForThreadTurn,
  checkpointRefForThreadTurnInManagedFamily,
  checkpointRefForThreadTurnLive,
  checkpointRefForThreadTurnStartInManagedFamily,
  isManagedCheckpointRefForThread,
  parseManagedCheckpointRef,
  resolveProjectCwdForKind,
  resolveThreadWorkspaceCwd,
} from "./Utils.ts";

describe("managed checkpoint refs", () => {
  const threadId = ThreadId.makeUnsafe("thread-1");

  it("creates canonical Saint refs", () => {
    expect(checkpointRefForThreadTurn(threadId, 4)).toMatch(/^refs\/saint\/checkpoints\//);
  });

  it("recognizes a structurally valid persisted ref for the same thread", () => {
    const canonical = checkpointRefForThreadTurn(threadId, 4);
    const historical = canonical.replace("refs/saint/", "refs/historical/");
    expect(parseManagedCheckpointRef(historical)?.namespace).toBe("historical");
    expect(isManagedCheckpointRefForThread(historical, threadId)).toBe(true);
  });

  it("rejects malformed refs and refs belonging to a different thread", () => {
    expect(parseManagedCheckpointRef("refs/heads/feature")).toBeNull();
    expect(
      isManagedCheckpointRefForThread(
        checkpointRefForThreadTurn(ThreadId.makeUnsafe("thread-2"), 4),
        threadId,
      ),
    ).toBe(false);
  });

  it("reconstructs turn and turn-start refs in an existing managed family", () => {
    const historical = checkpointRefForThreadTurn(threadId, 4).replace(
      "refs/saint/",
      "refs/historical/",
    );

    expect(checkpointRefForThreadTurnInManagedFamily(historical, threadId, 0)).toBe(
      historical.replace(/\/turn\/4$/, "/turn/0"),
    );
    expect(
      checkpointRefForThreadTurnStartInManagedFamily(
        historical,
        threadId,
        TurnId.makeUnsafe("turn-1"),
      ),
    ).toMatch(/^refs\/historical\/checkpoints\/.+\/turn-start\//);
  });

  it("keeps live turn checkpoint refs compact while preserving managed parsing and turn prefixes", () => {
    const uuidThreadId = ThreadId.makeUnsafe("11111111-2222-3333-4444-555555555555");
    const uuidTurnId = TurnId.makeUnsafe("aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee");
    const baseRef = checkpointRefForThreadTurnLive(uuidThreadId, uuidTurnId);
    const rev1Ref = checkpointRefForThreadTurnLive(uuidThreadId, uuidTurnId, "evt-live-revision-1");
    const rev2Ref = checkpointRefForThreadTurnLive(uuidThreadId, uuidTurnId, "evt-live-revision-2");

    expect(parseManagedCheckpointRef(baseRef)?.kind).toBe("turn-live");
    expect(parseManagedCheckpointRef(rev1Ref)?.kind).toBe("turn-live");
    expect(isManagedCheckpointRefForThread(rev1Ref, uuidThreadId)).toBe(true);
    expect(rev1Ref.startsWith(`${baseRef}_`)).toBe(true);
    expect(rev2Ref.startsWith(`${baseRef}_`)).toBe(true);
    expect(rev1Ref).not.toBe(rev2Ref);
    expect(parseManagedCheckpointRef(rev1Ref)?.valueToken.length).toBeLessThanOrEqual(33);
    expect(rev1Ref.length).toBeLessThan(120);
  });
});

describe("resolveProjectCwdForKind", () => {
  it("uses the workspace root for a chat-kind project once a worktree is materialized", () => {
    expect(
      resolveProjectCwdForKind({
        kind: "chat",
        workspaceRoot: "/tmp/chat-root",
        worktreePath: "/tmp/chat-worktree",
      }),
    ).toBe("/tmp/chat-root");
  });

  it("defaults to treating the workspace root as real when kind is unknown/absent", () => {
    expect(
      resolveProjectCwdForKind({
        kind: undefined,
        workspaceRoot: "/tmp/unknown-root",
        worktreePath: null,
      }),
    ).toBe("/tmp/unknown-root");
  });
});

describe("resolveThreadWorkspaceCwd", () => {
  const projectId = ProjectId.makeUnsafe("project-1");

  it("resolves undefined for a chat-kind thread with no worktree", () => {
    expect(
      resolveThreadWorkspaceCwd({
        thread: { projectId, envMode: "local", worktreePath: null },
        projects: [{ id: projectId, kind: "chat", workspaceRoot: "/tmp/chat-root" }],
      }),
    ).toBeUndefined();
  });

  it("resolves the workspace root for a studio-kind thread with no worktree", () => {
    expect(
      resolveThreadWorkspaceCwd({
        thread: { projectId, envMode: "local", worktreePath: null },
        projects: [{ id: projectId, kind: "studio", workspaceRoot: "/tmp/studio-root" }],
      }),
    ).toBe("/tmp/studio-root");
  });

  it("prefers an ordinary Studio working directory without treating it as a worktree", () => {
    expect(
      resolveThreadWorkspaceCwd({
        thread: {
          projectId,
          envMode: "local",
          worktreePath: null,
          workingDirectory: "/tmp/reference-folder",
        },
        projects: [{ id: projectId, kind: "studio", workspaceRoot: "/tmp/studio-root" }],
      }),
    ).toBe("/tmp/reference-folder");
  });

  it("resolves the materialized worktree path for a chat-kind thread once a worktree exists", () => {
    expect(
      resolveThreadWorkspaceCwd({
        thread: { projectId, envMode: "worktree", worktreePath: "/tmp/chat-worktree" },
        projects: [{ id: projectId, kind: "chat", workspaceRoot: "/tmp/chat-root" }],
      }),
    ).toBe("/tmp/chat-worktree");
  });
});
