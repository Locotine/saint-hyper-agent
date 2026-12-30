import {
  ProjectId,
  ThreadId,
  type DesktopRemoteSshHostState,
  type OrchestrationShellSnapshot,
} from "@saint/contracts";
import { sshHostId } from "@saint/shared/hostId";
import { describe, expect, it } from "vitest";

import { syncServerShellSnapshot } from "../storeProjection";
import { initialState } from "../storeState";
import { makeReadModelThread, makeShellSnapshot } from "../storeTestFixtures";
import {
  buildRemoteActivityThreadsFromState,
  buildRemoteCatalogFromState,
  buildRemoteCatalogProjects,
  buildRemoteHubsFromState,
  isHostHubThread,
  remoteHostSidebarStatus,
} from "./remoteHostCatalog";

type ShellProject = OrchestrationShellSnapshot["projects"][number];
type ShellThread = OrchestrationShellSnapshot["threads"][number];

const project = (id: string, title: string, kind: ShellProject["kind"] = "project") =>
  ({ id, title, kind, workspaceRoot: `/srv/${id}` }) as unknown as ShellProject;

const thread = (id: string, projectId: string, extra: Record<string, unknown> = {}) =>
  ({
    id,
    projectId,
    title: `thread ${id}`,
    createdAt: `2026-10-28T10:00:${id.padStart(2, "0")}.000Z`,
    updatedAt: `2026-10-28T10:00:${id.padStart(2, "0")}.000Z`,
    archivedAt: null,
    parentThreadId: null,
    session: null,
    ...extra,
  }) as unknown as ShellThread;

const snapshot = (projects: ShellProject[], threads: ShellThread[]): OrchestrationShellSnapshot =>
  ({ projects, threads, spaces: [], snapshotSequence: 1 }) as unknown as OrchestrationShellSnapshot;

describe("buildRemoteCatalogProjects", () => {
  it("lists pinned projects first", () => {
    const pinned = { ...project("b", "Beta"), isPinned: true } as ShellProject;
    const result = buildRemoteCatalogProjects(snapshot([project("a", "Alpha"), pinned], []));
    expect(result.map((entry) => entry.title)).toEqual(["Beta", "Alpha"]);
    expect(result[0]?.isPinned).toBe(true);
  });

  it("lists standard projects by title with newest-created threads first", () => {
    const result = buildRemoteCatalogProjects(
      snapshot(
        [project("b", "Beta"), project("a", "Alpha"), project("c", "Chats", "chat")],
        [thread("10", "a"), thread("30", "a"), thread("20", "a"), thread("11", "b")],
      ),
    );
    expect(result.map((entry) => entry.title)).toEqual(["Alpha", "Beta"]);
    expect(result[0]?.threads.map((entry) => entry.id)).toEqual(["30", "20", "10"]);
    expect(result[0]?.workspaceRoot).toBe("/srv/a");
  });

  it("keeps creation order stable when older running or attention threads emit newer updatedAt timestamps", () => {
    const result = buildRemoteCatalogProjects(
      snapshot(
        [project("a", "Alpha")],
        [
          thread("10", "a", {
            createdAt: "2026-10-28T10:00:10.000Z",
            updatedAt: "2026-10-28T10:05:00.000Z",
            session: { status: "running" },
            hasPendingApprovals: true,
          }),
          thread("20", "a", {
            createdAt: "2026-10-28T10:00:20.000Z",
            updatedAt: "2026-10-28T10:04:00.000Z",
            session: { status: "running" },
          }),
          thread("30", "a", {
            createdAt: "2026-10-28T10:00:30.000Z",
            updatedAt: "2026-10-28T10:00:30.000Z",
            session: { status: "ready" },
          }),
        ],
      ),
    );
    expect(result[0]?.threads.map((entry) => entry.id)).toEqual(["30", "20", "10"]);
  });

  it("honors explicit updated_at ordering using latestUserMessageAt without jumping on streaming updatedAt", () => {
    const result = buildRemoteCatalogProjects(
      snapshot(
        [project("a", "Alpha")],
        [
          thread("10", "a", {
            createdAt: "2026-10-28T10:00:10.000Z",
            latestUserMessageAt: "2026-10-28T10:01:00.000Z",
            updatedAt: "2026-10-28T10:59:00.000Z",
            session: { status: "running" },
          }),
          thread("20", "a", {
            createdAt: "2026-10-28T10:00:20.000Z",
            latestUserMessageAt: "2026-10-28T10:03:00.000Z",
            updatedAt: "2026-10-28T10:03:00.000Z",
            session: { status: "ready" },
          }),
        ],
      ),
      { sortOrder: "updated_at", attentionFirst: false },
    );
    expect(result[0]?.threads.map((entry) => entry.id)).toEqual(["20", "10"]);
  });

  it("drops archived threads and nests sub-agent threads under their parent", () => {
    const result = buildRemoteCatalogProjects(
      snapshot(
        [project("a", "Alpha")],
        [
          thread("10", "a"),
          thread("11", "a", { archivedAt: "2026-10-28T09:00:00.000Z" }),
          thread("12", "a", { parentThreadId: "10" }),
        ],
      ),
    );
    expect(result[0]?.threads.map((entry) => entry.id)).toEqual(["10"]);
    expect(result[0]?.threads[0]?.children.map((entry) => entry.id)).toEqual(["12"]);
  });

  it("marks running and attention threads", () => {
    const result = buildRemoteCatalogProjects(
      snapshot(
        [project("a", "Alpha")],
        [
          thread("10", "a", { session: { status: "running" } }),
          thread("11", "a", { hasPendingApprovals: true, session: { status: "running" } }),
          thread("12", "a", { session: { status: "ready" } }),
          thread("13", "a", { session: { status: "connecting" } }),
        ],
      ),
    );
    const states = Object.fromEntries(
      result[0]?.threads.map((entry) => [entry.id, entry.state]) ?? [],
    );
    expect(states).toEqual({ "10": "running", "11": "attention", "12": "idle", "13": "running" });
  });

  it("leaves out snoozed chats, side chats and hidden automation runs like the local list", () => {
    const snapshotWithExtras = snapshot(
      [project("a", "Alpha")],
      [
        thread("10", "a"),
        thread("11", "a", { snoozedUntil: "2026-10-30T09:00:00.000Z" }),
        thread("12", "a", { sidechatSourceThreadId: "10" }),
        thread("13", "a", { creationSource: "automation_run" }),
        thread("14", "a", { creationSource: "automation_run", isPinned: true }),
      ],
    );
    const ids = (hideAutomationRunThreads: boolean) =>
      buildRemoteCatalogProjects(snapshotWithExtras, {
        hideAutomationRunThreads,
      })[0]?.threads.map((entry) => entry.id);
    expect(ids(false)).toEqual(["14", "13", "10"]);
    expect(ids(true)).toEqual(["14", "10"]);
  });

  it("orders projects by the sidebar's project sort setting", () => {
    const full = snapshot(
      [project("a", "Alpha"), project("b", "Beta")],
      [thread("10", "a"), thread("20", "b")],
    );
    const titles = (projectSortOrder: "manual" | "created_at") =>
      buildRemoteCatalogProjects(full, { projectSortOrder }).map((entry) => entry.title);
    expect(titles("manual")).toEqual(["Alpha", "Beta"]);
    expect(titles("created_at")).toEqual(["Beta", "Alpha"]);
    // A dragged order wins in manual mode; a project it does not know yet follows.
    expect(
      buildRemoteCatalogProjects(full, {
        projectSortOrder: "manual",
        manualProjectOrder: ["b"],
      }).map((entry) => entry.title),
    ).toEqual(["Beta", "Alpha"]);
  });
});

