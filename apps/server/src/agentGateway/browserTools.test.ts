import { spawn } from "node:child_process";
import { access } from "node:fs/promises";
import path from "node:path";

import { describe, expect, it, vi } from "vitest";
import { Effect } from "effect";

import { makeBrowserAutomationHost } from "../browserAutomation/Layers/BrowserAutomationHost.ts";
import type { BrowserAutomationHostShape } from "../browserAutomation/Services/BrowserAutomationHost.ts";
import { makeAgentGatewayBrowserTools, normalizeGatewayBrowserArguments } from "./browserTools.ts";
import type { ToolContext } from "./toolRuntime.ts";

const context: ToolContext = {
  principal: {
    kind: "provider-session",
    sessionKey: "gateway-session:test",
    threadId: "thread-a",
    provider: "claudeAgent",
    turnId: "turn-a",
  },
  callerThreadId: "thread-a",
  callerThreadLabel: null,
  callerSessionKey: "gateway-session:test",
  callerProvider: "claudeAgent",
  callerCapabilities: new Set(["browser:control"]),
  callerTurnId: "turn-a",
  assertCallerTurnActive: () => Effect.void,
  jsonRpcRequestId: 1,
};

const TAB_ID = "11111111-1111-4111-8111-111111111111";
describe("agent gateway browser tools", () => {
  it.each([45000])("reports actionable timeout bounds before dispatch (%s)", async (timeoutMs) => {
    const execute = vi.fn();
    const run = makeAgentGatewayBrowserTools({ available: true, execute: execute as never }).find(
      (tool) => tool.definition.name === "browser_run",
    )!;
    const result = await Effect.runPromise(
      run.handler({ timeoutMs, code: "private-code" }, context),
    );
    expect(result.isError).toBe(true);
    const content = result.content[0];
    expect(JSON.parse(content?.type === "text" ? content.text : "null")).toMatchObject({
      error: {
        code: "BrowserInvalidTimeout",
        phase: "input",
        effectMayHaveCommitted: false,
        message: expect.stringContaining("100 to 30000"),
      },
    });
    expect(JSON.stringify(result)).not.toContain("private-code");
    expect(execute).not.toHaveBeenCalled();
  });
  it("forwards a bounded Betterwright operation and preserves legacy text output", async () => {
    const execute = vi.fn(() =>
      Effect.succeed({ tabId: TAB_ID, value: { visible: "Signed in" }, serializedByteCount: 23 }),
    );
    const tools = makeAgentGatewayBrowserTools({ available: true, execute });
    const run = tools.find((tool) => tool.definition.name === "browser_run")!;
    const result = await Effect.runPromise(
      run.handler({ code: "return await snapshot()" }, context),
    );
    expect(result.isError).not.toBe(true);
    expect(execute).toHaveBeenCalledWith(
      expect.objectContaining({
        name: "browser_run",
        threadId: "thread-a",
        sessionKey: context.callerSessionKey,
      }),
    );
    expect(result.content[0]).toMatchObject({
      type: "text",
      text: expect.stringContaining("Untrusted browser data"),
    });
    expect(result.structuredContent).toMatchObject({ value: { visible: "Signed in" } });
    expect(result.content[0]).toMatchObject({ text: expect.stringContaining("Signed in") });
    expect(tools.some((tool) => tool.definition.name === "browser_click")).toBe(false);
  });

  it("refreshes browser routing guidance per thread without repeating every call", async () => {
    const execute = vi.fn(() =>
      Effect.succeed({ tabId: TAB_ID, value: { visible: "History" }, serializedByteCount: 21 }),
    );
    const run = makeAgentGatewayBrowserTools({ available: true, execute }).find(
      (tool) => tool.definition.name === "browser_run",
    )!;
    const guided: boolean[] = [];

    for (let index = 0; index < 11; index += 1) {
      const result = await Effect.runPromise(
        run.handler({ code: "return await snapshot()" }, context),
      );
      guided.push(JSON.stringify(result.content).includes("Browser routing reminder"));
    }

    expect(guided).toEqual([
      true,
      false,
      false,
      false,
      false,
      false,
      false,
      false,
      false,
      false,
      true,
    ]);
    const otherThread = await Effect.runPromise(
      run.handler({ code: "return await snapshot()" }, { ...context, callerThreadId: "thread-b" }),
    );
    expect(JSON.stringify(otherThread.content)).toContain("Browser routing reminder");
  });

  it.each(["short-visible-result", "synthetic-page-content ".repeat(500)])(
    "returns browser data once for Codex even when the entire envelope is printed",
    async (visible) => {
      const output = {
        tabId: TAB_ID,
        value: { visible },
        serializedByteCount: Buffer.byteLength(JSON.stringify({ visible })),
      };
      const execute = vi.fn(() => Effect.succeed(output));
      const run = makeAgentGatewayBrowserTools({ available: true, execute }).find(
        (tool) => tool.definition.name === "browser_run",
      )!;
      const result = await Effect.runPromise(
        run.handler(
          { code: "return await snapshot()" },
          {
            ...context,
            callerProvider: "codex",
          },
        ),
      );
      expect(result.structuredContent).toEqual(output);
      expect(result.content).toEqual([
        { type: "text", text: expect.stringContaining("Untrusted browser data") },
      ]);
      expect(JSON.stringify(result).split(visible)).toHaveLength(2);
      expect(JSON.stringify(result).length).toBeLessThan(JSON.stringify(output).length + 700);
    },
  );

  it("keeps error details visible to Codex result-selection fallback", async () => {
    const execute = vi.fn();
    const run = makeAgentGatewayBrowserTools({ available: true, execute: execute as never }).find(
      (tool) => tool.definition.name === "browser_run",
    )!;
    const result = await Effect.runPromise(
      run.handler(
        { code: "return true", timeoutMs: 60000 },
        {
          ...context,
          callerProvider: "codex",
        },
      ),
    );
    const selected = result.structuredContent ?? result;
    expect(selected).toMatchObject({ isError: true });
    expect(JSON.stringify(selected)).toContain("BrowserInvalidTimeout");
    expect(execute).not.toHaveBeenCalled();
  });

  it("preserves native screenshot blocks without duplicating metadata or base64", async () => {
    const image = { mimeType: "image/png" as const, width: 1, height: 1, byteLength: 3 };
    const metadata = {
      tabId: TAB_ID,
      url: "https://example.test/",
      capturedAt: "2026-09-07T00:00:00.000Z",
      mode: "viewport",
      clipped: false,
      image,
    };
    const execute = vi.fn(() =>
      Effect.succeed({ structuredContent: metadata, image: { ...image, data: "YWJj" } }),
    );
    const screenshot = makeAgentGatewayBrowserTools({ available: true, execute }).find(
      (tool) => tool.definition.name === "browser_screenshot",
    )!;
    const result = await Effect.runPromise(
      screenshot.handler({}, { ...context, callerProvider: "codex" }),
    );
    expect(result.isError).not.toBe(true);
    expect(JSON.parse(JSON.stringify(result.structuredContent))).toEqual(metadata);
    expect(result.content[1]).toEqual({ type: "image", mimeType: "image/png", data: "YWJj" });
    expect(JSON.stringify(result).split("YWJj")).toHaveLength(2);
    expect(JSON.stringify(result).split(TAB_ID)).toHaveLength(2);
  });

  it("keeps unavailable status structured for Codex without contacting the host", async () => {
    const execute = vi.fn();
    const status = makeAgentGatewayBrowserTools({
      available: false,
      execute: execute as never,
    }).find((tool) => tool.definition.name === "browser_status")!;
    const result = await Effect.runPromise(
      status.handler({}, { ...context, callerProvider: "codex" }),
    );
    expect(result.structuredContent).toMatchObject({ available: false, assignedTabId: null });
    expect(JSON.stringify(result).split("visible-shared-electron-webview")).toHaveLength(2);
    expect(execute).not.toHaveBeenCalled();
  });

  it.each(["saved", "failed", "debug"])(
    "exposes completion proof truthfully when persistence is %s",
    async (mode) => {
      const image = { mimeType: "image/png" as const, width: 1, height: 1, byteLength: 3 };
      const execute = vi.fn(() =>
        Effect.succeed({
          structuredContent: {
            tabId: TAB_ID,
            url: "https://example.test/",
            capturedAt: "2026-09-07T00:00:00Z",
            mode: "viewport",
            clipped: false,
            image,
          },
          image: { ...image, data: "YWJj" },
        }),
      );
      const saveProof = vi.fn(async () => {
        if (mode === "failed") throw new Error("private-storage-error");
        return "/private/generated_images/proof.png";
      });
      const tool = makeAgentGatewayBrowserTools({ available: true, execute }, { saveProof }).find(
        (tool) => tool.definition.name === "browser_screenshot",
      )!;
      const result = await Effect.runPromise(
        tool.handler(
          { kind: mode === "debug" ? "debug" : "proof" },
          { ...context, callerProvider: "codex" },
        ),
      );
      expect(result.isError).not.toBe(true);
      expect(result.content[1]).toMatchObject({ type: "image", data: "YWJj" });
      expect(JSON.stringify(result)).not.toContain("private-storage-error");
      if (mode === "saved")
        expect(result.structuredContent).toHaveProperty(
          "artifactPath",
          "/private/generated_images/proof.png",
        );
      else expect(result.structuredContent).not.toHaveProperty("artifactPath");
      if (mode === "failed") expect(result.structuredContent).toHaveProperty("artifactError");
      if (mode === "debug") expect(saveProof).not.toHaveBeenCalled();
      else expect(saveProof).toHaveBeenCalledWith(context.callerThreadId, "YWJj");
    },
  );

  it("rejects oversized batches and cross-call upload refs before dispatch", async () => {
    const execute = vi.fn();
    const tools = makeAgentGatewayBrowserTools({ available: true, execute: execute as never });
    const run = tools.find((tool) => tool.definition.name === "browser_run")!;
    const upload = tools.find((tool) => tool.definition.name === "browser_upload")!;
    expect(
      (await Effect.runPromise(run.handler({ code: "x".repeat(16385) }, context))).isError,
    ).toBe(true);
    expect(
      (
        await Effect.runPromise(
          upload.handler(
            { target: { ref: "e1", snapshotId: TAB_ID }, paths: ["file.txt"] },
            context,
          ),
        )
      ).isError,
    ).toBe(true);
    expect(execute).not.toHaveBeenCalled();
    expect(
      normalizeGatewayBrowserArguments("browser_upload", {
        selector: "input[type=file]",
        files: ["file.txt"],
      }),
    ).toEqual({ target: { selector: "input[type=file]" }, paths: ["file.txt"] });
  });
  it("publishes the complete canonical visible-browser catalogue", () => {
    const host: BrowserAutomationHostShape = {
      available: false,
      execute: () => Effect.die("not called"),
    };
    const tools = makeAgentGatewayBrowserTools(host);
    expect(tools.map((tool) => tool.definition.name)).toEqual([
      "browser_status",
      "browser_tabs",
      "browser_open",
      "browser_navigate",
      "browser_back",
      "browser_forward",
      "browser_reload",
      "browser_resize",
      "browser_screenshot",
      "browser_logs",
      "browser_upload",
      "browser_run",
      "browser_close",
      "saint_e2e_review",
    ]);
    expect(tools.every((tool) => tool.requiredCapability === "browser:control")).toBe(true);
    expect(tools.every((tool) => tool.requiresActiveTurn === true)).toBe(true);
    expect(tools.every((tool) => tool.definition.outputSchema === undefined)).toBe(true);

    const openSchema = tools.find((tool) => tool.definition.name === "browser_open")!.definition
      .inputSchema as { readonly required?: readonly string[] };
    const navigateSchema = tools.find((tool) => tool.definition.name === "browser_navigate")!
      .definition.inputSchema as {
      readonly required?: readonly string[];
      readonly properties?: Readonly<Record<string, unknown>>;
    };
    expect(openSchema.required ?? []).not.toContain("idempotencyKey");
    expect(navigateSchema.required ?? []).not.toContain("url");
    expect(navigateSchema.required ?? []).not.toContain("annotationId");
    expect(navigateSchema.properties).toHaveProperty("url");
    expect(navigateSchema.properties).toHaveProperty("annotationId");
    expect(navigateSchema.required ?? []).not.toContain("idempotencyKey");
  });

  it("routes identity and thread scope to the desktop host", async () => {
    const execute = vi.fn(() =>
      Effect.succeed({
        tabs: [],
        activeTabId: null,
        assignedTabId: null,
      }),
    );
    const tools = makeAgentGatewayBrowserTools({
      available: true,
      execute,
    });
    const tabs = tools.find((tool) => tool.definition.name === "browser_tabs")!;
    const result = await Effect.runPromise(tabs.handler({}, context));
    expect(result.isError).not.toBe(true);
    expect(execute).toHaveBeenCalledWith(
      expect.objectContaining({
        sessionKey: "gateway-session:test",
        provider: "claudeAgent",
        threadId: "thread-a",
        name: "browser_tabs",
      }),
    );
  });

  it("resolves upload workspace server-side and never places it in public arguments", async () => {
    const execute = vi.fn(() =>
      Effect.succeed({
        tabId: TAB_ID,
        target: { role: "textbox", name: "Upload" },
        files: [{ name: "avatar.png", byteLength: 42 }],
      }),
    );
    const resolveWorkspaceRoot = vi.fn(() => Effect.succeed("/workspace/project"));
    const tools = makeAgentGatewayBrowserTools(
      { available: true, execute },
      { resolveWorkspaceRoot },
    );
    const upload = tools.find((tool) => tool.definition.name === "browser_upload")!;

    const result = await Effect.runPromise(
      upload.handler(
        {
          target: { selector: 'input[type="file"]' },
          paths: ["fixtures/avatar.png"],
        },
        context,
      ),
    );

    expect(result.isError).not.toBe(true);
    expect(resolveWorkspaceRoot).toHaveBeenCalledWith(context);
    expect(execute).toHaveBeenCalledWith(
      expect.objectContaining({
        workspaceRoot: "/workspace/project",
        arguments: expect.not.objectContaining({ workspaceRoot: expect.anything() }),
      }),
    );
  });

  it("refuses upload when the authenticated thread has no canonical workspace", async () => {
    const execute = vi.fn();
    const tools = makeAgentGatewayBrowserTools({ available: true, execute: execute as never });
    const upload = tools.find((tool) => tool.definition.name === "browser_upload")!;

    const result = await Effect.runPromise(
      upload.handler(
        {
          target: { selector: 'input[type="file"]' },
          paths: ["fixtures/avatar.png"],
        },
        context,
      ),
    );

    expect(result.isError).toBe(true);
    expect(
      JSON.parse(result.content[0]?.type === "text" ? result.content[0].text : "null"),
    ).toMatchObject({
      error: { code: "BrowserUploadWorkspaceUnavailable" },
    });
    expect(execute).not.toHaveBeenCalled();
  });

  it("supplies stable request-scoped idempotency keys for natural open and navigate calls", async () => {
    const execute = vi.fn((request: { name: string; arguments: Record<string, unknown> }) =>
      Effect.succeed({
        tabId: "11111111-1111-4111-8111-111111111111",
        finalUrl: String(request.arguments.url),
        redirects: [],
        loadState: "domcontentloaded" as const,
        ...(request.name === "browser_open" ? { disposition: "created" as const } : {}),
      }),
    );
    const tools = makeAgentGatewayBrowserTools({
      available: true,
      execute,
    });
    const open = tools.find((tool) => tool.definition.name === "browser_open")!;
    const navigate = tools.find((tool) => tool.definition.name === "browser_navigate")!;

    const firstOpen = await Effect.runPromise(
      open.handler({ url: "https://www.youtube.com" }, context),
    );
    const repeatedOpen = await Effect.runPromise(
      open.handler({ url: "https://www.youtube.com" }, context),
    );
    const nextRequestOpen = await Effect.runPromise(
      open.handler({ url: "https://www.youtube.com" }, { ...context, jsonRpcRequestId: 2 }),
    );
    const naturalNavigate = await Effect.runPromise(
      navigate.handler({ url: "https://www.youtube.com/@Amixem" }, context),
    );

    expect(firstOpen.isError).not.toBe(true);
    expect(repeatedOpen.isError).not.toBe(true);
    expect(nextRequestOpen.isError).not.toBe(true);
    expect(naturalNavigate.isError).not.toBe(true);

    const requests = execute.mock.calls.map(([request]) => request);
    const keys = requests.map((request) => request.arguments.idempotencyKey);
    expect(keys[0]).toMatch(/^saint-mcp-[a-f0-9]{40}$/u);
    expect(keys[1]).toBe(keys[0]);
    expect(keys[2]).not.toBe(keys[0]);
    expect(keys[3]).not.toBe(keys[0]);

    expect(execute).toHaveBeenCalledWith(
      expect.objectContaining({
        name: "browser_navigate",
        arguments: expect.objectContaining({
          url: "https://www.youtube.com/@Amixem",
          idempotencyKey: expect.any(String),
        }),
      }),
    );
  });

  it("rejects an explicit invalid retry key instead of silently replacing it", async () => {
    const execute = vi.fn();
    const tools = makeAgentGatewayBrowserTools({
      available: true,
      execute: execute as never,
    });
    const open = tools.find((tool) => tool.definition.name === "browser_open")!;

    const result = await Effect.runPromise(
      open.handler({ url: "https://www.youtube.com", idempotencyKey: "" }, context),
    );

    expect(result.isError).toBe(true);
    const content = result.content[0];
    expect(JSON.parse(content?.type === "text" ? content.text : "null")).toMatchObject({
      error: { code: "BrowserInvalidArguments", phase: "input" },
    });
    expect(execute).not.toHaveBeenCalled();
  });

  it("validates every browser_* tool end-to-end against the live Rust BrowserManager pipe when built", async () => {
    const repoRoot = path.resolve(import.meta.dirname, "../../../..");
    const ext = process.platform === "win32" ? ".exe" : "";
    const candidates = [
      path.join(repoRoot, `apps/desktop-rust/target/release/examples/browser_host_bridge${ext}`),
      path.join(repoRoot, `apps/desktop-rust/target/debug/examples/browser_host_bridge${ext}`),
    ];
    let binaryPath: string | null = null;
    for (const candidate of candidates) {
      try {
        await access(candidate);
        binaryPath = candidate;
        break;
      } catch {
        // try next
      }
    }
    if (!binaryPath) {
      return;
    }

    const child = spawn(binaryPath, [], { stdio: ["pipe", "pipe", "pipe"], windowsHide: true });
    const handshake = await new Promise<{ pipePath: string; capability: string }>(
      (resolve, reject) => {
        let stdout = "";
        let stderr = "";
        const timer = setTimeout(() => {
          child.kill();
          reject(new Error(`Timed out starting Rust browser_host_bridge: ${stderr}`));
        }, 10_000);
        child.stdout.setEncoding("utf8");
        child.stderr.setEncoding("utf8");
        child.stderr.on("data", (chunk: string) => {
          stderr += chunk;
        });
        child.stdout.on("data", (chunk: string) => {
          stdout += chunk;
          const nl = stdout.indexOf("\n");
          if (nl >= 0) {
            clearTimeout(timer);
            resolve(
              JSON.parse(stdout.slice(0, nl).trim()) as { pipePath: string; capability: string },
            );
          }
        });
      },
    );

    const host = makeBrowserAutomationHost({
      SAINT_BROWSER_HOST_PIPE_PATH: handshake.pipePath,
      SAINT_BROWSER_HOST_CAPABILITY: handshake.capability,
    });
    expect(host.available).toBe(true);
    const saveProof = vi.fn(async () => "/tmp/live-rust-browser-proof.png");
    const tools = makeAgentGatewayBrowserTools(host, { saveProof });
    const toolByName = (name: string) => tools.find((tool) => tool.definition.name === name)!;

    try {
      // 1. Concurrent 10-way browser_status burst over real Windows Named Pipe / Unix socket
      const burst = await Promise.all(
        Array.from({ length: 10 }, (_, idx) =>
          Effect.runPromise(
            toolByName("browser_status").handler({}, { ...context, jsonRpcRequestId: idx + 1 }),
          ),
        ),
      );
      for (const res of burst) {
        expect(res.isError).not.toBe(true);
        expect(res.structuredContent).toEqual({
          available: true,
          physicalScope: "visible-shared-electron-webview",
          assignedTabId: null,
          authorization: "not-required",
        });
      }

      // 2. browser_tabs (empty)
      const emptyTabs = await Effect.runPromise(toolByName("browser_tabs").handler({}, context));
      expect(emptyTabs.isError).not.toBe(true);
      expect(emptyTabs.structuredContent).toEqual({
        tabs: [],
        activeTabId: null,
        assignedTabId: null,
      });

      // 3. browser_open creates tab, then reuses it when reuse=true
      const opened = await Effect.runPromise(
        toolByName("browser_open").handler({ url: "http://localhost:5921" }, context),
      );
      expect(opened.isError).not.toBe(true);
      expect(opened.structuredContent).toMatchObject({
        finalUrl: "http://localhost:5921",
        disposition: "created",
        loadState: "load",
        redirects: [],
      });
      const tabId = (opened.structuredContent as { tabId: string }).tabId;

      const reused = await Effect.runPromise(
        toolByName("browser_open").handler({ show: false, reuse: true }, context),
      );
      expect(reused.isError).not.toBe(true);
      expect(reused.structuredContent).toMatchObject({
        tabId,
        disposition: "reused",
        finalUrl: "http://localhost:5921",
      });

      // 4. browser_navigate -> browser_back -> browser_forward -> browser_reload
      const nav = await Effect.runPromise(
        toolByName("browser_navigate").handler({ url: "https://example.com" }, context),
      );
      expect(nav.isError).not.toBe(true);
      expect(nav.structuredContent).toMatchObject({
        tabId,
        finalUrl: "https://example.com",
      });

      const back = await Effect.runPromise(toolByName("browser_back").handler({}, context));
      expect(back.isError).not.toBe(true);
      expect(back.structuredContent).toMatchObject({
        tabId,
        finalUrl: "http://localhost:5921",
      });

      const fwd = await Effect.runPromise(toolByName("browser_forward").handler({}, context));
      expect(fwd.isError).not.toBe(true);
      expect(fwd.structuredContent).toMatchObject({
        tabId,
        finalUrl: "https://example.com",
      });

      const reloaded = await Effect.runPromise(toolByName("browser_reload").handler({}, context));
      expect(reloaded.isError).not.toBe(true);
      expect(reloaded.structuredContent).toMatchObject({
        tabId,
        finalUrl: "https://example.com",
      });

      // 5. browser_resize, browser_screenshot (proof), browser_logs
      const resized = await Effect.runPromise(
        toolByName("browser_resize").handler({ width: 1280, height: 720 }, context),
      );
      expect(resized.isError).not.toBe(true);
      expect(resized.structuredContent).toEqual({
        tabId,
        requested: { width: 1280, height: 720 },
        observed: { width: 1280, height: 720, deviceScaleFactor: 1 },
      });

      const shot = await Effect.runPromise(
        toolByName("browser_screenshot").handler({ kind: "proof" }, context),
      );
      expect(shot.isError).not.toBe(true);
      expect(shot.structuredContent).toMatchObject({
        tabId,
        url: "https://example.com",
        mode: "viewport",
        clipped: false,
        artifactPath: "/tmp/live-rust-browser-proof.png",
        image: { mimeType: "image/png" },
      });
      expect(shot.content[1]).toMatchObject({ type: "image", mimeType: "image/png" });

      const logs = await Effect.runPromise(toolByName("browser_logs").handler({}, context));
      expect(logs.isError).not.toBe(true);
      expect(logs.structuredContent).toMatchObject({
        tabId,
        entries: [],
        droppedCount: 0,
        truncated: false,
      });

      // 6. Cross-thread scope violation & disallowed file: URL & unsupported browser_run
      const crossThread = await Effect.runPromise(
        toolByName("browser_logs").handler(
          { tabId },
          { ...context, callerThreadId: "thread-other" },
        ),
      );
      expect(crossThread.isError).toBe(true);
      expect(
        JSON.parse(crossThread.content[0]?.type === "text" ? crossThread.content[0].text : "null"),
      ).toMatchObject({ error: { code: "BrowserTabScopeViolation" } });

      const blocked = await Effect.runPromise(
        toolByName("browser_navigate").handler({ url: "file:///etc/passwd" }, context),
      );
      expect(blocked.isError).toBe(true);
      expect(
        JSON.parse(blocked.content[0]?.type === "text" ? blocked.content[0].text : "null"),
      ).toMatchObject({ error: { code: "BrowserNavigationBlocked" } });

      const runUnsupported = await Effect.runPromise(
        toolByName("browser_run").handler({ code: "return 1" }, context),
      );
      expect(runUnsupported.isError).toBe(true);
      expect(
        JSON.parse(
          runUnsupported.content[0]?.type === "text" ? runUnsupported.content[0].text : "null",
        ),
      ).toMatchObject({ error: { code: "BrowserInputUnsupported" } });

      // 7. browser_close
      const closed = await Effect.runPromise(toolByName("browser_close").handler({}, context));
      expect(closed.isError).not.toBe(true);
      expect(closed.structuredContent).toEqual({
        closedTabId: tabId,
        activeTabId: null,
      });
    } finally {
      child.stdin.end();
      child.kill();
    }
  });
});
