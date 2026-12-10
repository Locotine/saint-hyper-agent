// FILE: WorkspaceFilePreview.mermaid.browser.tsx
// Purpose: Browser regressions for Mermaid diagram previews in standalone `.mmd`/`.mermaid`
//          files and fenced Markdown blocks across local and connected remote SSH hosts,
//          plus SVG XSS sanitization checks in real Chromium DOMParser.
// Layer: Focused component integration tests

import "../index.css";

import { WS_METHODS, type NativeApi, type ProjectReadFileResult } from "@saint/contracts";
import { sshHostId } from "@saint/shared/hostId";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { page } from "vitest/browser";
import { afterEach, expect, it, vi } from "vitest";
import { render } from "vitest-browser-react";

import { hostConnections } from "~/hosts/hostConnectionRegistry";
import { HostScope } from "~/hosts/hostScope";
import {
  extractSvgIntrinsicWidth,
  resetMermaidCacheForTests,
  sanitizeMermaidSvg,
} from "~/lib/mermaid";
import type { WsTransport } from "~/wsTransport";
import { WorkspaceFilePreview } from "./WorkspaceFilePreview";

const FLOWCHART_SOURCE = "flowchart LR\n  Client[Web Client] --> Server[Saint Server]\n";
const SEQUENCE_SOURCE = "sequenceDiagram\n  Alice->>Bob: Sync diagram\n  Bob-->>Alice: Ready\n";

function installNativeApi(api: NativeApi): () => void {
  const previousDescriptor = Object.getOwnPropertyDescriptor(window, "nativeApi");
  Object.defineProperty(window, "nativeApi", { configurable: true, value: api });
  return () => {
    if (previousDescriptor) Object.defineProperty(window, "nativeApi", previousDescriptor);
    else Reflect.deleteProperty(window, "nativeApi");
  };
}

function makeQueryClient() {
  return new QueryClient({ defaultOptions: { queries: { retry: false } } });
}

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

afterEach(() => {
  vi.restoreAllMocks();
  resetMermaidCacheForTests();
  document.body.innerHTML = "";
});

it("sanitizes untrusted SVG payloads and extracts intrinsic width", () => {
  const maliciousSvg = [
    '<svg xmlns="http://www.w3.org/2000/svg" xmlns:xlink="http://www.w3.org/1999/xlink" viewBox="0 0 420.4 180" onload="alert(1)">',
    "<script>window.__xss = true</script>",
    '<iframe src="https://evil.example"></iframe>',
    '<a href="  ja\tva\nscript:alert(2)" xlink:href="data:text/html,&lt;script&gt;alert(3)&lt;/script&gt;">',
    '<rect width="100" height="40" onclick="alert(4)" style="fill: url(javascript:alert(5))" />',
    "</a>",
    '<a href="https://mermaid.js.org/"><text x="10" y="20">Safe</text></a>',
    "</svg>",
  ].join("");

  const sanitized = sanitizeMermaidSvg(maliciousSvg);
  const parsed = new DOMParser().parseFromString(sanitized, "image/svg+xml");
  const root = parsed.documentElement;

  expect(root.localName).toBe("svg");
  expect(root.getAttribute("onload")).toBeNull();
  expect(parsed.querySelector("script")).toBeNull();
  expect(parsed.querySelector("iframe")).toBeNull();

  const links = parsed.querySelectorAll("a");
  expect(links[0]?.getAttribute("href")).toBeNull();
  expect(links[0]?.getAttribute("xlink:href")).toBeNull();
  expect(links[1]?.getAttribute("href")).toBe("https://mermaid.js.org/");

  const rect = parsed.querySelector("rect");
  expect(rect?.getAttribute("onclick")).toBeNull();
  expect(rect?.getAttribute("style")).toBeNull();

  expect(extractSvgIntrinsicWidth(root)).toBe(421);
});