describe("buildRemoteCatalogFromState", () => {
  it("matches the snapshot-built catalog once the snapshot has gone through a host store", () => {
    const base = makeShellSnapshot(makeReadModelThread({}));
    const shellThread = (id: string, projectId: string, extra: Record<string, unknown> = {}) =>
      ({
        ...base.threads[0]!,
        id,
        projectId,
        title: `thread ${id}`,
        createdAt: `2026-10-28T10:00:${id.padStart(2, "0")}.000Z`,
        updatedAt: `2026-10-28T10:00:${id.padStart(2, "0")}.000Z`,
        archivedAt: null,
        parentThreadId: null,
        ...extra,
      }) as unknown as ShellThread;
    const shellProject = (id: string, title: string, kind: ShellProject["kind"] = "project") =>
      ({
        ...base.projects[0]!,
        id,
        title,
        kind,
        workspaceRoot: `/srv/${id}`,
      }) as unknown as ShellProject;
    const full: OrchestrationShellSnapshot = {
      ...base,
      projects: [
        shellProject("b", "Beta"),
        shellProject("a", "Alpha"),
        shellProject("c", "Chats", "chat"),
      ],
      threads: [
        shellThread("10", "a"),
        shellThread("30", "a"),
        shellThread("20", "a", { hasPendingApprovals: true }),
        shellThread("11", "a", { archivedAt: "2026-10-28T09:00:00.000Z" }),
        shellThread("12", "a", { parentThreadId: "10" }),
        shellThread("13", "b"),
      ],
    };

    const state = syncServerShellSnapshot({ ...initialState, hostId: sshHostId("a1b2c3d4") }, full);

    expect(buildRemoteCatalogFromState(state)).toEqual(buildRemoteCatalogProjects(full));
    expect(buildRemoteCatalogFromState(state).map((entry) => entry.title)).toEqual([
      "Alpha",
      "Beta",
    ]);
  });

  it("keeps running and attention activity threads stably ordered by createdAt even past newer idle threads", () => {
    const base = makeShellSnapshot(makeReadModelThread({}));
    const shellProject = (id: string, title: string, kind: ShellProject["kind"] = "project") =>
      ({
        ...base.projects[0]!,
        id,
        title,
        kind,
        workspaceRoot: `/srv/${id}`,
      }) as unknown as ShellProject;
    const shellThread = (id: string, projectId: string, extra: Record<string, unknown> = {}) =>
      ({
        ...base.threads[0]!,
        id,
        projectId,
        title: `thread ${id}`,
        createdAt: `2026-10-28T10:00:${id.padStart(2, "0")}.000Z`,
        updatedAt: `2026-10-28T10:00:${id.padStart(2, "0")}.000Z`,
        archivedAt: null,
        parentThreadId: null,
        session: null,
        ...extra,
      }) as unknown as ShellThread;
    const newerIdleThreads = Array.from({ length: 8 }, (_, index) =>
      shellThread(String(30 + index), "a"),
    );
    const full: OrchestrationShellSnapshot = {
      ...base,
      projects: [shellProject("a", "Alpha")],
      threads: [
        ...newerIdleThreads,
        shellThread("10", "a", {
          createdAt: "2026-10-28T10:00:10.000Z",
          updatedAt: "2026-10-28T10:59:00.000Z",
          hasPendingApprovals: true,
          session: { ...base.threads[0]!.session!, status: "running" },
        }),
        shellThread("20", "a", {
          createdAt: "2026-10-28T10:00:20.000Z",
          updatedAt: "2026-10-28T10:01:00.000Z",
          session: { ...base.threads[0]!.session!, status: "running" },
        }),
        shellThread("15", "a", {
          parentThreadId: "10",
          createdAt: "2026-10-28T10:00:15.000Z",
          updatedAt: "2026-10-28T10:58:00.000Z",
          session: { ...base.threads[0]!.session!, status: "starting" },
        }),
      ],
    };

    const state = syncServerShellSnapshot({ ...initialState, hostId: sshHostId("a1b2c3d4") }, full);
    const activity = buildRemoteActivityThreadsFromState(state);
    expect(activity.map((entry) => entry.id)).toEqual(["20", "15", "10"]);
    expect(activity.map((entry) => entry.state)).toEqual(["running", "running", "attention"]);
    expect(activity.every((entry) => entry.children.length === 0)).toBe(true);
  });
});

