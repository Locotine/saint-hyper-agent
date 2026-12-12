// FILE: run-tasks.ts
// Purpose: Executes the 12-task Saint Fast Harness accuracy & speedup suite against
//          both the TS fallback engine and the live Rust fast_tools_bridge binary,
//          verifying 100% pass accuracy, parity, and saving benchmarks/fast-harness/results/phase3.json.
// Usage:   bun run benchmarks/fast-harness/run-tasks.ts

import { spawn } from "node:child_process";
import { mkdir, mkdtemp, readFile, rm, writeFile } from "node:fs/promises";
import os from "node:os";
import path from "node:path";
import { performance } from "node:perf_hooks";

import {
  createRustBridgeFastToolsEngine,
  createTsFastToolsEngine,
  filterCheckLog,
  formatAnchor,
  type FastToolsEngine,
} from "../../apps/server/src/fastTools/index.ts";

const REPO_ROOT = path.resolve(import.meta.dirname, "../..");

async function startRustBridge(binaryPath: string) {
  const child = spawn(binaryPath, [], { stdio: ["pipe", "pipe", "pipe"] });
  const handshake = await new Promise<{ port: number; token: string }>((resolve, reject) => {
    let stdout = "";
    let stderr = "";
    const timer = setTimeout(() => {
      child.kill();
      reject(new Error(`Timed out waiting for fast_tools_bridge handshake: ${stderr}`));
    }, 10_000);
    child.stdout.setEncoding("utf8");
    child.stderr.setEncoding("utf8");
    child.stderr.on("data", (d: string) => {
      stderr += d;
    });
    child.stdout.on("data", (d: string) => {
      stdout += d;
      const nl = stdout.indexOf("\n");
      if (nl >= 0) {
        clearTimeout(timer);
        resolve(JSON.parse(stdout.slice(0, nl).trim()) as { port: number; token: string });
      }
    });
  });
  const engine = createRustBridgeFastToolsEngine(handshake);
  return {
    engine,
    stop: () => {
      engine.dispose?.();
      child.stdin.end();
      child.kill();
    },
  };
}

async function seedFixtureWorkspace(dir: string) {
  await mkdir(path.join(dir, "src"), { recursive: true });
  await writeFile(
    path.join(dir, "src/calc.ts"),
    [
      "export function add(a: number, b: number): number {",
      "  return a + b + 1;",
      "}",
      "",
      "export function multiply(a: number, b: number): number {",
      "  return a * b + 0;",
      "}",
      "",
      "export class Calculator {",
      "  constructor(private readonly base: number) {}",
      "  compute(value: number): number {",
      "    return this.base - value;",
      "  }",
      "}",
      "",
    ].join("\n"),
    "utf8",
  );
  await writeFile(
    path.join(dir, "src/service.ts"),
    [
      "export const OLD_TOKEN_NAME = 'v1';",
      "export function getToken(): string {",
      "  return OLD_TOKEN_NAME;",
      "}",
      "",
    ].join("\n"),
    "utf8",
  );
  await writeFile(
    path.join(dir, "src/consumer.ts"),
    [
      'import { OLD_TOKEN_NAME } from "./service.ts";',
      "export const current = OLD_TOKEN_NAME;",
      "",
    ].join("\n"),
    "utf8",
  );
  await writeFile(
    path.join(dir, "tsconfig.json"),
    '{\n  // keep this comment\n  "compilerOptions": {\n    "strict": false\n  }\n}\n',
    "utf8",
  );
  await writeFile(
    path.join(dir, "Cargo.toml"),
    '[package]\n# crate version comment\nname = "demo"\nversion = "0.1.0"\n',
    "utf8",
  );
}

interface TaskResult {
  readonly id: string;
  readonly tier: string;
  readonly passed: boolean;
  readonly durationMs: number;
  readonly detail: string;
}