it("opens a local .mmd file in Preview by default, zooms, and toggles to Source", async () => {
  const readFile = vi.fn(async (input: { relativePath: string }) =>
    makeReadFileResult(input.relativePath, FLOWCHART_SOURCE),
  );
  const restoreNativeApi = installNativeApi({
    projects: { readFile },
  } as unknown as NativeApi);

  try {
    await render(
      <QueryClientProvider client={makeQueryClient()}>
        <WorkspaceFilePreview workspaceRoot="/Users/tester/project" filePath="docs/flow.mmd" />
      </QueryClientProvider>,
    );

    await vi.waitFor(
      () => {
        const svg = document.querySelector(
          '[data-mermaid-view="file"] .mermaid-diagram__canvas > svg',
        );
        expect(svg).not.toBeNull();
        expect(svg?.textContent).toContain("Web Client");
        expect(svg?.textContent).toContain("Saint Server");
      },
      { timeout: 15_000 },
    );

    expect(readFile).toHaveBeenCalledWith(
      expect.objectContaining({
        cwd: "/Users/tester/project",
        relativePath: "docs/flow.mmd",
      }),
      expect.anything(),
    );

    // Zoom in and reset.
    expect(document.body.textContent).toContain("100%");
    await page.getByRole("button", { name: "Zoom in" }).click();
    expect(document.body.textContent).toContain("125%");
    await page.getByRole("button", { name: "125%" }).click();
    expect(document.body.textContent).toContain("100%");

    // Source toggle displays raw Mermaid source.
    await page.getByRole("radio", { name: "Source" }).click();
    await expect.element(page.getByText("flowchart LR")).toBeVisible();
    expect(document.querySelector('[data-mermaid-view="file"]')).toBeNull();

    // Toggling back to Preview renders from cache cleanly.
    await page.getByRole("radio", { name: "Preview" }).click();
    await vi.waitFor(() => {
      expect(
        document.querySelector('[data-mermaid-view="file"] .mermaid-diagram__canvas > svg'),
      ).not.toBeNull();
    });
  } finally {
    restoreNativeApi();
  }
});

it("renders a remote SSH host .mermaid file via the remote host transport", async () => {
  const remoteHost = sshHostId("a1b2c3d4");
  const localReadFile = vi.fn();
  const remoteRequest = vi.fn(async (method: string, params: unknown) => {
    if (method === WS_METHODS.projectsReadFile) {
      const input = params as { cwd: string; relativePath: string };
      return makeReadFileResult(input.relativePath, SEQUENCE_SOURCE);
    }
    throw new Error(`Unexpected remote RPC: ${method}`);
  });
  const fakeRemoteTransport = makeFakeRemoteTransport(
    remoteRequest,
    "ws://127.0.0.1:49222/ws?token=remote",
  );

  vi.spyOn(hostConnections, "peek").mockImplementation((hostId) =>
    hostId === remoteHost ? fakeRemoteTransport : undefined,
  );
  const restoreNativeApi = installNativeApi({
    projects: { readFile: localReadFile },
  } as unknown as NativeApi);

  try {
    await render(
      <QueryClientProvider client={makeQueryClient()}>
        <HostScope hostId={remoteHost}>
          <WorkspaceFilePreview workspaceRoot="/srv/app" filePath="diagrams/sync.mermaid" />
        </HostScope>
      </QueryClientProvider>,
    );

    await vi.waitFor(
      () => {
        const svg = document.querySelector(
          '[data-mermaid-view="file"] .mermaid-diagram__canvas > svg',
        );
        expect(svg).not.toBeNull();
        expect(svg?.textContent).toContain("Sync diagram");
      },
      { timeout: 15_000 },
    );

    expect(localReadFile).not.toHaveBeenCalled();
    expect(remoteRequest).toHaveBeenCalledWith(
      WS_METHODS.projectsReadFile,
      expect.objectContaining({
        cwd: "/srv/app",
        relativePath: "diagrams/sync.mermaid",
      }),
      expect.anything(),
    );
    expect(document.querySelector('[aria-label="Open in editor"]')).toBeNull();
  } finally {
    restoreNativeApi();
  }
});

