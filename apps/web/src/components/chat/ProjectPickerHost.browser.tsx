// FILE: ProjectPickerHost.browser.tsx
// Purpose: In an empty chat of a connected host, the project picker offers that host's projects and
//          this computer's, and starts the chat on the computer that owns the picked one.
// Layer: Vitest browser tests

import "../../index.css";

import { ProjectId, type DesktopRemoteSshState } from "@saint/contracts";
import { LOCAL_HOST_ID, sshHostId } from "@saint/shared/hostId";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { afterEach, expect, it, vi } from "vitest";
import { page } from "vitest/browser";
import { render } from "vitest-browser-react";

const fixture = vi.hoisted(() => ({ ssh: null as unknown }));
vi.mock("~/hooks/useRemoteSshState", async (importOriginal) => ({
  ...(await importOriginal<typeof import("~/hooks/useRemoteSshState")>()),
  useRemoteSshState: () => fixture.ssh,
}));

import { HostScope } from "~/hosts/hostScope";
import { hostStores } from "~/hosts/hostStores";
import { makeState, makeThread } from "~/storeTestFixtures";
import { ProjectPicker } from "./ProjectPicker";

const HOST = sshHostId("a1b2c3d4");
const HERE = ProjectId.makeUnsafe("project-here");
const THERE = ProjectId.makeUnsafe("project-there");

afterEach(() => hostStores.remove(HOST));

it("switches a host chat between the host's projects and this computer's", async () => {
  fixture.ssh = {
    hosts: [
      { host: "build-box", hostKey: "a1b2c3d4", phase: "connected", localPort: 4000, epoch: 1 },
    ],
    savedHosts: [],
  } as unknown as DesktopRemoteSshState;
  const state = makeState(makeThread());
  const base = state.projects[0]!;
  hostStores.get(LOCAL_HOST_ID).setState({
    ...state,
    projects: [{ ...base, id: HERE, name: "here", cwd: "/home/me/here" }],
  });
  hostStores.get(HOST).setState({
    ...state,
    projects: [{ ...base, id: THERE, name: "there", cwd: "/srv/there" }],
  });
  hostStores.setStatus(HOST, "live");
  const onSelectProject = vi.fn();
  const start = vi.fn(async () => undefined);
  const startInNewProject = vi.fn(async () => undefined);
  const screen = await render(
    <QueryClientProvider client={new QueryClient()}>
      <HostScope hostId={HOST}>
        <ProjectPicker
          selectionMode="project"
          onSelectProject={onSelectProject}
          onResetToHome={vi.fn()}
          hostThreads={{ start, startInNewProject }}
        />
      </HostScope>
    </QueryClientProvider>,
  );
  const trigger = page.getByTestId("project-picker-trigger");

  await trigger.click();
  await page.getByRole("option", { name: "there" }).click();
  expect(onSelectProject).toHaveBeenCalledWith(THERE);
  expect(start).not.toHaveBeenCalled();

  await trigger.click();
  await page.getByRole("option", { name: "here", exact: false }).last().click();
  expect(start).toHaveBeenCalledWith(LOCAL_HOST_ID, expect.any(String), HERE);

  // A new project in a host chat is a folder on that host.
  await trigger.click();
  await page.getByRole("button", { name: "New project" }).click();
  expect(startInNewProject).toHaveBeenCalledWith(HOST, "build-box");
  await screen.unmount();
});
