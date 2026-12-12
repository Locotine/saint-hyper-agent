// FILE: measure.ts
// Purpose: Phase 2 Fast Harness benchmark measuring:
//          1) Host policy & MCP tool schema budget (approval-required vs full-access)
//          2) Payload token reduction (whole-file + oldText vs outline/symbol + anchor patch)
//          3) Real p50/p95 latency (ms) of TypeScript fallback vs Native Rust loopback TCP bridge
//             across read (lines/outline/symbol), search, patchLines, patchStructured, syntaxCheck.
// Usage:   bun run benchmarks/fast-harness/measure.ts [--rust-example <path-to-fast_tools_bridge>]

import { spawn } from "node:child_process";
import { mkdir, mkdtemp, readFile, rm, writeFile } from "node:fs/promises";
import os from "node:os";
import path from "node:path";
import { performance } from "node:perf_hooks";

import {
  createRustBridgeFastToolsEngine,
  createTsFastToolsEngine,
  formatAnchor,
  type FastToolsEngine,
} from "../../apps/server/src/fastTools/index.ts";
import { makeAgentGatewayFastFileTools } from "../../apps/server/src/agentGateway/fastFileTools.ts";
import { renderSaintHarnessPolicy } from "../../apps/server/src/agentGateway/harnessPolicy.ts";
import { filterToolsByCapability } from "../../apps/server/src/agentGateway/toolRuntime.ts";
import type { AgentGatewayCapability } from "../../apps/server/src/agentGateway/Services/AgentGatewaySessionRegistry.ts";

const REPO_ROOT = path.resolve(import.meta.dirname, "../..");

function percentile(sorted: readonly number[], p: number): number {
  if (sorted.length === 0) return 0;
  const idx = Math.min(sorted.length - 1, Math.floor((p / 100) * sorted.length));
  return Number(sorted[idx]!.toFixed(2));
}

async function benchOp(
  iterations: number,
  fn: () => Promise<unknown>,
): Promise<{
  readonly p50Ms: number;
  readonly p95Ms: number;
  readonly minMs: number;
}> {
  // Warmup
  for (let i = 0; i < 3; i += 1) {
    await fn();
  }
  const samples: number[] = [];
  for (let i = 0; i < iterations; i += 1) {
    const start = performance.now();
    await fn();
    samples.push(performance.now() - start);
  }
  samples.sort((a, b) => a - b);
  return {
    p50Ms: percentile(samples, 50),
    p95Ms: percentile(samples, 95),
    minMs: Number(samples[0]!.toFixed(2)),
  };
}

async function startRustBridgeExample(
  binaryPath: string,
): Promise<{ readonly engine: FastToolsEngine; readonly stop: () => void }> {
  const child = spawn(binaryPath, [], { stdio: ["pipe", "pipe", "pipe"] });
  const handshake = await new Promise<{ port: number; token: string }>((resolve, reject) => {
    let stdout = "";
    let stderr = "";
    const timer = setTimeout(() => {
      child.kill();
      reject(new Error(`Timed out waiting for fast_tools_bridge handshake. stderr=${stderr}`));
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
        try {
          resolve(JSON.parse(stdout.slice(0, nl).trim()) as { port: number; token: string });
        } catch (err) {
          reject(err);
        }
      }
    });
    child.once("exit", (code) => {
      clearTimeout(timer);
      reject(new Error(`fast_tools_bridge exited early with code ${code}: ${stderr}`));
    });
  });

  const engine = createRustBridgeFastToolsEngine({
    port: handshake.port,
    token: handshake.token,
  });
  return {
    engine,
    stop: () => {
      engine.dispose?.();
      child.stdin.end();
      child.kill();
    },
  };
}

async function benchmarkEngine(
  label: string,
  engine: FastToolsEngine,
  repoCwd: string,
  scratchCwd: string,
) {
  const sampleTsPath = "apps/server/src/agentGateway/editorTools.ts";
  const readLines = await benchOp(25, () =>
    engine.read({ cwd: repoCwd, path: sampleTsPath, mode: "lines", start: 1, end: 120 }),
  );
  const readOutline = await benchOp(25, () =>
    engine.read({ cwd: repoCwd, path: sampleTsPath, mode: "outline" }),
  );
  const readSymbol = await benchOp(25, () =>
    engine.read({
      cwd: repoCwd,
      path: sampleTsPath,
      mode: "symbol",
      symbol: "lineCharacterToUtf16Offset",
    }),
  );
  const searchScoped = await benchOp(15, () =>
    engine.search({
      cwd: repoCwd,
      query: "applyWorkspaceFileEdits",
      glob: "apps/server/src/**/*.ts",
      limit: 50,
    }),
  );

  // Scratch copy for mutating patch benchmarks
  const patchFile = path.join(scratchCwd, "patch-target.ts");
  let toggle = false;
  const lineA = '  return "state-a";';
  const lineB = '  return "state-b";';
  await writeFile(
    patchFile,
    ["export function toggleState(): string {", lineA, "}", ""].join("\n"),
    "utf8",
  );
  const patchLines = await benchOp(25, async () => {
    const current = toggle ? lineB : lineA;
    const next = toggle ? lineA : lineB;
    toggle = !toggle;
    const res = await engine.patchLines({
      cwd: scratchCwd,
      path: "patch-target.ts",
      edits: [{ start: formatAnchor(2, current), content: next }],
    });
    if (!res.ok) throw new Error(`Patch failed in ${label}: ${res.reason}`);
  });

  const jsonFile = path.join(scratchCwd, "config.jsonc");
  await writeFile(
    jsonFile,
    '{\n  // benchmark config\n  "compilerOptions": {\n    "strict": false\n  }\n}\n',
    "utf8",
  );
  let flag = false;
  const patchStructured = await benchOp(25, async () => {
    flag = !flag;
    const res = await engine.patchStructured({
      cwd: scratchCwd,
      path: "config.jsonc",
      ops: [{ op: "set", pointer: "/compilerOptions/strict", value: flag }],
    });
    if (!res.ok) throw new Error(`Structured patch failed in ${label}`);
  });

  const syntaxCheck = await benchOp(25, () =>
    engine.syntaxCheck({ cwd: repoCwd, path: sampleTsPath }),
  );

  return {
    backend: label,
    readLines,
    readOutline,
    readSymbol,
    searchScoped,
    patchLines,
    patchStructured,
    syntaxCheck,
  };
}