describe("remoteHostSidebarStatus", () => {
  const state = (phase: DesktopRemoteSshHostState["phase"]): DesktopRemoteSshHostState => ({
    host: "devbox",
    hostKey: null,
    epoch: 0,
    remoteRoot: ".saint-beta-remote",
    phase,
    message: null,
    localPort: null,
  });

  it("maps phases to a dot state", () => {
    expect(remoteHostSidebarStatus(null)).toBe("offline");
    expect(remoteHostSidebarStatus(state("idle"))).toBe("offline");
    expect(remoteHostSidebarStatus(state("tunneling"))).toBe("connecting");
    expect(remoteHostSidebarStatus(state("reconnecting"))).toBe("connecting");
    expect(remoteHostSidebarStatus(state("connected"))).toBe("connected");
    expect(remoteHostSidebarStatus(state("error"))).toBe("error");
  });
});

describe("a host's hubs", () => {
  const ids = (...values: string[]) => values.map((value) => ThreadId.makeUnsafe(value));
  const base = syncServerShellSnapshot(initialState, makeShellSnapshot(makeReadModelThread({})));
  const baseProject = base.projects[0]!;
  const baseSummary = Object.values(base.sidebarThreadSummaryById)[0]!;
  const summary = (id: string, projectId: string) => ({
    ...baseSummary,
    id: ThreadId.makeUnsafe(id),
    projectId: ProjectId.makeUnsafe(projectId),
    parentThreadId: null,
  });
  const state = {
    projects: [
      { ...baseProject, id: ProjectId.makeUnsafe("hub"), name: "Hub", kind: "group" as const },
      { ...baseProject, id: ProjectId.makeUnsafe("repo"), name: "Repo", kind: "project" as const },
    ],
    sidebarThreadSummaryById: Object.fromEntries(
      [
        summary("coordinator", "hub"),
        summary("hub-chat", "hub"),
        summary("worker", "repo"),
        summary("repo-chat", "repo"),
      ].map((entry) => [entry.id, entry]),
    ),
  };
  const membership = new Map([
    [
      ProjectId.makeUnsafe("hub"),
      { coordinatorThreadId: ThreadId.makeUnsafe("coordinator"), memberThreadIds: ids("worker") },
    ],
  ]);

  it("lists a hub with its chats and its workers, without the coordinator", () => {
    const hubs = buildRemoteHubsFromState(state, membership);
    expect(hubs.map((hub) => hub.id)).toEqual(["hub"]);
    expect(hubs[0]!.threads.map((entry) => entry.id).toSorted()).toEqual(["hub-chat", "worker"]);
  });

  it("knows a hub's chat, its coordinator and its worker from a project's chat", () => {
    const [coordinator, hubChat, worker, repoChat] = ids(
      "coordinator",
      "hub-chat",
      "worker",
      "repo-chat",
    );
    for (const threadId of [coordinator!, hubChat!, worker!]) {
      expect(isHostHubThread(state, membership, threadId)).toBe(true);
    }
    expect(isHostHubThread(state, membership, repoChat!)).toBe(false);
  });
});
