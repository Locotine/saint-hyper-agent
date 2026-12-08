// FILE: WorkspaceFilePreview.video.browser.tsx
// Purpose: Browser regressions for in-app video previews across local and remote hosts.
// Layer: Focused component integration tests

import "../index.css";

import type { NativeApi } from "@saint/contracts";
import { sshHostId } from "@saint/shared/hostId";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { afterEach, expect, it, vi } from "vitest";
import { render } from "vitest-browser-react";

import { HostScope } from "~/hosts/hostScope";
import { WorkspaceFilePreview } from "./WorkspaceFilePreview";

function installNativeApi(api: NativeApi): () => void {
  const previousDescriptor = Object.getOwnPropertyDescriptor(window, "nativeApi");
  Object.defineProperty(window, "nativeApi", {
    configurable: true,
    value: api,
  });
  return () => {
    if (previousDescriptor) {
      Object.defineProperty(window, "nativeApi", previousDescriptor);
    } else {
      Reflect.deleteProperty(window, "nativeApi");
    }
  };
}

function makeQueryClient() {
  return new QueryClient({
    defaultOptions: {
      queries: { retry: false },
    },
  });
}

afterEach(() => {
  document.body.innerHTML = "";
});

it("renders a native video player for .mp4 files without calling projects.readFile", async () => {
  const readFile = vi.fn();
  const restoreNativeApi = installNativeApi({
    projects: { readFile },
  } as unknown as NativeApi);

  try {
    await render(
      <QueryClientProvider client={makeQueryClient()}>
        <WorkspaceFilePreview workspaceRoot="/repo" filePath="recordings/demo.mp4" />
      </QueryClientProvider>,
    );

    const video = document.querySelector<HTMLVideoElement>("video.local-video-preview__video");
    expect(video).not.toBeNull();
    expect(video?.controls).toBe(true);
    expect(video?.src).toContain("/api/local-image");
    expect(video?.src).toContain("path=recordings%2Fdemo.mp4");
    expect(video?.src).toContain("cwd=%2Frepo");
    expect(readFile).not.toHaveBeenCalled();
  } finally {
    restoreNativeApi();
  }
});

it("shows the remote offline card and hides local Open-in-editor for disconnected remote videos", async () => {
  const remoteHost = sshHostId("a1b2c3d4");
  await render(
    <QueryClientProvider client={makeQueryClient()}>
      <HostScope hostId={remoteHost}>
        <WorkspaceFilePreview workspaceRoot="/srv/app" filePath="smoke.webm" />
      </HostScope>
    </QueryClientProvider>,
  );

  expect(document.body.textContent).toContain("Host offline");
  expect(document.body.textContent).toContain("Connect host to view video");
  expect(document.querySelector('button[aria-label="Download file"]')).not.toBeNull();
  expect(document.querySelector('[aria-label="Open in editor"]')).toBeNull();
});
