import { mkdir, mkdtemp, readFile, rm, writeFile } from "node:fs/promises";
import os from "node:os";
import path from "node:path";
import { Effect } from "effect";
import { describe, expect, it } from "vitest";

import { LedgerHandle, type EditorDiagnostic } from "@saint/contracts";
import { computeLineHash, createTsFastToolsEngine, formatAnchor } from "../fastTools/index.ts";
import type { EditorLanguageShape } from "../editor/Services/EditorLanguage.ts";
import type { LedgerPutHandleInput, LedgerShape } from "../ledger/Services/Ledger.ts";
import { makeAgentGatewayFastFileTools } from "./fastFileTools.ts";
import { filterToolsByCapability, type ToolContext, type ToolEntry } from "./toolRuntime.ts";
import type { AgentGatewayCapability } from "./Services/AgentGatewaySessionRegistry.ts";

function makeToolContext(capabilities: readonly AgentGatewayCapability[]): ToolContext {
  return {
    principal: {
      kind: "provider-session",
      sessionKey: "session-1",
      threadId: "thread-1",
      provider: "antigravity",
      turnId: "turn-1",
    },
    callerThreadId: "thread-1",
    callerThreadLabel: "Fast Tools Test",
    callerSessionKey: "session-1",
    callerProvider: "antigravity",
    callerCapabilities: new Set(capabilities),
    callerTurnId: "turn-1",
    assertCallerTurnActive: () => Effect.void,
    jsonRpcRequestId: 1,
  };
}

async function callTool(
  tools: ReadonlyArray<ToolEntry>,
  name: string,
  args: Record<string, unknown>,
  context: ToolContext,
) {
  const tool = tools.find((entry) => entry.definition.name === name);
  if (!tool) throw new Error(`Missing tool ${name}`);
  const result = await Effect.runPromise(tool.handler(args, context));
  const text = result.content[0]?.type === "text" ? result.content[0].text : "";
  return { isError: result.isError === true, text, json: result.isError ? null : JSON.parse(text) };
}