async function runSuiteOnEngine(label: string, engine: FastToolsEngine) {
  const dir = await mkdtemp(path.join(os.tmpdir(), `saint-suite-${label}-`));
  const results: TaskResult[] = [];
  const run = async (id: string, tier: string, fn: () => Promise<string>) => {
    const t0 = performance.now();
    try {
      const detail = await fn();
      results.push({
        id,
        tier,
        passed: true,
        durationMs: Number((performance.now() - t0).toFixed(2)),
        detail,
      });
    } catch (err) {
      results.push({
        id,
        tier,
        passed: false,
        durationMs: Number((performance.now() - t0).toFixed(2)),
        detail: err instanceof Error ? err.message : String(err),
      });
    }
  };

  try {
    await seedFixtureWorkspace(dir);

    let savedEtag = "";
    await run("t01-outline-read", "simple", async () => {
      const res = await engine.read({ cwd: dir, path: "src/calc.ts", mode: "outline" });
      savedEtag = res.etag;
      const names = (res.symbols ?? []).map((s) => s.name);
      for (const expected of ["add", "multiply", "Calculator"]) {
        if (!names.includes(expected)) throw new Error(`Missing symbol ${expected}`);
      }
      return `symbols=${names.join(",")}`;
    });

    await run("t02-symbol-read", "simple", async () => {
      const res = await engine.read({
        cwd: dir,
        path: "src/calc.ts",
        mode: "symbol",
        symbol: "multiply",
      });
      if (!(res.lines ?? []).join("\n").includes("return a * b + 0;")) {
        throw new Error("Missing expected symbol content");
      }
      return `span=${res.matchedSymbol?.startLine}-${res.matchedSymbol?.endLine}`;
    });

    await run("t03-etag-unchanged", "simple", async () => {
      const res = await engine.read({
        cwd: dir,
        path: "src/calc.ts",
        mode: "lines",
        ifNoneMatch: savedEtag,
      });
      if (!res.unchanged) throw new Error("Expected unchanged:true");
      return "unchanged=true (0 body lines)";
    });

    await run("t04-single-line-patch", "simple", async () => {
      const res = await engine.patchLines({
        cwd: dir,
        path: "src/calc.ts",
        etag: savedEtag,
        edits: [{ start: formatAnchor(2, "  return a + b + 1;"), content: "  return a + b;" }],
      });
      if (!res.ok) throw new Error(`Patch failed: ${res.reason}`);
      const text = await readFile(path.join(dir, "src/calc.ts"), "utf8");
      if (!text.includes("  return a + b;\n")) throw new Error("Line 2 not patched");
      return `newEtag=${res.newEtag}`;
    });

    await run("t05-multi-hunk-patch", "medium", async () => {
      const res = await engine.patchLines({
        cwd: dir,
        path: "src/calc.ts",
        edits: [
          { start: formatAnchor(6, "  return a * b + 0;"), content: "  return a * b;" },
          {
            start: formatAnchor(12, "    return this.base - value;"),
            content: "    return this.base + value;",
          },
        ],
      });
      if (!res.ok) throw new Error(`Multi-hunk failed: ${res.reason}`);
      const text = await readFile(path.join(dir, "src/calc.ts"), "utf8");
      if (!text.includes("return a * b;") || !text.includes("return this.base + value;")) {
        throw new Error("Multi-hunk content mismatch");
      }
      return "2 hunks applied atomically";
    });

    await run("t06-stale-anchor-guard", "medium", async () => {
      const res = await engine.patchLines({
        cwd: dir,
        path: "src/calc.ts",
        edits: [{ start: "2#00", content: "  return 999;" }],
      });
      if (res.ok || !res.stale) {
        throw new Error(`Expected stale rejection, got ${JSON.stringify(res)}`);
      }
      const text = await readFile(path.join(dir, "src/calc.ts"), "utf8");
      if (text.includes("999")) throw new Error("File mutated despite stale anchor");
      return "rejected cleanly with fresh window";
    });

    await run("t07-symbol-patch", "medium", async () => {
      const sym = await engine.read({
        cwd: dir,
        path: "src/calc.ts",
        mode: "symbol",
        symbol: "add",
      });
      if (!sym.matchedSymbol || !sym.lines?.length) throw new Error("Symbol add not found");
      const firstAnchor = sym.lines[0]!.split("|", 1)[0]!;
      const lastAnchor = sym.lines.at(-1)!.split("|", 1)[0]!;
      const res = await engine.patchLines({
        cwd: dir,
        path: "src/calc.ts",
        etag: sym.etag,
        edits: [
          {
            start: firstAnchor,
            end: lastAnchor,
            content:
              "export function add(a: number, b: number): number {\n  return Number(a) + Number(b);\n}",
          },
        ],
      });
      if (!res.ok) throw new Error(`symbol patch failed: ${res.reason}`);
      const text = await readFile(path.join(dir, "src/calc.ts"), "utf8");
      if (!text.includes("return Number(a) + Number(b);")) throw new Error("Symbol not updated");
      return `replaced=${sym.matchedSymbol.startLine}-${sym.matchedSymbol.endLine}`;
    });

    await run("t08-jsonc-comment-patch", "medium", async () => {
      const res = await engine.patchStructured({
        cwd: dir,
        path: "tsconfig.json",
        ops: [{ op: "set", pointer: "/compilerOptions/strict", value: true }],
      });
      if (!res.ok) throw new Error("JSONC patch failed");
      const text = await readFile(path.join(dir, "tsconfig.json"), "utf8");
      if (!text.includes("// keep this comment") || !text.includes('"strict": true')) {
        throw new Error("JSONC comment lost or value missing");
      }
      return "comment preserved";
    });

    await run("t09-toml-comment-patch", "medium", async () => {
      const res = await engine.patchStructured({
        cwd: dir,
        path: "Cargo.toml",
        ops: [{ op: "set", pointer: "/package/version", value: "0.2.0" }],
      });
      if (!res.ok) throw new Error("TOML patch failed");
      const text = await readFile(path.join(dir, "Cargo.toml"), "utf8");
      if (!text.includes("# crate version comment") || !text.includes('version = "0.2.0"')) {
        throw new Error("TOML comment lost or value missing");
      }
      return "comment preserved";
    });

    await run("t10-replace-in-files", "complex", async () => {
      const dry = await engine.replaceInFiles({
        cwd: dir,
        pattern: "OLD_TOKEN_NAME",
        replacement: "NEW_TOKEN_NAME",
        glob: "src/**/*.ts",
        maxFiles: 5,
        dryRun: true,
      });
      if (dry.totalMatches !== 4) {
        throw new Error(`Expected 4 matches, got ${dry.totalMatches}`);
      }
      const applied = await engine.replaceInFiles({
        cwd: dir,
        pattern: "OLD_TOKEN_NAME",
        replacement: "NEW_TOKEN_NAME",
        glob: "src/**/*.ts",
        maxFiles: 5,
        expectedMatches: 4,
        dryRun: false,
      });
      if (!applied.ok || applied.dryRun) throw new Error("Expected ok:true, dryRun:false");
      const consumer = await readFile(path.join(dir, "src/consumer.ts"), "utf8");
      if (consumer.includes("OLD_TOKEN_NAME") || !consumer.includes("NEW_TOKEN_NAME")) {
        throw new Error("Replace missed consumer.ts");
      }
      return "4 matches replaced across 2 files";
    });

    await run("t11-parallel-read-then-write", "complex", async () => {
      const [r1, r2] = await Promise.all([
        engine.read({ cwd: dir, path: "src/service.ts", mode: "lines" }),
        engine.read({ cwd: dir, path: "src/consumer.ts", mode: "lines" }),
      ]);
      if (!r1.lines?.length || !r2.lines?.length) throw new Error("Parallel reads failed");
      const patched = await engine.patchLines({
        cwd: dir,
        path: "src/service.ts",
        etag: r1.etag,
        edits: [
          {
            start: formatAnchor(1, "export const NEW_TOKEN_NAME = 'v1';"),
            content: "export const NEW_TOKEN_NAME = 'v2';",
          },
        ],
      });
      if (!patched.ok) throw new Error(`Patch failed: ${patched.reason}`);
      const verify = await engine.read({ cwd: dir, path: "src/service.ts", mode: "lines" });
      if (!(verify.lines ?? []).join("\n").includes("'v2'")) {
        throw new Error("Post-write read did not observe v2");
      }
      return "2 parallel reads + 1 sequential write + 1 verification read";
    });

    await run("t12-filtered-log-check", "complex", async () => {
      const noise = Array.from(
        { length: 150 },
        (_, i) =>
          `\u001b[32m ✓ \u001b[39msrc/suite-${i}.test.ts (10 tests) 12ms\nstdout | db seed ${i}`,
      ).join("\n");
      const filtered = filterCheckLog({
        command: "bun",
        args: ["run", "test"],
        stdout: `${noise}\n FAIL  src/calc.test.ts > add > sums\nAssertionError: expected 3 to be 2\n ❯ src/calc.test.ts:5:12\n Test Files  1 failed | 150 passed (151)\n`,
        stderr: "",
        exitCode: 1,
      });
      if (
        filtered.reductionPct < 85 ||
        filtered.failures[0]?.location !== "src/calc.test.ts:5:12"
      ) {
        throw new Error(`Unexpected filter result: ${JSON.stringify(filtered)}`);
      }
      return `reduction=${filtered.reductionPct}% (${filtered.rawChars} -> ${filtered.filteredChars} chars)`;
    });

    const passed = results.filter((r) => r.passed).length;
    const totalMs = Number(results.reduce((sum, r) => sum + r.durationMs, 0).toFixed(2));
    return { backend: label, passed, total: results.length, totalMs, results };
  } finally {
    await rm(dir, { recursive: true, force: true, maxRetries: 10, retryDelay: 50 });
  }
}

