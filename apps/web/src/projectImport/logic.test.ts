import { ProjectId, type ProjectImportProject } from "@saint/contracts";
import { describe, expect, it } from "vitest";
import {
  buildProjectImportQueue,
  forEachProjectImportItem,
  projectImportItemKey,
  selectableProjectImportKeys,
} from "./logic";

const project: ProjectImportProject = {
  key: "folder:/code/saint",
  title: "Saint",
  workspaceRoot: "/code/saint",
  directoryExists: true,
  existingProjectId: ProjectId.makeUnsafe("existing"),
  providers: ["codex", "claudeAgent"],
  threads: [
    {
      key: "codex:one",
      provider: "codex",
      title: "One",
      cwd: "/code/saint",
      createdAt: "2026-09-01T00:00:00.000Z",
      updatedAt: "2026-09-01T00:00:00.000Z",
      archived: false,
      alreadyImported: false,
    },
    {
      key: "claude:two",
      provider: "claudeAgent",
      title: "Two",
      cwd: "/code/saint",
      createdAt: "2026-09-01T00:00:00.000Z",
      updatedAt: "2026-09-01T00:00:00.000Z",
      archived: true,
      alreadyImported: false,
    },
    {
      key: "codex:three",
      provider: "codex",
      title: "Three",
      cwd: "/code/saint",
      createdAt: "2026-09-01T00:00:00.000Z",
      updatedAt: "2026-09-01T00:00:00.000Z",
      archived: false,
      alreadyImported: true,
    },
  ],
};

describe("project import selection", () => {
  it("skips duplicates and archived selections when the archive filter is off", () => {
    const selected = new Set(
      project.threads.map((thread) => projectImportItemKey(project.key, thread.key)),
    );
    const queue = buildProjectImportQueue({
      projects: [project],
      selected,
      includeArchived: false,
      workspaceRoots: {},
    });
    expect(queue.map((item) => item.input)).toEqual([
      { projectKey: project.key, threadKey: "codex:one", spaceId: null },
    ]);
    expect(
      buildProjectImportQueue({
        projects: [project],
        selected,
        includeArchived: true,
        workspaceRoots: {},
      }),
    ).toHaveLength(2);
  });

  it("links empty folders once and passes explicit moved-folder destinations", () => {
    const empty = { ...project, threads: [], existingProjectId: null };
    const selected = new Set(selectableProjectImportKeys(empty, false));
    expect(
      buildProjectImportQueue({
        projects: [empty],
        selected,
        includeArchived: false,
        workspaceRoots: { [empty.key]: " /code/moved " },
      }),
    ).toMatchObject([
      { workspaceRoot: "/code/moved", input: { threadKey: null, workspaceRoot: "/code/moved" } },
    ]);
    expect(
      selectableProjectImportKeys(
        { ...empty, existingProjectId: project.existingProjectId },
        false,
      ),
    ).toEqual([]);
  });

  it("does not conflate provider conversation ids or delimiter-containing project keys", () => {
    expect(projectImportItemKey("a:b", "c")).not.toBe(projectImportItemKey("a", "b:c"));
    expect(projectImportItemKey(project.key, "codex:one")).not.toBe(
      projectImportItemKey(project.key, "claude:one"),
    );
  });
});

function settle() {
  return new Promise<void>((resolve) => setTimeout(resolve, 0));
}

function gate() {
  const releases: Array<() => void> = [];
  const started: number[] = [];
  let inFlight = 0;
  let peak = 0;
  const run = (item: number) => {
    started.push(item);
    inFlight += 1;
    peak = Math.max(peak, inFlight);
    return new Promise<void>((resolve) => {
      releases.push(() => {
        inFlight -= 1;
        resolve();
      });
    });
  };
  return { releases, started, run, peak: () => peak };
}

describe("forEachProjectImportItem", () => {
  it("starts items in order and never exceeds the limit", async () => {
    const { releases, started, run, peak } = gate();
    const done = forEachProjectImportItem([0, 1, 2, 3, 4, 5, 6], 3, () => false, run);
    await settle();
    expect(started).toEqual([0, 1, 2]);
    while (releases.length > 0) {
      releases.shift()!();
      await settle();
    }
    await done;
    expect(started).toEqual([0, 1, 2, 3, 4, 5, 6]);
    expect(peak()).toBe(3);
  });

  it("lets started items finish after a stop without starting more", async () => {
    const { releases, started, run } = gate();
    let stopped = false;
    const done = forEachProjectImportItem([0, 1, 2, 3, 4], 2, () => stopped, run);
    await settle();
    stopped = true;
    for (const release of releases.splice(0)) release();
    await done;
    expect(started).toEqual([0, 1]);
  });

  it("resolves at once for an empty queue", async () => {
    const { started, run } = gate();
    await forEachProjectImportItem([], 4, () => false, run);
    expect(started).toEqual([]);
  });
});
