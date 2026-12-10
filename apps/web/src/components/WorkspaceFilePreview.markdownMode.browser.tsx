// FILE: WorkspaceFilePreview.markdownMode.browser.tsx
// Purpose: Browser regressions for sticky Source/Preview view mode — choosing
//          Preview (or Source) stays active when switching across files,
//          survives remounts when persisted, and stays isolated per kind and
//          across sibling split panes.
// Layer: Focused component integration tests

import "../index.css";

import { ThreadId, type NativeApi, type ProjectReadFileResult } from "@saint/contracts";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { page } from "vitest/browser";
import { afterEach, expect, it, vi } from "vitest";
import { cleanup, render } from "vitest-browser-react";

import { useDockExplorerBrowseStore } from "../dockExplorerBrowseStore";
import { DOCK_EXPLORER_PREVIEW_MODE_STORAGE_KEY } from "../lib/filePreviewMode";
import { DockExplorerPane } from "./chat/DockExplorerPane";
import { WorkspaceFilePreview } from "./WorkspaceFilePreview";

const WORKSPACE_ROOT = "/Users/tester/project";
const FILE_A = "docs/alpha.md";
const FILE_B = "docs/beta.md";
const CODE_FILE = "src/app.ts";
const HTML_A = "out/a.html";
const HTML_B = "out/b.html";
const TEST_STORAGE_KEY = "saint:test:workspace-file-preview-mode:v1";

const FILE_CONTENTS: Record<string, string> = {
  [FILE_A]: "# Alpha\n\nFirst file body\n",
  [FILE_B]: "# Beta\n\nSecond file body\n",
  [CODE_FILE]: "export const answer = 42;\n",
  [HTML_A]: "<h1>HTML A</h1>\n",
  [HTML_B]: "<h1>HTML B</h1>\n",
};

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
  return new QueryClient({ defaultOptions: { queries: { retry: false } } });
}

const previewRadio = () => page.getByRole("radio", { name: "Preview" });
const sourceRadio = () => page.getByRole("radio", { name: "Source" });

function loadedFile(relativePath: string): ProjectReadFileResult {
  const contents = FILE_CONTENTS[relativePath];
  if (contents === undefined) {
    throw new Error(`Unexpected file read: ${relativePath}`);
  }
  return {
    relativePath,
    contents,
    truncated: false,
    version: `sha256:${"1".repeat(64)}`,
    encoding: "utf8",
    lineEnding: "lf",
  };
}

afterEach(async () => {
  await cleanup();
  document.body.innerHTML = "";
  localStorage.removeItem(TEST_STORAGE_KEY);
  localStorage.removeItem(DOCK_EXPLORER_PREVIEW_MODE_STORAGE_KEY);
  useDockExplorerBrowseStore.setState({ browseStateByThreadId: {} });
});

it("keeps the chosen Markdown preview mode across multiple files and non-markdown visits", async () => {
  const readFile = vi.fn(async (input: { relativePath: string }) => loadedFile(input.relativePath));
  const restoreNativeApi = installNativeApi({ projects: { readFile } } as unknown as NativeApi);
  const queryClient = makeQueryClient();

  try {
    const screen = await render(
      <QueryClientProvider client={queryClient}>
        <WorkspaceFilePreview workspaceRoot={WORKSPACE_ROOT} filePath={FILE_A} />
      </QueryClientProvider>,
    );

    // Explorer-style surfaces are source-first by default before toggling.
    await expect.element(sourceRadio()).toHaveAttribute("aria-checked", "true");

    await previewRadio().click();
    await expect.element(page.getByRole("heading", { name: "Alpha" })).toBeVisible();
    await expect.element(previewRadio()).toHaveAttribute("aria-checked", "true");

    // Switching to another Markdown file keeps Preview active instead of reverting to text.
    await screen.rerender(
      <QueryClientProvider client={queryClient}>
        <WorkspaceFilePreview workspaceRoot={WORKSPACE_ROOT} filePath={FILE_B} />
      </QueryClientProvider>,
    );
    await expect.element(page.getByRole("heading", { name: "Beta" })).toBeVisible();
    await expect.element(previewRadio()).toHaveAttribute("aria-checked", "true");

    // Visiting a non-previewable file hides the toggle without resetting Preview.
    await screen.rerender(
      <QueryClientProvider client={queryClient}>
        <WorkspaceFilePreview workspaceRoot={WORKSPACE_ROOT} filePath={CODE_FILE} />
      </QueryClientProvider>,
    );
    await expect.element(page.getByText("export const answer = 42;")).toBeVisible();
    await expect.element(previewRadio()).not.toBeInTheDocument();

    // Returning to Markdown keeps Preview active.
    await screen.rerender(
      <QueryClientProvider client={queryClient}>
        <WorkspaceFilePreview workspaceRoot={WORKSPACE_ROOT} filePath={FILE_A} />
      </QueryClientProvider>,
    );
    await expect.element(page.getByRole("heading", { name: "Alpha" })).toBeVisible();
    await expect.element(previewRadio()).toHaveAttribute("aria-checked", "true");

    // Switching back to Source sticks across files too.
    await sourceRadio().click();
    await expect.element(sourceRadio()).toHaveAttribute("aria-checked", "true");
    await screen.rerender(
      <QueryClientProvider client={queryClient}>
        <WorkspaceFilePreview workspaceRoot={WORKSPACE_ROOT} filePath={FILE_B} />
      </QueryClientProvider>,
    );
    await expect.element(sourceRadio()).toHaveAttribute("aria-checked", "true");
    await expect.element(page.getByText("# Beta")).toBeVisible();
  } finally {
    restoreNativeApi();
  }
});