it("renders mermaid/mmd fences in remote Markdown files, toggles code view, and falls back on syntax errors", async () => {
  const remoteHost = sshHostId("f0e1d2c3");
  const markdownDoc = [
    "# Architecture",
    "",
    "```mermaid",
    "flowchart TD",
    "  A[Remote Host] --> B[Diagram View]",
    "```",
    "",
    "```mmd",
    "graph LR",
    "  X[Alpha] --> Y[Beta]",
    "```",
    "",
    "```mermaid",
    "not valid mermaid syntax %%%%",
    "```",
    "",
  ].join("\n");

  const remoteRequest = vi.fn(async (method: string, params: unknown) => {
    if (method === WS_METHODS.projectsReadFile) {
      const input = params as { relativePath: string };
      return makeReadFileResult(input.relativePath, markdownDoc);
    }
    throw new Error(`Unexpected remote RPC: ${method}`);
  });
  const fakeRemoteTransport = makeFakeRemoteTransport(
    remoteRequest,
    "ws://127.0.0.1:49223/ws?token=remote",
  );

  vi.spyOn(hostConnections, "peek").mockImplementation((hostId) =>
    hostId === remoteHost ? fakeRemoteTransport : undefined,
  );

  await render(
    <QueryClientProvider client={makeQueryClient()}>
      <HostScope hostId={remoteHost}>
        <WorkspaceFilePreview
          workspaceRoot="/srv/docs"
          filePath="ARCHITECTURE.md"
          markdownPreviewDefault
        />
      </HostScope>
    </QueryClientProvider>,
  );

  await vi.waitFor(
    () => {
      const svgs = document.querySelectorAll(
        ".mermaid-diagram--block .mermaid-diagram__canvas > svg",
      );
      expect(svgs.length).toBe(2);
      expect(svgs[0]?.textContent).toContain("Remote Host");
      expect(svgs[1]?.textContent).toContain("Alpha");
      const alert = document.querySelector('.mermaid-diagram--block [role="alert"]');
      expect(alert?.textContent).toContain("Could not render Mermaid diagram");
    },
    { timeout: 15_000 },
  );

  // Invalid block falls back to showing its source code alongside the alert.
  expect(document.body.textContent).toContain("not valid mermaid syntax");

  // Toggle the first rendered diagram block to Code view and back to Diagram view.
  const firstShowCodeButton = document.querySelector<HTMLButtonElement>(
    '.mermaid-diagram--block button[aria-label="Show Mermaid source"]',
  );
  expect(firstShowCodeButton).not.toBeNull();
  firstShowCodeButton?.click();

  await vi.waitFor(() => {
    expect(document.body.textContent).toContain("A[Remote Host] --> B[Diagram View]");
  });

  const showDiagramButton = document.querySelector<HTMLButtonElement>(
    '.mermaid-diagram--block button[aria-label="Show rendered diagram"]',
  );
  expect(showDiagramButton).not.toBeNull();
  showDiagramButton?.click();

  await vi.waitFor(() => {
    expect(
      document.querySelectorAll(".mermaid-diagram--block .mermaid-diagram__canvas > svg").length,
    ).toBe(2);
  });

  // No orphan Mermaid render containers left on document.body.
  expect(document.querySelector('[id^="dsaint-mermaid-"]')).toBeNull();
});

it("sanitizes HTML-serialized Mermaid SVGs with unclosed <br> and entities while stripping XSS", () => {
  const htmlSerializedSvg = [
    '<svg xmlns="http://www.w3.org/2000/svg" xmlns:x="http://www.w3.org/1999/xlink" viewBox="0 0 320 120">',
    '<g><foreignObject width="240" height="80">',
    '<div><p>Line 1<br>Line&nbsp;2</p><script>window.__xss = true</script><template><img src="x" onerror="alert(1)"></template>',
    '<img src="data:image/svg+xml,<svg onload=alert(1)/>" onerror="alert(2)">',
    '<a x:href="javascript:alert(3)" href="https://mermaid.js.org/">Safe</a></div>',
    "</foreignObject></g>",
    "</svg>",
  ].join("");

  const sanitized = sanitizeMermaidSvg(htmlSerializedSvg);
  // Output must be well-formed XML so inline rendering and SVG download both succeed.
  const reparsed = new DOMParser().parseFromString(sanitized, "image/svg+xml");
  expect(reparsed.querySelector("parsererror")).toBeNull();
  expect(reparsed.documentElement.localName).toBe("svg");
  expect(reparsed.querySelector("br")).not.toBeNull();
  expect(reparsed.documentElement.textContent).toContain("Line 1");
  expect(reparsed.documentElement.textContent).toContain("Line\u00a02");
  expect(reparsed.querySelector("script")).toBeNull();
  expect(reparsed.querySelector("template")).toBeNull();
  expect(reparsed.querySelector("[onerror]")).toBeNull();
  expect(reparsed.querySelector("img")?.getAttribute("src")).toBeNull();
  const anchor = reparsed.querySelector("a");
  expect(anchor?.getAttribute("href")).toBe("https://mermaid.js.org/");
  expect(anchor?.getAttributeNS("http://www.w3.org/1999/xlink", "href")).toBeNull();
});