describe("makeAgentGatewayFastFileTools", () => {
  it("hides all write tools unless workspace:write is granted", async () => {
    const workspace = await mkdtemp(path.join(os.tmpdir(), "saint-fast-cap-"));
    try {
      const tools = makeAgentGatewayFastFileTools({
        engine: createTsFastToolsEngine(),
        resolveWorkspaceRoot: () => Effect.succeed(workspace),
      });

      const readOnly = filterToolsByCapability(
        tools,
        new Set<AgentGatewayCapability>(["thread:read"]),
      );
      expect(readOnly.map((t) => t.definition.name)).toEqual([
        "saint_repo_map",
        "saint_code_read",
        "saint_code_search",
        "saint_batch",
      ]);

      const fullAccess = filterToolsByCapability(
        tools,
        new Set<AgentGatewayCapability>(["thread:read", "workspace:write"]),
      );
      expect(fullAccess.map((t) => t.definition.name)).toEqual([
        "saint_repo_map",
        "saint_code_read",
        "saint_code_search",
        "saint_batch",
        "saint_write_file",
        "saint_patch_lines",
        "saint_patch_symbol",
        "saint_replace_in_files",
        "saint_patch_json",
        "saint_run_check",
      ]);
      for (const tool of fullAccess) {
        expect(tool.definition._meta).toEqual({ "anthropic/alwaysLoad": true });
      }
      for (const writeName of [
        "saint_write_file",
        "saint_patch_lines",
        "saint_patch_symbol",
        "saint_replace_in_files",
        "saint_patch_json",
        "saint_run_check",
      ]) {
        const entry = tools.find((t) => t.definition.name === writeName)!;
        expect(entry.requiredCapability).toBe("workspace:write");
        expect(entry.requiresActiveTurn).toBe(true);
      }
    } finally {
      await rm(workspace, { recursive: true, force: true, maxRetries: 10, retryDelay: 50 });
    }
  });

  it("supports outline -> anchor patch -> incremental LSP diagnostics reporting only new errors", async () => {
    const workspace = await mkdtemp(path.join(os.tmpdir(), "saint-fast-mcp-"));
    try {
      const filePath = path.join(workspace, "app.ts");
      await writeFile(
        filePath,
        ["export function greet(name: string): string {", '  return "hi " + name;', "}", ""].join(
          "\n",
        ),
        "utf8",
      );

      // Mock warm LSP reporting one pre-existing warning plus an error only when `badVar` appears.
      const mockLsp: EditorLanguageShape = {
        request: async (_clientId, input) => {
          const contents = input.documents[0]?.contents ?? "";
          const diagnostics: EditorDiagnostic[] = [
            {
              start: 0,
              length: 6,
              severity: "warning",
              message: "Pre-existing warning",
              code: 6133,
              unnecessary: false,
              deprecated: false,
            },
          ];
          const badIdx = contents.indexOf("badVar");
          if (badIdx >= 0) {
            diagnostics.push({
              start: badIdx,
              length: 6,
              severity: "error",
              message: "Cannot find name 'badVar'.",
              code: 2304,
              unnecessary: false,
              deprecated: false,
            });
          }
          return { version: 1, diagnostics };
        },
        dispose: () => undefined,
      };

      const tools = makeAgentGatewayFastFileTools({
        engine: createTsFastToolsEngine(),
        editorLanguage: mockLsp,
        resolveWorkspaceRoot: () => Effect.succeed(workspace),
      });
      const ctx = makeToolContext(["thread:read", "workspace:write"]);

      // 1. Outline read
      const outline = await callTool(
        tools,
        "saint_code_read",
        { path: "app.ts", mode: "outline" },
        ctx,
      );
      expect(outline.isError).toBe(false);
      expect(outline.json.symbols).toHaveLength(1);
      expect(outline.json.symbols[0].name).toBe("greet");

      // 2. Patch with badVar -> syntax OK, newDiagnostics reports ONLY the newly introduced TS2304
      const line2Anchor = formatAnchor(2, '  return "hi " + name;');
      const patched = await callTool(
        tools,
        "saint_patch_lines",
        {
          path: "app.ts",
          etag: outline.json.etag,
          edits: [{ start: line2Anchor, content: "  return badVar;" }],
        },
        ctx,
      );
      expect(patched.isError).toBe(false);
      expect(patched.json.ok).toBe(true);
      expect(patched.json.syntax.ok).toBe(true);
      expect(patched.json.newDiagnostics).toHaveLength(1);
      expect(patched.json.newDiagnostics[0]).toMatchObject({
        severity: "error",
        code: 2304,
        line: 2,
        message: "Cannot find name 'badVar'.",
      });

      // 3. Stale anchor retry returns fresh window containing updated hash for line 2
      const stale = await callTool(
        tools,
        "saint_patch_lines",
        {
          path: "app.ts",
          edits: [{ start: line2Anchor, content: "  return name;" }],
        },
        ctx,
      );
      expect(stale.isError).toBe(false);
      expect(stale.json.ok).toBe(false);
      expect(stale.json.stale).toBe(true);
      expect(stale.json.windows[0].lines).toContain(
        `2#${computeLineHash("  return badVar;")}|  return badVar;`,
      );

      // 4. Patch JSON preserves comments via saint_patch_json
      await writeFile(
        path.join(workspace, "package.json"),
        '{\n  "name": "demo",\n  "scripts": {\n    "test": "vitest"\n  }\n}\n',
      );
      const patchedJson = await callTool(
        tools,
        "saint_patch_json",
        {
          path: "package.json",
          ops: [{ op: "set", pointer: "/scripts/lint", value: "oxlint" }],
        },
        ctx,
      );
      expect(patchedJson.isError).toBe(false);
      expect(patchedJson.json.ok).toBe(true);
      expect(await readFile(path.join(workspace, "package.json"), "utf8")).toContain(
        '"lint": "oxlint"',
      );

      // 5. Patch symbol by name without line numbers or oldText
      const symPatched = await callTool(
        tools,
        "saint_patch_symbol",
        {
          path: "app.ts",
          symbol: "greet",
          content: [
            "export function greet(name: string): string {",
            "  return `hello ${name}`;",
            "}",
          ].join("\n"),
        },
        ctx,
      );
      expect(symPatched.isError).toBe(false);
      expect(symPatched.json.ok).toBe(true);
      expect(symPatched.json.symbol).toBe("greet");
      expect(symPatched.json.syntax.ok).toBe(true);
      expect(symPatched.json.newDiagnostics).toEqual([]);
      expect(await readFile(filePath, "utf8")).toContain("return `hello ${name}`;");

      // Stale ETag on patch_symbol refuses without writing
      const staleSym = await callTool(
        tools,
        "saint_patch_symbol",
        {
          path: "app.ts",
          symbol: "greet",
          etag: "0000000000000000",
          content: "export function greet() { return ''; }",
        },
        ctx,
      );
      expect(staleSym.isError).toBe(false);
      expect(staleSym.json.ok).toBe(false);
      expect(staleSym.json.stale).toBe(true);
      expect(await readFile(filePath, "utf8")).toContain("return `hello ${name}`;");
    } finally {
      await rm(workspace, { recursive: true, force: true, maxRetries: 10, retryDelay: 50 });
    }
  });

  it("batches parallel reads, serializes writes, enforces per-call capabilities, and honors stopOnError", async () => {
    const workspace = await mkdtemp(path.join(os.tmpdir(), "saint-fast-batch-"));
    try {
      await writeFile(path.join(workspace, "a.ts"), "export const a = 1;\n");
      await writeFile(path.join(workspace, "b.ts"), "export const b = 2;\n");

      const tools = makeAgentGatewayFastFileTools({
        engine: createTsFastToolsEngine(),
        resolveWorkspaceRoot: () => Effect.succeed(workspace),
      });

      // Read-only caller can batch reads but write sub-calls are denied with capability_denied
      const readOnlyCtx = makeToolContext(["thread:read"]);
      const deniedBatch = await callTool(
        tools,
        "saint_batch",
        {
          calls: [
            { tool: "saint_code_read", arguments: { path: "a.ts", mode: "lines" } },
            {
              tool: "saint_patch_lines",
              arguments: {
                path: "a.ts",
                edits: [
                  { start: formatAnchor(1, "export const a = 1;"), content: "export const a = 9;" },
                ],
              },
            },
            { tool: "saint_code_read", arguments: { path: "b.ts", mode: "lines" } },
          ],
        },
        readOnlyCtx,
      );
      expect(deniedBatch.isError).toBe(false);
      expect(deniedBatch.json.ok).toBe(false);
      expect(deniedBatch.json.results[0].ok).toBe(true);
      expect(deniedBatch.json.results[1].ok).toBe(false);
      expect(deniedBatch.json.results[1].error).toContain("capability_denied");
      // Default stopOnError=true for write batches skips subsequent call
      expect(deniedBatch.json.results[2].skipped).toBe(true);
      expect(await readFile(path.join(workspace, "a.ts"), "utf8")).toBe("export const a = 1;\n");

      // Full-access caller runs parallel reads -> sequential write -> read seeing the written value
      const fullCtx = makeToolContext(["thread:read", "workspace:write"]);
      const fullBatch = await callTool(
        tools,
        "saint_batch",
        {
          calls: [
            { tool: "saint_code_read", arguments: { path: "a.ts", mode: "lines" } },
            { tool: "saint_code_read", arguments: { path: "b.ts", mode: "lines" } },
            {
              tool: "saint_patch_lines",
              arguments: {
                path: "a.ts",
                edits: [
                  {
                    start: formatAnchor(1, "export const a = 1;"),
                    content: "export const a = 99;",
                  },
                ],
              },
            },
            { tool: "saint_code_read", arguments: { path: "a.ts", mode: "lines" } },
          ],
        },
        fullCtx,
      );
      expect(fullBatch.isError).toBe(false);
      expect(fullBatch.json.ok).toBe(true);
      expect(fullBatch.json.executed).toBe(4);
      expect(fullBatch.json.results[3].result.content).toContain("export const a = 99;");
    } finally {
      await rm(workspace, { recursive: true, force: true, maxRetries: 10, retryDelay: 50 });
    }
  });

  it("runs allowlisted check commands via saint_run_check, filters output, and persists full log to Ledger", async () => {
    const workspace = await mkdtemp(path.join(os.tmpdir(), "saint-fast-check-"));
    try {
      await mkdir(path.join(workspace, "subpkg"), { recursive: true });
      const storedHandles: LedgerPutHandleInput[] = [];
      const mockLedger: LedgerShape = {
        append: () => Effect.die("unused"),
        listByFlow: () => Effect.succeed([]),
        verify: () => Effect.die("unused"),
        exportJsonl: () => Effect.succeed(""),
        putHandle: (entry) => {
          storedHandles.push(entry);
          return Effect.succeed(LedgerHandle.makeUnsafe(`log:deadbeef000${storedHandles.length}`));
        },
        getHandle: () => Effect.succeed(null),
      };

      const tools = makeAgentGatewayFastFileTools({
        engine: createTsFastToolsEngine(),
        ledger: mockLedger,
        resolveWorkspaceRoot: () => Effect.succeed(workspace),
      });
      const ctx = makeToolContext(["thread:read", "workspace:write"]);

      // Non-allowlisted command is rejected before spawning
      const badCmd = await callTool(
        tools,
        "saint_run_check",
        { command: "bash", args: ["-c", "echo nope"] },
        ctx,
      );
      expect(badCmd.isError).toBe(true);
      expect(badCmd.text).toContain("Unsupported check command");

      // Escaping cwdSubdir is rejected before spawning
      const badSubdir = await callTool(
        tools,
        "saint_run_check",
        { command: "node", args: ["-e", "console.log('hi')"], cwdSubdir: "../outside" },
        ctx,
      );
      expect(badSubdir.isError).toBe(true);
      expect(badSubdir.text).toContain("escapes_workspace");

      // Failing command with tsc-formatted stderr is parsed and full log is saved to Ledger
      const failCheck = await callTool(
        tools,
        "saint_run_check",
        {
          command: "node",
          args: [
            "-e",
            "for (let i = 0; i < 40; i++) console.log('noise line ' + i); console.error(\"src/demo.ts(7,3): error TS2322: Type 'string' is not assignable to type 'number'.\"); process.exit(1);",
          ],
          cwdSubdir: "subpkg",
        },
        ctx,
      );
      expect(failCheck.isError).toBe(false);
      expect(failCheck.json.ok).toBe(false);
      expect(failCheck.json.exitCode).toBe(1);
      expect(failCheck.json.runner).toBe("tsc");
      expect(failCheck.json.cwd).toBe("subpkg");
      expect(failCheck.json.totalFailures).toBe(1);
      expect(failCheck.json.failures[0]).toMatchObject({
        title: "TS2322: Type 'string' is not assignable to type 'number'.",
        location: "src/demo.ts:7:3",
      });
      expect(failCheck.json.fullLogHandle).toBe("log:deadbeef0001");
      expect(failCheck.json.fullLogLines).toBeGreaterThanOrEqual(41);
      expect(storedHandles).toHaveLength(1);
      expect(storedHandles[0]).toMatchObject({
        kind: "log",
        taint: "untrusted",
        createdBy: "thread:thread-1",
      });
      expect(storedHandles[0]!.content).toContain("noise line 39");
    } finally {
      await rm(workspace, { recursive: true, force: true, maxRetries: 10, retryDelay: 50 });
    }
  });

  it("exposes saint_repo_map, automatic per-thread delta re-reads, and fuzzy path suggestions", async () => {
    const workspace = await mkdtemp(path.join(os.tmpdir(), "saint-fast-repomap-delta-"));
    try {
      await mkdir(path.join(workspace, "src"), { recursive: true });
      const longBody = Array.from({ length: 30 }, (_, i) => `export const item_${i} = ${i};`).join(
        "\n",
      );
      await writeFile(
        path.join(workspace, "src", "engine.ts"),
        `export function runEngine(x: number): number {\n  return x + 1;\n}\n${longBody}\n`,
        "utf8",
      );
      await writeFile(
        path.join(workspace, "src", "caller.ts"),
        'import { runEngine } from "./engine";\nexport const result = runEngine(41);\n',
        "utf8",
      );

      const tools = makeAgentGatewayFastFileTools({
        engine: createTsFastToolsEngine(),
        resolveWorkspaceRoot: () => Effect.succeed(workspace),
      });
      const ctx = makeToolContext(["thread:read", "workspace:write"]);

      // 1. saint_repo_map ranks referenced symbols and fits inside budgetTokens
      const mapRes = await callTool(
        tools,
        "saint_repo_map",
        { focusPaths: ["src/caller.ts"], budgetTokens: 800 },
        ctx,
      );
      expect(mapRes.isError).toBe(false);
      expect(mapRes.json.filesIncluded).toBe(2);
      expect(mapRes.json.map).toContain("src/engine.ts:");
      expect(mapRes.json.map).toContain("runEngine");

      // 2. Automatic per-thread delta re-read: first read full -> second read unchanged -> after patch returns compact anchored delta -> full:true returns full file
      const firstRead = await callTool(tools, "saint_code_read", { path: "src/engine.ts" }, ctx);
      expect(firstRead.isError).toBe(false);
      expect(firstRead.json.unchanged).toBeUndefined();
      expect(firstRead.json.content).toContain("export const item_29 = 29;");

      const repeatUnchanged = await callTool(
        tools,
        "saint_code_read",
        { path: "src/engine.ts" },
        ctx,
      );
      expect(repeatUnchanged.isError).toBe(false);
      expect(repeatUnchanged.json.unchanged).toBe(true);
      expect(repeatUnchanged.json.content).toBeUndefined();

      // Modify line 2 via saint_patch_lines
      const patchRes = await callTool(
        tools,
        "saint_patch_lines",
        {
          path: "src/engine.ts",
          edits: [{ start: formatAnchor(2, "  return x + 1;"), content: "  return x + 42;" }],
        },
        ctx,
      );
      expect(patchRes.json.ok).toBe(true);

      // Re-read returns compact delta containing fresh anchor for changed line
      const deltaRead = await callTool(tools, "saint_code_read", { path: "src/engine.ts" }, ctx);
      expect(deltaRead.isError).toBe(false);
      expect(deltaRead.json.delta).toBe(true);
      expect(deltaRead.json.changedLines).toBeGreaterThanOrEqual(1);
      expect(deltaRead.json.content).toContain(
        `2#${computeLineHash("  return x + 42;")}|  return x + 42;`,
      );
      expect(deltaRead.json.content).toContain("unchanged lines omitted");

      // full:true bypasses unchanged/delta and returns full content
      const forcedFull = await callTool(
        tools,
        "saint_code_read",
        { path: "src/engine.ts", full: true },
        ctx,
      );
      expect(forcedFull.isError).toBe(false);
      expect(forcedFull.json.unchanged).toBeUndefined();
      expect(forcedFull.json.delta).toBeUndefined();
      expect(forcedFull.json.content).toContain("export const item_29 = 29;");

      // 3. Fuzzy "Did you mean?" path suggestion on not_found
      const missing = await callTool(tools, "saint_code_read", { path: "src/engne.ts" }, ctx);
      expect(missing.isError).toBe(true);
      expect(missing.text).toContain("Did you mean:");
      expect(missing.text).toContain("src/engine.ts");

      // 4. saint_write_file creates nested files atomically, guards overwrite, and works inside saint_batch
      const createdBatch = await callTool(
        tools,
        "saint_batch",
        {
          calls: [
            {
              tool: "saint_write_file",
              arguments: {
                path: "src/newdir/helper.ts",
                content: "export const doubled = (n: number): number => n * 2;\n",
              },
            },
            {
              tool: "saint_code_read",
              arguments: { path: "src/newdir/helper.ts", mode: "lines" },
            },
          ],
        },
        ctx,
      );
      expect(createdBatch.isError).toBe(false);
      expect(createdBatch.json.ok).toBe(true);
      expect(createdBatch.json.results[0].result).toMatchObject({
        ok: true,
        created: true,
        totalLines: 1,
      });
      expect(createdBatch.json.results[1].result.content).toContain("export const doubled");

      // Overwrite blocked unless overwrite:true or matching etag
      const blockedOverwrite = await callTool(
        tools,
        "saint_write_file",
        { path: "src/newdir/helper.ts", content: "export const x = 1;\n" },
        ctx,
      );
      expect(blockedOverwrite.isError).toBe(false);
      expect(blockedOverwrite.json.ok).toBe(false);
      expect(blockedOverwrite.json.conflict).toBe(true);
    } finally {
      await rm(workspace, { recursive: true, force: true, maxRetries: 10, retryDelay: 50 });
    }
  });
});
