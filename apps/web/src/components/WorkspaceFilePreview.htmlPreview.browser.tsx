// FILE: WorkspaceFilePreview.htmlPreview.browser.tsx
// Purpose: Browser regression for rendered HTML previews — HTML opens in a
//          sandboxed frame served by the server's preview route, without the
//          size-capped text read, and Source still shows the markup.
// Layer: Focused component integration tests

import "../index.css";

import type {
  DesktopPageFramePlaceInput,
  NativeApi,
  ProjectReadFileInput,
  ProjectReadFileResult,
} from "@saint/contracts";
import { WS_METHODS } from "@saint/contracts";
import { sshHostId } from "@saint/shared/hostId";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { page } from "vitest/browser";
import { afterEach, expect, it, vi } from "vitest";
import { render } from "vitest-browser-react";

import { hostConnections } from "~/hosts/hostConnectionRegistry";
import { HostScope } from "~/hosts/hostScope";
import { notifyNativeSurfaceOcclusionChange } from "~/lib/nativeSurfaceOcclusion";
import type { WsTransport } from "~/wsTransport";
import { WorkspaceFilePreview } from "./WorkspaceFilePreview";

const WORKSPACE_ROOT = "/Users/tester/project";
const FILE = "out/report page.html";

function installNativeApi(api: NativeApi): () => void {
  const previousDescriptor = Object.getOwnPropertyDescriptor(window, "nativeApi");
  Object.defineProperty(window, "nativeApi", { configurable: true, value: api });
  return () => {
    if (previousDescriptor) Object.defineProperty(window, "nativeApi", previousDescriptor);
    else Reflect.deleteProperty(window, "nativeApi");
  };
}

afterEach(() => {
  document.body.innerHTML = "";
});

it("renders HTML in a sandboxed preview frame and keeps Source one click away", async () => {
  const readFile = vi.fn(
    async (input: { relativePath: string }): Promise<ProjectReadFileResult> => ({
      relativePath: input.relativePath,
      contents: "<h1>Report</h1>\n",
      truncated: false,
      version: `sha256:${"1".repeat(64)}`,
      encoding: "utf8",
      lineEnding: "lf",
    }),
  );
  const createHtmlPreviewGrant = vi.fn(async () => ({
    grant: "grant-123",
    entryName: "report page.html",
  }));
  const restoreNativeApi = installNativeApi({
    projects: { readFile, createHtmlPreviewGrant },
  } as unknown as NativeApi);
  const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });

  try {
    await render(
      <QueryClientProvider client={queryClient}>
        <WorkspaceFilePreview workspaceRoot={WORKSPACE_ROOT} filePath={FILE} />
      </QueryClientProvider>,
    );

    await vi.waitFor(() => expect(document.querySelector("iframe")).not.toBeNull());
    const iframe = document.querySelector("iframe")!;
    expect(iframe.title).toBe("report page.html");
    expect(iframe.getAttribute("src")).toContain("/api/html-preview/grant-123/report%20page.html");
    expect(iframe.getAttribute("sandbox")).toContain("allow-scripts");
    expect(iframe.getAttribute("sandbox")).not.toContain("allow-same-origin");
    const ownTab = page.getByRole("link", { name: "Open in new tab" }).element();
    expect(ownTab.getAttribute("href")).toBe(iframe.getAttribute("src"));
    expect(ownTab.getAttribute("target")).toBe("_blank");
    expect(ownTab.getAttribute("rel")).toContain("noopener");
    expect(createHtmlPreviewGrant).toHaveBeenCalledWith({
      path: `${WORKSPACE_ROOT}/${FILE}`,
    });
    expect(readFile).not.toHaveBeenCalled();

    await page.getByRole("radio", { name: "Source" }).click();
    await expect.element(page.getByText("<h1>Report</h1>")).toBeVisible();
    expect(readFile).toHaveBeenCalled();
  } finally {
    restoreNativeApi();
  }
});

it("gives the page its own web view in the desktop app, hidden under menus", async () => {
  const place = vi.fn(async (_input: DesktopPageFramePlaceInput) => {});
  const close = vi.fn(async (_input: { id: string }) => {});
  const restoreNativeApi = installNativeApi({
    projects: {
      createHtmlPreviewGrant: async () => ({ grant: "grant-9", entryName: "a.html" }),
    },
  } as unknown as NativeApi);
  Object.defineProperty(window, "desktopBridge", {
    configurable: true,
    value: { pageFrames: { place, close }, setTheme: async () => {} },
  });
  try {
    const screen = await render(
      <QueryClientProvider client={new QueryClient()}>
        <div style={{ display: "flex", width: 600, height: 500 }}>
          <WorkspaceFilePreview workspaceRoot={WORKSPACE_ROOT} filePath="a.html" />
        </div>
      </QueryClientProvider>,
    );
    await vi.waitFor(() => expect(place).toHaveBeenCalled());
    const first = place.mock.calls[0]![0];
    expect(document.querySelector("iframe")).toBeNull();
    expect(first.url).toContain("/api/html-preview/grant-9/a.html");
    expect(first.url).not.toContain("token=");
    expect(first.bounds?.width).toBeCloseTo(600, 0);

    const menu = document.createElement("div");
    menu.dataset.slot = "dialog-popup";
    menu.style.cssText = "position:fixed;inset:0;z-index:99;background:red";
    document.body.append(menu);
    notifyNativeSurfaceOcclusionChange();
    await vi.waitFor(() => expect(place.mock.lastCall![0].bounds).toBeNull());
    menu.remove();
    notifyNativeSurfaceOcclusionChange();
    await vi.waitFor(() => expect(place.mock.lastCall![0].bounds).not.toBeNull());

    await screen.unmount();
    await vi.waitFor(() => expect(close).toHaveBeenCalledWith({ id: first.id }));
  } finally {
    Reflect.deleteProperty(window, "desktopBridge");
    restoreNativeApi();
  }
});