it("keeps sticky preview choices independent per previewable kind", async () => {
  const readFile = vi.fn(async (input: { relativePath: string }) => loadedFile(input.relativePath));
  const createHtmlPreviewGrant = vi.fn(async ({ path }: { path: string }) => ({
    grant: "grant-html",
    entryName: path.split("/").at(-1) ?? "index.html",
  }));
  const restoreNativeApi = installNativeApi({
    projects: { readFile, createHtmlPreviewGrant },
  } as unknown as NativeApi);
  const queryClient = makeQueryClient();

  try {
    const screen = await render(
      <QueryClientProvider client={queryClient}>
        <WorkspaceFilePreview
          workspaceRoot={WORKSPACE_ROOT}
          filePath={FILE_A}
          markdownPreviewDefault
        />
      </QueryClientProvider>,
    );

    // Switch Markdown to Source.
    await expect.element(previewRadio()).toHaveAttribute("aria-checked", "true");
    await sourceRadio().click();
    await expect.element(sourceRadio()).toHaveAttribute("aria-checked", "true");

    // Opening HTML still renders its Preview default instead of inheriting Markdown's Source toggle.
    await screen.rerender(
      <QueryClientProvider client={queryClient}>
        <WorkspaceFilePreview
          workspaceRoot={WORKSPACE_ROOT}
          filePath={HTML_A}
          markdownPreviewDefault
        />
      </QueryClientProvider>,
    );
    await expect.element(previewRadio()).toHaveAttribute("aria-checked", "true");
    await vi.waitFor(() => expect(document.querySelector("iframe")).not.toBeNull());

    // Toggling HTML to Source sticks across HTML files.
    await sourceRadio().click();
    await expect.element(page.getByText("<h1>HTML A</h1>")).toBeVisible();
    await screen.rerender(
      <QueryClientProvider client={queryClient}>
        <WorkspaceFilePreview
          workspaceRoot={WORKSPACE_ROOT}
          filePath={HTML_B}
          markdownPreviewDefault
        />
      </QueryClientProvider>,
    );
    await expect.element(sourceRadio()).toHaveAttribute("aria-checked", "true");
    await expect.element(page.getByText("<h1>HTML B</h1>")).toBeVisible();
  } finally {
    restoreNativeApi();
  }
});

it("persists sticky preview mode across remounts without flipping sibling split panes", async () => {
  const readFile = vi.fn(async (input: { relativePath: string }) => loadedFile(input.relativePath));
  const restoreNativeApi = installNativeApi({ projects: { readFile } } as unknown as NativeApi);
  const queryClient = makeQueryClient();

  try {
    const firstMount = await render(
      <QueryClientProvider client={queryClient}>
        <WorkspaceFilePreview
          workspaceRoot={WORKSPACE_ROOT}
          filePath={FILE_A}
          previewModeStorageKey={TEST_STORAGE_KEY}
        />
      </QueryClientProvider>,
    );
    await page.getByRole("radio", { name: "Preview" }).click();
    await expect.element(page.getByRole("heading", { name: "Alpha" })).toBeVisible();
    await firstMount.unmount();

    // A remounted surface (e.g. thread switch or reload) restores Preview on a new file,
    // and two side-by-side panes stay independent once mounted.
    await render(
      <QueryClientProvider client={queryClient}>
        <div data-testid="pane-left">
          <WorkspaceFilePreview
            workspaceRoot={WORKSPACE_ROOT}
            filePath={FILE_A}
            previewModeStorageKey={TEST_STORAGE_KEY}
          />
        </div>
        <div data-testid="pane-right">
          <WorkspaceFilePreview
            workspaceRoot={WORKSPACE_ROOT}
            filePath={FILE_B}
            previewModeStorageKey={TEST_STORAGE_KEY}
          />
        </div>
      </QueryClientProvider>,
    );

    const left = page.getByTestId("pane-left");
    const right = page.getByTestId("pane-right");
    await expect
      .element(left.getByRole("radio", { name: "Preview" }))
      .toHaveAttribute("aria-checked", "true");
    await expect
      .element(right.getByRole("radio", { name: "Preview" }))
      .toHaveAttribute("aria-checked", "true");

    // Switching the left pane to Source leaves the right pane in Preview.
    await left.getByRole("radio", { name: "Source" }).click();
    await expect
      .element(left.getByRole("radio", { name: "Source" }))
      .toHaveAttribute("aria-checked", "true");
    await expect
      .element(right.getByRole("radio", { name: "Preview" }))
      .toHaveAttribute("aria-checked", "true");
  } finally {
    restoreNativeApi();
  }
});

