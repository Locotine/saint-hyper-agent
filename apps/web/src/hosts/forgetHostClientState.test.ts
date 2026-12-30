import { ProjectId, ThreadId } from "@saint/contracts";
import {
  LOCAL_HOST_ID,
  scopeLocalProject,
  scopeLocalThread,
  scopeProject,
  scopeThread,
  sshHostId,
} from "@saint/shared/hostId";
import { describe, expect, it } from "vitest";

import { useBrowserStateStore } from "../browserStateStore";
import { useComposerDraftStore } from "../composerDraftStore";
import { useDiffRenderModeStore } from "../diffRenderModeStore";
import { useDockExplorerBrowseStore } from "../dockExplorerBrowseStore";
import { usePinnedProjectsStore } from "../pinnedProjectsStore";
import { usePinnedThreadsStore } from "../pinnedThreadsStore";
import { useRecentViewsStore } from "../recentViewsStore";
import { useRemoteProjectSpacesStore } from "../remoteProjectSpacesStore";
import { useRightDockStore } from "../rightDockStore";
import { GITHUB_INBOX_DOCK_HOST_ID } from "../rightDockStore.logic";
import { useSplitViewStore } from "../splitViewStore";
import { forgetHostClientState } from "./forgetHostClientState";

const HOST = sshHostId("a1b2c3d4");
const OTHER_HOST = sshHostId("0f0f0f0f");
const RAW_THREAD = ThreadId.makeUnsafe("thread-1");
const RAW_PROJECT = ProjectId.makeUnsafe("project-1");

describe("forgetHostClientState", () => {
  it("drops the forgotten host's state and keeps this computer's and other hosts'", () => {
    const local = scopeLocalThread(RAW_THREAD);
    const forgotten = scopeThread(HOST, RAW_THREAD);
    const other = scopeThread(OTHER_HOST, RAW_THREAD);
    useComposerDraftStore.getState().setPrompt(local, "local draft");
    useComposerDraftStore.getState().setPrompt(forgotten, "remote draft");
    usePinnedThreadsStore.setState({ pinnedThreadIds: [local, forgotten, other] });
    usePinnedProjectsStore.setState({
      pinnedProjectIds: [scopeLocalProject(RAW_PROJECT), scopeProject(HOST, RAW_PROJECT)],
    });
    useRemoteProjectSpacesStore.setState({
      spaceByProjectId: {
        [scopeProject(HOST, RAW_PROJECT)]: null,
        [scopeProject(OTHER_HOST, RAW_PROJECT)]: null,
      },
    });
    useDiffRenderModeStore.setState({ modeByThreadId: { [local]: "split", [forgotten]: "split" } });
    useRightDockStore.getState().setDockOpen(GITHUB_INBOX_DOCK_HOST_ID, true);
    useRightDockStore.getState().setDockOpen(RAW_THREAD, true);
    useRightDockStore.getState().setDockOpen(forgotten as unknown as ThreadId, true);
    useBrowserStateStore.setState({
      threadStatesByThreadId: {},
      recentHistoryByThreadId: {
        [RAW_THREAD]: [{ url: "https://local.example", title: "Local", tabId: "t1" }],
        [forgotten]: [{ url: "https://remote.example", title: "Remote", tabId: "t2" }],
      },
    });
    useDockExplorerBrowseStore.getState().selectFile(RAW_THREAD, "local.ts");
    useDockExplorerBrowseStore.getState().selectFile(forgotten as unknown as ThreadId, "remote.ts");
    useRecentViewsStore.setState({
      recentViews: [
        { kind: "thread", threadId: forgotten },
        { kind: "thread", threadId: local },
        { kind: "settings" },
      ],
    });
    const remoteSplitId = useSplitViewStore.getState().createFromThread({
      hostId: HOST,
      sourceThreadId: RAW_THREAD,
      ownerProjectId: RAW_PROJECT,
    });
    const localSplitId = useSplitViewStore.getState().createFromThread({
      hostId: LOCAL_HOST_ID,
      sourceThreadId: RAW_THREAD,
      ownerProjectId: RAW_PROJECT,
    });
    expect(remoteSplitId).not.toBe(localSplitId);

    forgetHostClientState(HOST);

    expect(useComposerDraftStore.getState().draftsByThreadId[local]?.prompt).toBe("local draft");
    expect(useComposerDraftStore.getState().draftsByThreadId[forgotten]).toBeUndefined();
    expect(usePinnedThreadsStore.getState().pinnedThreadIds).toEqual([local, other]);
    expect(usePinnedProjectsStore.getState().pinnedProjectIds).toEqual([
      scopeLocalProject(RAW_PROJECT),
    ]);
    expect(useRemoteProjectSpacesStore.getState().spaceByProjectId).toEqual({
      [scopeProject(OTHER_HOST, RAW_PROJECT)]: null,
    });
    expect(useDiffRenderModeStore.getState().modeByThreadId).toEqual({ [local]: "split" });
    expect(useRightDockStore.getState().dockStateByThreadId[GITHUB_INBOX_DOCK_HOST_ID]?.open).toBe(
      true,
    );
    expect(useRightDockStore.getState().dockStateByThreadId[RAW_THREAD]?.open).toBe(true);
    expect(useRightDockStore.getState().dockStateByThreadId[forgotten]).toBeUndefined();
    expect(useBrowserStateStore.getState().recentHistoryByThreadId[RAW_THREAD]).toBeDefined();
    expect(useBrowserStateStore.getState().recentHistoryByThreadId[forgotten]).toBeUndefined();
    expect(useDockExplorerBrowseStore.getState().browseStateByThreadId[RAW_THREAD]).toBeDefined();
    expect(useDockExplorerBrowseStore.getState().browseStateByThreadId[forgotten]).toBeUndefined();
    expect(useRecentViewsStore.getState().recentViews).toEqual([
      { kind: "thread", threadId: local },
      { kind: "settings" },
    ]);
    expect(Object.keys(useSplitViewStore.getState().splitViewsById)).toEqual([localSplitId]);
    expect(useSplitViewStore.getState().splitViewIdBySourceThreadId).toEqual({
      [local]: localSplitId,
    });
  });

  it("never clears this computer's state", () => {
    const local = scopeLocalThread(RAW_THREAD);
    usePinnedThreadsStore.setState({ pinnedThreadIds: [local] });
    forgetHostClientState(LOCAL_HOST_ID);
    expect(usePinnedThreadsStore.getState().pinnedThreadIds).toEqual([local]);
  });
});
