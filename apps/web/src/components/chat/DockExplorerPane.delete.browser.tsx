// FILE: DockExplorerPane.delete.browser.tsx
// Purpose: Browser regressions verifying that deleting an open file or its parent
//          folder automatically closes its viewer tab without ENOENT errors on
//          both local and connected remote SSH hosts.
// Layer: Focused component integration tests

import "../../index.css";

import {
  ThreadId,
  WS_METHODS,
  type NativeApi,
  type ProjectFileChangeEvent,
  type ProjectFileSystemEntry,
  type ProjectReadFileResult,
  type ProjectWatchFileInput,
} from "@saint/contracts";
import { sshHostId } from "@saint/shared/hostId";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { page } from "vitest/browser";
import { afterEach, expect, it, vi } from "vitest";
import { cleanup, render } from "vitest-browser-react";

import { useDockExplorerBrowseStore } from "~/dockExplorerBrowseStore";
import { hostConnections } from "~/hosts/hostConnectionRegistry";
import { HostScope } from "~/hosts/hostScope";
import { DOCK_EXPLORER_PREVIEW_MODE_STORAGE_KEY } from "~/lib/filePreviewMode";
import type { WsTransport } from "~/wsTransport";
import { editorEntry } from "../codeEditor/editorModels";
import { monaco } from "../codeEditor/editorRuntime";
import { DockExplorerPane } from "./DockExplorerPane";

function makeReadFileResult(relativePath: string, contents: string): ProjectReadFileResult {
  return {
    relativePath,
    contents,
    truncated: false,
    version: `sha256:${"1".repeat(64)}`,
    encoding: "utf8",
    lineEnding: "lf",
  };
}

function makeFakeRemoteTransport(input: {
  request: (method: string, params: unknown) => Promise<unknown>;
  subscribeProjectFileChange?: (
    watchInput: ProjectWatchFileInput,
    listener: (event: ProjectFileChangeEvent) => void,
  ) => () => void;
}): WsTransport {
  return {
    explicitUrl: "ws://127.0.0.1:49225/ws?token=remote",
    request: input.request,
    subscribe: vi.fn(() => () => {}),
    subscribeProjectFileChange: vi.fn(input.subscribeProjectFileChange ?? (() => () => {})),
    subscribeProjectWorkspaceChange: vi.fn(() => () => {}),
    onShellStreamFailure: vi.fn(() => () => {}),
    onThreadStreamFailure: vi.fn(() => () => {}),
    onStateChange: vi.fn(() => () => {}),
    getState: vi.fn(() => ({ status: "connected" })),
    getCompatibility: vi.fn(() => null),
  } as unknown as WsTransport;
}

function installNativeApi(api: NativeApi): () => void {
  const previousDescriptor = Object.getOwnPropertyDescriptor(window, "nativeApi");
  Object.defineProperty(window, "nativeApi", { configurable: true, value: api });
  return () => {
    if (previousDescriptor) Object.defineProperty(window, "nativeApi", previousDescriptor);
    else Reflect.deleteProperty(window, "nativeApi");
  };
}

let restoreNativeApi: (() => void) | undefined;
const queryClients: QueryClient[] = [];

function makeQueryClient() {
  const client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
  queryClients.push(client);
  return client;
}

afterEach(async () => {
  await cleanup();
  vi.restoreAllMocks();
  restoreNativeApi?.();
  restoreNativeApi = undefined;
  for (const model of monaco.editor.getModels()) {
    const entry = editorEntry(model);
    entry?.session?.pause();
    entry?.dispose();
  }
  for (const client of queryClients.splice(0)) client.clear();
  localStorage.removeItem(DOCK_EXPLORER_PREVIEW_MODE_STORAGE_KEY);
  useDockExplorerBrowseStore.setState({ browseStateByThreadId: {} });
  document.body.innerHTML = "";
});