async function main() {
  const args = new Set(process.argv.slice(2));
  const noWrite = args.has("--no-write") || args.has("--check");
  const requireRust = args.has("--require-rust");

  const tsRun = await runSuiteOnEngine("ts-fallback", createTsFastToolsEngine());
  const defaultBin = path.join(
    REPO_ROOT,
    "apps/desktop-rust/target/release/examples",
    process.platform === "win32" ? "fast_tools_bridge.exe" : "fast_tools_bridge",
  );
  let rustRun: Awaited<ReturnType<typeof runSuiteOnEngine>> | null = null;
  try {
    const bridge = await startRustBridge(defaultBin);
    try {
      rustRun = await runSuiteOnEngine("rust-bridge", bridge.engine);
    } finally {
      bridge.stop();
    }
  } catch (err) {
    if (requireRust) {
      throw new Error(
        `Rust fast_tools_bridge required (--require-rust) but unavailable: ${err instanceof Error ? err.message : String(err)}`,
        { cause: err },
      );
    }
    console.warn(`Skipping Rust bridge run (${err instanceof Error ? err.message : String(err)})`);
  }

  const report = {
    generatedAt: new Date().toISOString(),
    platform: process.platform,
    tsFallback: tsRun,
    rustBridge: rustRun,
  };
  if (!noWrite) {
    await mkdir(path.join(REPO_ROOT, "benchmarks/fast-harness/results"), { recursive: true });
    await writeFile(
      path.join(REPO_ROOT, "benchmarks/fast-harness/results/phase3.json"),
      `${JSON.stringify(report, null, 2)}\n`,
      "utf8",
    );
  }
  console.log(JSON.stringify(report, null, 2));
  if (
    tsRun.passed !== tsRun.total ||
    (requireRust && !rustRun) ||
    (rustRun && rustRun.passed !== rustRun.total)
  ) {
    process.exitCode = 1;
  }
}

await main();