it("shows a large file and a binary file part by part", async () => {
  const readFile = vi.fn(async (input: ProjectReadFileInput): Promise<ProjectReadFileResult> => {
    const base = {
      relativePath: input.relativePath,
      truncated: true,
      version: null,
      encoding: null,
      lineEnding: null,
    };
    const binary = input.relativePath.endsWith(".bin");
    if (input.part === undefined) {
      if (binary) throw new Error("File appears to be binary.");
      return { ...base, contents: "start" };
    }
    const part = { index: input.part, count: 3, size: 3_000_000, binary };
    return { ...base, contents: `part number ${input.part + 1}`, part };
  });
  const restoreNativeApi = installNativeApi({
    projects: { readFile, resolveOutOfRootFileReference: async () => ({ fullPath: null }) },
  } as unknown as NativeApi);
  const client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
  const view = (filePath: string) => (
    <QueryClientProvider client={client}>
      <WorkspaceFilePreview workspaceRoot={WORKSPACE_ROOT} filePath={filePath} editable />
    </QueryClientProvider>
  );
  try {
    const screen = await render(view("big.log"));
    await expect.element(page.getByText("Large file, shown in parts · 2.9 MB")).toBeVisible();
    await expect.element(page.getByText("part number 1")).toBeVisible();
    await page.getByRole("button", { name: "Next part" }).click();
    await expect.element(page.getByText("part number 2")).toBeVisible();
    await page.getByRole("textbox", { name: "Current page" }).fill("3");
    await page.getByText("Large file, shown in parts").click();
    await expect.element(page.getByText("part number 3")).toBeVisible();
    await expect.element(page.getByRole("button", { name: "Next part" })).toBeDisabled();

    await screen.rerender(view("data.bin"));
    await expect.element(page.getByText("Binary file, shown as hex · 2.9 MB")).toBeVisible();
    await expect.element(page.getByText("part number 1")).toBeVisible();
    expect(document.body.textContent).not.toContain("appears to be binary");
  } finally {
    restoreNativeApi();
  }
});

function makeFakeRemoteTransport(
  request: (method: string, params: unknown) => Promise<unknown>,
  url: string,
): WsTransport {
  return {
    explicitUrl: url,
    request,
    subscribe: vi.fn(() => () => {}),
    subscribeProjectFileChange: vi.fn(() => () => {}),
    subscribeProjectWorkspaceChange: vi.fn(() => () => {}),
    onShellStreamFailure: vi.fn(() => () => {}),
    onThreadStreamFailure: vi.fn(() => () => {}),
    onStateChange: vi.fn(() => () => {}),
    getState: vi.fn(() => ({ status: "connected" })),
    getCompatibility: vi.fn(() => null),
  } as unknown as WsTransport;
}

it("shows heavy pages and large files of a remote host from that host's server", async () => {
  const remoteHost = sshHostId("abcd1234");
  const request = vi.fn(async (method: string, params: unknown) => {
    if (method === WS_METHODS.projectsCreateHtmlPreviewGrant) {
      return { grant: "remote-grant", entryName: "heavy.html" };
    }
    const input = params as ProjectReadFileInput;
    return {
      relativePath: input.relativePath,
      contents: input.part === undefined ? "start" : `remote part ${input.part + 1}`,
      truncated: true,
      version: null,
      encoding: null,
      lineEnding: null,
      ...(input.part === undefined
        ? {}
        : { part: { index: input.part, count: 2, size: 2_000_000, binary: false } }),
    };
  });
  const transport = makeFakeRemoteTransport(request, "ws://127.0.0.1:49224/ws?token=remote");
  vi.spyOn(hostConnections, "peek").mockImplementation((hostId) =>
    hostId === remoteHost ? transport : undefined,
  );
  const place = vi.fn(async (_input: DesktopPageFramePlaceInput) => {});
  Object.defineProperty(window, "desktopBridge", {
    configurable: true,
    value: { pageFrames: { place, close: async () => {} }, setTheme: async () => {} },
  });
  const client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
  const view = (filePath: string) => (
    <QueryClientProvider client={client}>
      <HostScope hostId={remoteHost}>
        <div style={{ display: "flex", width: 600, height: 500 }}>
          <WorkspaceFilePreview workspaceRoot="/srv/app" filePath={filePath} />
        </div>
      </HostScope>
    </QueryClientProvider>
  );
  try {
    const screen = await render(view("heavy.html"));
    await vi.waitFor(() => expect(place).toHaveBeenCalled());
    expect(place.mock.calls[0]![0].url).toBe(
      "http://127.0.0.1:49224/api/html-preview/remote-grant/heavy.html",
    );
    await screen.rerender(view("big.log"));
    await expect.element(page.getByText("remote part 1")).toBeVisible();
    await page.getByRole("button", { name: "Next part" }).click();
    await expect.element(page.getByText("remote part 2")).toBeVisible();
    await screen.unmount();
  } finally {
    Reflect.deleteProperty(window, "desktopBridge");
    vi.restoreAllMocks();
  }
});