it("renders Mermaid flowcharts with <br/> HTML labels and Unicode subgraphs on both local and remote hosts", async () => {
  const htmlLabelDiagram = [
    "# 4. Sơ đồ",
    "",
    "```mermaid",
    "graph TD",
    "  subgraph FE[Frontend experiences]",
    '    WEX1["{{web-exp-1}}<br/>{{stack}} · {{persona chính}}"]',
    '    MEX1["{{mobile-exp-1}}<br/>{{stack}} · {{persona chính}}"]',
    "  end",
    "  subgraph BFF[BFF – bỏ khối này nếu không có]",
    '    BFF1["{{bff-name}}"]',
    "  end",
    "  subgraph BE[Backend boundaries]",
    '    B1["{{boundary-1}}"]',
    '    B2["{{boundary-2}}"]',
    "  end",
    "  WEX1 --> BFF1 --> B1",
    "  MEX1 --> BFF1 --> B2",
    "```",
    "",
  ].join("\n");

  const localReadFile = vi.fn(async (input: { relativePath: string }) =>
    makeReadFileResult(input.relativePath, htmlLabelDiagram),
  );
  const restoreNativeApi = installNativeApi({
    projects: { readFile: localReadFile },
  } as unknown as NativeApi);

  try {
    const localView = await render(
      <QueryClientProvider client={makeQueryClient()}>
        <WorkspaceFilePreview
          workspaceRoot="/Users/tester/project"
          filePath="docs/proposal.md"
          markdownPreviewDefault
        />
      </QueryClientProvider>,
    );

    await vi.waitFor(
      () => {
        const svg = document.querySelector(
          ".mermaid-diagram--block .mermaid-diagram__canvas > svg",
        );
        expect(svg).not.toBeNull();
        expect(svg?.textContent).toContain("{{web-exp-1}}");
        expect(svg?.textContent).toContain("Frontend experiences");
        expect(document.querySelector('.mermaid-diagram--block [role="alert"]')).toBeNull();
      },
      { timeout: 15_000 },
    );
    await localView.unmount();

    // Verify the exact same Markdown diagram renders cleanly on a remote SSH host too.
    const remoteHost = sshHostId("abcd1234");
    const remoteRequest = vi.fn(async (method: string, params: unknown) => {
      if (method === WS_METHODS.projectsReadFile) {
        const input = params as { relativePath: string };
        return makeReadFileResult(input.relativePath, htmlLabelDiagram);
      }
      throw new Error(`Unexpected remote RPC: ${method}`);
    });
    const fakeRemoteTransport = makeFakeRemoteTransport(
      remoteRequest,
      "ws://127.0.0.1:49224/ws?token=remote",
    );
    vi.spyOn(hostConnections, "peek").mockImplementation((hostId) =>
      hostId === remoteHost ? fakeRemoteTransport : undefined,
    );

    await render(
      <QueryClientProvider client={makeQueryClient()}>
        <HostScope hostId={remoteHost}>
          <WorkspaceFilePreview
            workspaceRoot="/home/ubuntu/project"
            filePath="docs/proposal.md"
            markdownPreviewDefault
          />
        </HostScope>
      </QueryClientProvider>,
    );

    await vi.waitFor(
      () => {
        const svg = document.querySelector(
          ".mermaid-diagram--block .mermaid-diagram__canvas > svg",
        );
        expect(svg).not.toBeNull();
        expect(svg?.textContent).toContain("{{mobile-exp-1}}");
        expect(document.querySelector('.mermaid-diagram--block [role="alert"]')).toBeNull();
      },
      { timeout: 15_000 },
    );
  } finally {
    restoreNativeApi();
  }
});