it("closes an open local file tab and its parent folder's tabs when deleted in Explorer", async () => {
  const files = new Map<string, string>([
    [".abc", "temporary file\n"],
    ["keep.txt", "keep me\n"],
    ["docs/note.txt", "nested note\n"],
  ]);
  const deleted = new Set<string>();
  const listDirectories = vi.fn(async ({ relativePath }: { relativePath: string }) => {
    if (relativePath === "docs") {
      return {
        entries: deleted.has("docs")
          ? []
          : [{ path: "docs/note.txt", name: "note.txt", kind: "file" as const }],
      };
    }
    const entries: ProjectFileSystemEntry[] = [];
    if (!deleted.has("docs")) {
      entries.push({ path: "docs", name: "docs", kind: "directory", hasChildren: true });
    }
    if (!deleted.has(".abc")) entries.push({ path: ".abc", name: ".abc", kind: "file" });
    if (!deleted.has("keep.txt"))
      entries.push({ path: "keep.txt", name: "keep.txt", kind: "file" });
    return { entries };
  });
  const readFile = vi.fn(async ({ relativePath }: { relativePath: string }) => {
    if (deleted.has(relativePath) || (relativePath.startsWith("docs/") && deleted.has("docs"))) {
      throw new Error(
        `workspaceFileSystem.realpath failed for /repo: ENOENT: no such file or directory, realpath '/repo/${relativePath}'`,
      );
    }
    return makeReadFileResult(relativePath, files.get(relativePath) ?? "");
  });
  const deleteEntry = vi.fn(async ({ relativePath }: { relativePath: string }) => {
    deleted.add(relativePath);
    return {
      relativePath,
      kind: relativePath === "docs" ? ("directory" as const) : ("file" as const),
    };
  });
  const onDeletePaths = vi.fn();

  restoreNativeApi = installNativeApi({
    contextMenu: { show: vi.fn().mockResolvedValue("delete") },
    dialogs: { confirm: vi.fn().mockResolvedValue(true) },
    projects: {
      listDirectories,
      readFile,
      deleteEntry,
      searchEntries: vi.fn().mockResolvedValue({ entries: [], truncated: false }),
    },
  } as unknown as NativeApi);

  await render(
    <QueryClientProvider client={makeQueryClient()}>
      <div style={{ width: 1_000, height: 560, display: "flex" }}>
        <DockExplorerPane
          threadId={ThreadId.makeUnsafe("local-delete")}
          workspaceRoot="/repo"
          isVisible
          onDeletePaths={onDeletePaths}
        />
      </div>
    </QueryClientProvider>,
  );

  // Open keep.txt, docs/note.txt, and .abc.
  await page.getByTitle("keep.txt", { exact: true }).click();
  await page.getByTitle("docs", { exact: true }).click();
  await page.getByTitle("docs/note.txt", { exact: true }).click();
  await page.getByTitle(".abc", { exact: true }).click();
  await expect
    .element(page.getByRole("tab", { name: ".abc" }))
    .toHaveAttribute("aria-selected", "true");

  // Deleting .abc closes its tab without showing an ENOENT banner.
  await page.getByRole("button", { name: ".abc", exact: true }).click({ button: "right" });
  await expect.poll(() => deleteEntry.mock.calls.length).toBe(1);
  await expect.element(page.getByRole("tab", { name: ".abc" })).not.toBeInTheDocument();
  expect(onDeletePaths).toHaveBeenCalledWith([".abc"]);
  expect(document.body.textContent).not.toContain("ENOENT");

  // Deleting the docs folder closes the nested docs/note.txt tab while keeping keep.txt open.
  await page.getByRole("button", { name: "docs", exact: true }).click({ button: "right" });
  await expect.poll(() => deleteEntry.mock.calls.length).toBe(2);
  await expect.element(page.getByRole("tab", { name: "note.txt" })).not.toBeInTheDocument();
  await expect
    .element(page.getByRole("tab", { name: "keep.txt" }))
    .toHaveAttribute("aria-selected", "true");
  expect(document.body.textContent).not.toContain("ENOENT");
});