async function main() {
  const args = process.argv.slice(2);
  const exampleFlagIdx = args.indexOf("--rust-example");
  const defaultExample = path.join(
    REPO_ROOT,
    "apps/desktop-rust/target/release/examples",
    process.platform === "win32" ? "fast_tools_bridge.exe" : "fast_tools_bridge",
  );
  const rustExamplePath =
    exampleFlagIdx >= 0 && args[exampleFlagIdx + 1]
      ? path.resolve(args[exampleFlagIdx + 1]!)
      : defaultExample;

  // 1. Policy & MCP schema metrics
  const tools = makeAgentGatewayFastFileTools({
    engine: createTsFastToolsEngine(),
    resolveWorkspaceRoot: () => {
      throw new Error("not called during schema measurement");
    },
  });
  const readOnlyDefs = filterToolsByCapability(
    tools,
    new Set<AgentGatewayCapability>(["thread:read"]),
  ).map((t) => t.definition);
  const fullAccessDefs = filterToolsByCapability(
    tools,
    new Set<AgentGatewayCapability>(["thread:read", "workspace:write"]),
  ).map((t) => t.definition);

  const policyApproval = renderSaintHarnessPolicy({ gatewayControlAvailable: true });
  const policyFullAccess = renderSaintHarnessPolicy({
    gatewayControlAvailable: true,
    workspaceWrite: true,
  });

  // 2. Payload comparison on a real large server file (editorTools.ts, ~1200 lines)
  const sampleRel = "apps/server/src/agentGateway/editorTools.ts";
  const fullFileRaw = await readFile(path.join(REPO_ROOT, sampleRel), "utf8");
  const tsEngine = createTsFastToolsEngine();
  const outlineRes = await tsEngine.read({ cwd: REPO_ROOT, path: sampleRel, mode: "outline" });
  const symbolRes = await tsEngine.read({
    cwd: REPO_ROOT,
    path: sampleRel,
    mode: "symbol",
    symbol: "lineCharacterToUtf16Offset",
  });
  const unchangedRes = await tsEngine.read({
    cwd: REPO_ROOT,
    path: sampleRel,
    mode: "lines",
    ifNoneMatch: outlineRes.etag,
  });

  const payloadMetrics = {
    sampleFile: sampleRel,
    fullFileChars: fullFileRaw.length,
    outlineChars: JSON.stringify(outlineRes).length,
    symbolChars: JSON.stringify(symbolRes).length,
    unchangedChars: JSON.stringify(unchangedRes).length,
    outlineReductionPct: Number(
      ((1 - JSON.stringify(outlineRes).length / fullFileRaw.length) * 100).toFixed(1),
    ),
    symbolReductionPct: Number(
      ((1 - JSON.stringify(symbolRes).length / fullFileRaw.length) * 100).toFixed(1),
    ),
  };

  // 3. Latency benchmarks (TS fallback + Rust bridge if example binary exists)
  const scratchCwd = await mkdtemp(path.join(os.tmpdir(), "saint-fast-bench-"));
  try {
    const tsBench = await benchmarkEngine("typescript", tsEngine, REPO_ROOT, scratchCwd);

    let rustBench: Awaited<ReturnType<typeof benchmarkEngine>> | null = null;
    try {
      await readFile(rustExamplePath);
      const started = await startRustBridgeExample(rustExamplePath);
      try {
        rustBench = await benchmarkEngine("rust-bridge", started.engine, REPO_ROOT, scratchCwd);
      } finally {
        started.stop();
      }
    } catch {
      rustBench = null;
    }

    const report = {
      generatedAt: new Date().toISOString(),
      platform: process.platform,
      schemaAndPolicy: {
        policyApprovalChars: policyApproval.length,
        policyFullAccessChars: policyFullAccess.length,
        fastToolsReadOnlyCount: readOnlyDefs.length,
        fastToolsReadOnlySchemaChars: JSON.stringify(readOnlyDefs).length,
        fastToolsFullAccessCount: fullAccessDefs.length,
        fastToolsFullAccessSchemaChars: JSON.stringify(fullAccessDefs).length,
      },
      payloadMetrics,
      latency: {
        typescript: tsBench,
        rustBridge: rustBench,
      },
    };

    const outDir = path.join(REPO_ROOT, "benchmarks/fast-harness/results");
    await mkdir(outDir, { recursive: true });
    const outFile = path.join(outDir, "phase2.json");
    await writeFile(outFile, `${JSON.stringify(report, null, 2)}\n`, "utf8");
    console.log(JSON.stringify(report, null, 2));
  } finally {
    await rm(scratchCwd, { recursive: true, force: true, maxRetries: 10, retryDelay: 50 });
  }
}

void main();