it("keeps DockExplorerPane in Preview when switching files in the tree and across remounts", async () => {
  const readFile = vi.fn(async (input: { relativePath: string }) => loadedFile(input.relativePath));
  const listDirectories = vi.fn(async ({ relativePath }: { relativePath: string }) => ({
    entries: relativePath
      ? []
      : [
          { path: FILE_A, name: "alpha.md", kind: "file" as const },
          { path: FILE_B, name: "beta.md", kind: "file" as const },
          { path: CODE_FILE, name: "app.ts", kind: "file" as const },
        ],
  }));
  const restoreNativeApi = installNativeApi({
    projects: {
      readFile,
      listDirectories,
      searchEntries: vi.fn(async () => ({ entries: [], truncated: false })),
    },
  } as unknown as NativeApi);
  const queryClient = makeQueryClient();
  const threadId = ThreadId.makeUnsafe("explorer-sticky-preview");

  try {
    const first = await render(
      <QueryClientProvider client={queryClient}>
        <div style={{ width: 1_000, height: 560, display: "flex" }}>
          <DockExplorerPane threadId={threadId} workspaceRoot={WORKSPACE_ROOT} isVisible />
        </div>
      </QueryClientProvider>,
    );

    await page.getByTitle(FILE_A, { exact: true }).click();
    await expect
      .element(page.getByRole("radio", { name: "Source" }))
      .toHaveAttribute("aria-checked", "true");

    await previewRadio().click();
    await expect.element(page.getByRole("heading", { name: "Alpha" })).toBeVisible();

    await page.getByTitle(FILE_B, { exact: true }).click();
    await expect.element(page.getByRole("heading", { name: "Beta" })).toBeVisible();
    await expect.element(previewRadio()).toHaveAttribute("aria-checked", "true");

    await page.getByTitle(CODE_FILE, { exact: true }).click();
    await expect.element(previewRadio()).not.toBeInTheDocument();
    await expect.element(sourceRadio()).not.toBeInTheDocument();
    await vi.waitFor(() => {
      const editorShell = document.querySelector<HTMLElement>("[data-editable-file-contents]");
      expect(editorShell).not.toBeNull();
      expect(getComputedStyle(editorShell!).display).not.toBe("none");
      expect(document.querySelector(".editor-markdown-preview")).toBeNull();
    });

    await page.getByTitle(FILE_A, { exact: true }).click();
    await expect.element(page.getByRole("heading", { name: "Alpha" })).toBeVisible();
    await expect.element(previewRadio()).toHaveAttribute("aria-checked", "true");

    // Remounting (thread switch / reload) restores Preview mode for the Explorer.
    await first.unmount();
    await render(
      <QueryClientProvider client={queryClient}>
        <div style={{ width: 1_000, height: 560, display: "flex" }}>
          <DockExplorerPane threadId={threadId} workspaceRoot={WORKSPACE_ROOT} isVisible />
        </div>
      </QueryClientProvider>,
    );
    await expect.element(page.getByRole("heading", { name: "Alpha" })).toBeVisible();
    await expect.element(previewRadio()).toHaveAttribute("aria-checked", "true");
  } finally {
    restoreNativeApi();
  }
});

it("renders interactive sanitized HTML only in the file's Markdown preview", async () => {
  const contents =
    '<details><summary>More info</summary><p>Hidden body</p></details>\n\n<kbd>Ctrl</kbd> H<sub>2</sub>O\n\n<script>window.__previewXss = true</script><img src="javascript:alert(1)" onerror="window.__previewXss = true">';
  const readFile = vi.fn(async () => ({ ...loadedFile(FILE_A), contents }));
  const restoreNativeApi = installNativeApi({ projects: { readFile } } as unknown as NativeApi);
  const queryClient = makeQueryClient();
  const screen = await render(
    <QueryClientProvider client={queryClient}>
      <WorkspaceFilePreview workspaceRoot={WORKSPACE_ROOT} filePath={FILE_A} />
    </QueryClientProvider>,
  );
  try {
    await page.getByRole("radio", { name: "Preview" }).click();
    await expect.element(screen.getByText("More info")).toBeVisible();
    await expect.element(screen.getByText("Hidden body")).not.toBeVisible();
    await screen.getByText("More info").click();
    await expect.element(screen.getByText("Hidden body")).toBeVisible();
    expect(document.querySelector(".editor-markdown-preview__body kbd")?.textContent).toBe("Ctrl");
    expect(document.querySelector(".editor-markdown-preview__body sub")?.textContent).toBe("2");
    expect(document.querySelector(".editor-markdown-preview__body script")).toBeNull();
    expect(document.querySelector(".editor-markdown-preview__body [onerror]")).toBeNull();
    expect(Reflect.get(window, "__previewXss")).toBeUndefined();
  } finally {
    await screen.unmount();
    queryClient.clear();
    restoreNativeApi();
  }
});
