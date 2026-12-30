// FILE: hostProjectRuns.test.ts
// Purpose: A host's dev servers reach the run store under that host only, and leave with it.
// Layer: Web host connections test

import { ProjectId, type ProjectDevServer, type ProjectDevServerEvent } from "@saint/contracts";
import { scopeLocalProject, scopeProject, type HostId } from "@saint/shared/hostId";
import { beforeEach, describe, expect, it, vi } from "vitest";

import { useProjectRunStore } from "../projectRunStore";
import { createHostProjectRunsSync, type HostProjectRunsApi } from "./hostProjectRuns";

const HOST = "ssh:0a1b2c3d" as HostId;
const PROJECT = ProjectId.makeUnsafe("project-1");
const OTHER = ProjectId.makeUnsafe("project-2");

const server = (projectId: ProjectId, cwd: string): ProjectDevServer => ({
  projectId,
  command: "bun dev",
  cwd,
  pid: 42,
  startedAt: "2026-07-20T00:00:00.000Z",
  status: "running",
});

function fakeApi(seed: Promise<{ servers: ProjectDevServer[] }>) {
  const listeners = new Set<(event: ProjectDevServerEvent) => void>();
  const api: HostProjectRunsApi = {
    projects: {
      listDevServers: () => seed,
      onDevServerEvent: (listener) => {
        listeners.add(listener);
        return () => listeners.delete(listener);
      },
    },
  };
  return {
    api,
    listeners,
    emit: (event: ProjectDevServerEvent) => listeners.forEach((listener) => listener(event)),
  };
}

const runs = () => useProjectRunStore.getState().runsByProjectId;

beforeEach(() => {
  useProjectRunStore.setState({ runsByProjectId: {} });
  useProjectRunStore.getState().replaceAll([server(PROJECT, "/local")]);
});

describe("createHostProjectRunsSync", () => {
  it("seeds and follows the host beside this computer's run of the same project id", async () => {
    const host = fakeApi(Promise.resolve({ servers: [server(PROJECT, "/remote")] }));
    const onChange = vi.fn();
    const sync = createHostProjectRunsSync({ api: () => host.api, onChange });
    sync.start(HOST);
    await vi.waitFor(() => expect(onChange).toHaveBeenCalledWith(HOST));
    expect(runs()[scopeProject(HOST, PROJECT)]?.cwd).toBe("/remote");
    expect(runs()[scopeLocalProject(PROJECT)]?.cwd).toBe("/local");

    host.emit({ type: "upserted", server: server(OTHER, "/other") });
    expect(runs()[scopeProject(HOST, OTHER)]?.cwd).toBe("/other");
    host.emit({ type: "removed", projectId: PROJECT, reason: "exited" });
    expect(Object.keys(runs()).toSorted()).toEqual([
      scopeLocalProject(PROJECT),
      scopeProject(HOST, OTHER),
    ]);
  });

  it("listens once per connection and drops the runs of a host that goes away", async () => {
    let answer: (value: { servers: ProjectDevServer[] }) => void = () => undefined;
    const host = fakeApi(new Promise((resolve) => (answer = resolve)));
    const sync = createHostProjectRunsSync({ api: () => host.api, onChange: () => undefined });
    sync.start(HOST);
    sync.start(HOST);
    expect(host.listeners.size).toBe(1);
    host.emit({ type: "snapshot", servers: [server(PROJECT, "/remote")] });

    sync.stop(HOST);
    expect(host.listeners.size).toBe(0);
    // A reply that was still on its way must not bring the host's runs back.
    answer({ servers: [server(PROJECT, "/remote")] });
    await Promise.resolve();
    await Promise.resolve();
    expect(Object.keys(runs())).toEqual([scopeLocalProject(PROJECT)]);
  });
});