it("closes an open remote SSH file tab on Explorer delete, watcher delete, and focus ENOENT", async () => {
  const remoteHost = sshHostId("c0ffee12");
  const cwd = "/home/ubuntu/projects/livepage-viper";
  const deleted = new Set<string>();
  const fileWatchListeners = new Map<string, (event: ProjectFileChangeEvent) => void>();

  const remoteRequest = vi.fn(async (method: string, params: unknown) => {
    if (method === WS_METHODS.projectsListDirectories) {
      const entries: ProjectFileSystemEntry[] = [];
      if (!deleted.has(".abc")) entries.push({ path: ".abc", name: ".abc", kind: "file" });
      if (!deleted.has("second.txt")) {
        entries.push({ path: "second.txt", name: "second.txt", kind: "file" });
      }
      if (!deleted.has("third.txt")) {
        entries.push({ path: "third.txt", name: "third.txt", kind: "file" });
      }
      return { entries };
    }
    if (method === WS_METHODS.projectsReadFile) {
      const { relativePath } = params as { relativePath: string };
      if (deleted.has(relativePath)) {
        throw new Error(
          `workspaceFileSystem.realpath failed for ${cwd}: ENOENT: no such file or directory, realpath '${cwd}/${relativePath}'`,
        );
      }
      return makeReadFileResult(relativePath, `contents of ${relativePath}\n`);
    }
    if (method === WS_METHODS.projectsDeleteEntry) {
      const { relativePath } = params as { relativePath: string };
      deleted.add(relativePath);
      return { relativePath, kind: "file" as const };
    }
    if (method === WS_METHODS.projectsSearchEntries) {
      return { entries: [], truncated: false };
    }
    if (method === WS_METHODS.gitStatus || method === WS_METHODS.gitReadWorkingTreeDiff) {
      return { patch: "", truncated: false };
    }
    throw new Error(`Unexpected remote RPC: ${method}`);
  });

  const fakeRemoteTransport = makeFakeRemoteTransport({
    request: remoteRequest,
    subscribeProjectFileChange: (watchInput, listener) => {
      fileWatchListeners.set(watchInput.relativePath, listener);
      return () => {
        if (fileWatchListeners.get(watchInput.relativePath) === listener) {
          fileWatchListeners.delete(watchInput.relativePath);
        }
      };
    },
  });
  vi.spyOn(hostConnections, "peek").mockImplementation((hostId) =>
    hostId === remoteHost ? fakeRemoteTransport : undefined,
  );
  restoreNativeApi = installNativeApi({
    contextMenu: { show: vi.fn().mockResolvedValue("delete") },
    dialogs: { confirm: vi.fn().mockResolvedValue(true) },
    projects: {
      listDirectories: vi.fn(),
      readFile: vi.fn(),
      deleteEntry: vi.fn(),
    },
  } as unknown as NativeApi);

  await render(
    <QueryClientProvider client={makeQueryClient()}>
      <HostScope hostId={remoteHost}>
        <div style={{ width: 1_000, height: 560, display: "flex" }}>
          <DockExplorerPane
            threadId={ThreadId.makeUnsafe("remote-delete")}
            workspaceRoot={cwd}
            isVisible
          />
        </div>
      </HostScope>
    </QueryClientProvider>,
  );

  // 1) Explorer right-click delete on a remote host closes .abc cleanly.
  await page.getByTitle(".abc", { exact: true }).click();
  await expect
    .element(page.getByRole("tab", { name: ".abc" }))
    .toHaveAttribute("aria-selected", "true");
  await page.getByRole("button", { name: ".abc", exact: true }).click({ button: "right" });
  await expect.element(page.getByRole("tab", { name: ".abc" })).not.toBeInTheDocument();
  await expect.element(page.getByText("Select a file from the tree to view it.")).toBeVisible();
  expect(document.body.textContent).not.toContain("ENOENT");

  // 2) External watcher `{ type: "deleted" }` on a remote host closes second.txt cleanly.
  await page.getByTitle("second.txt", { exact: true }).click();
  await expect
    .element(page.getByRole("tab", { name: "second.txt" }))
    .toHaveAttribute("aria-selected", "true");
  await expect.poll(() => fileWatchListeners.has("second.txt")).toBe(true);
  deleted.add("second.txt");
  fileWatchListeners.get("second.txt")?.({ type: "deleted", relativePath: "second.txt" });
  await expect.element(page.getByRole("tab", { name: "second.txt" })).not.toBeInTheDocument();
  expect(document.body.textContent).not.toContain("ENOENT");

  // 3) Remote focus-fallback refresh returning ENOENT closes third.txt cleanly.
  await page.getByTitle("third.txt", { exact: true }).click();
  await expect
    .element(page.getByRole("tab", { name: "third.txt" }))
    .toHaveAttribute("aria-selected", "true");
  await expect.poll(() => fileWatchListeners.has("third.txt")).toBe(true);
  deleted.add("third.txt");
  window.dispatchEvent(new Event("focus"));
  await expect.element(page.getByRole("tab", { name: "third.txt" })).not.toBeInTheDocument();
  await expect.element(page.getByText("Select a file from the tree to view it.")).toBeVisible();
  expect(document.body.textContent).not.toContain("ENOENT");
});

it("preserves unsaved local edits when an open file is deleted externally", async () => {
  const fileWatchListeners = new Map<string, (event: ProjectFileChangeEvent) => void>();
  const readFile = vi.fn(async ({ relativePath }: { relativePath: string }) =>
    makeReadFileResult(relativePath, `${relativePath}\n` + "line\n".repeat(1_001)),
  );
  restoreNativeApi = installNativeApi({
    projects: {
      listDirectories: vi.fn().mockResolvedValue({
        entries: [{ path: "draft.txt", name: "draft.txt", kind: "file" }],
      }),
      readFile,
      writeFile: vi.fn().mockRejectedValue(new Error("Disk write blocked")),
      searchEntries: vi.fn().mockResolvedValue({ entries: [], truncated: false }),
      onFileChange: vi.fn(
        (watchInput: ProjectWatchFileInput, listener: (event: ProjectFileChangeEvent) => void) => {
          fileWatchListeners.set(watchInput.relativePath, listener);
          return () => fileWatchListeners.delete(watchInput.relativePath);
        },
      ),
    },
  } as unknown as NativeApi);

  await render(
    <QueryClientProvider client={makeQueryClient()}>
      <div style={{ width: 1_000, height: 560, display: "flex" }}>
        <DockExplorerPane
          threadId={ThreadId.makeUnsafe("dirty-external-delete")}
          workspaceRoot="/repo"
          isVisible
        />
      </div>
    </QueryClientProvider>,
  );

  await page.getByTitle("draft.txt", { exact: true }).click();
  const editor = page.getByRole("textbox", { name: "Edit draft.txt" });
  await expect.element(editor).toBeVisible();
  await editor.fill("unsaved user text");
  await expect.element(page.getByRole("status", { name: "Unsaved changes" })).toBeVisible();

  // An external watcher delete must not silently throw away unsaved user edits.
  fileWatchListeners.get("draft.txt")?.({ type: "deleted", relativePath: "draft.txt" });
  await expect.element(page.getByRole("tab", { name: "draft.txt" })).toBeVisible();
  await expect.element(editor).toHaveValue("unsaved user text");
});
