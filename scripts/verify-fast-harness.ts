// FILE: verify-fast-harness.ts
// Purpose: Pre-push CI & Tauri release preflight gate for Saint + Fast Harness.
//          Mirrors `.github/workflows/ci.yml` static/typecheck/unit/browser checks
//          plus `.github/workflows/release-tauri.yml` Rust preflight and live
//          TS<->Rust Fast Tools bit-for-bit parity.
// Usage:
//   bun run verify:fast-harness                  # Standard pre-push Fast Harness + CI gate
//   bun run verify:fast-harness -- --skip-browser # Fast inner-loop without Chromium
//   bun run verify:fast-harness -- --full        # Include web/server/bridge/remote-install builds & windows_process tests
//   bun run verify:fast-harness -- --sidecar     # Also compile the standalone saint-server sidecar binary
//   bun run verify:fast-harness -- --base <ref>  # Explicit git base ref for Ubuntu-LF oxfmt check

import { execFileSync, spawnSync } from "node:child_process";
import fs from "node:fs";
import { mkdir, mkdtemp, readFile, rm, writeFile } from "node:fs/promises";
import os from "node:os";
import path from "node:path";
import { performance } from "node:perf_hooks";

const REPO_ROOT = path.resolve(import.meta.dirname, "..");
const BUN_BIN = process.platform === "win32" ? "bun.exe" : "bun";
const CARGO_BIN = process.platform === "win32" ? "cargo.exe" : "cargo";

const FORMATTABLE_EXT = /\.(?:ts|tsx|js|jsx|mjs|cjs|json|jsonc|css|md|yml|yaml)$/i;
const FMT_IGNORE_PREFIXES = [
  ".plans/",
  ".serena/",
  "dist/",
  "dist-electron/",
  "dist-bridge/",
  "apps/desktop-rust/gen/",
  "apps/desktop-rust/target/",
  "apps/desktop-rust/dist-bridge/",
  "apps/desktop-rust/binaries/",
  "apps/desktop-rust/resources/",
  "apps/server/remote-deps/",
  "node_modules/",
];
const FMT_IGNORE_EXACT = new Set(["bun.lock", "apps/web/public/mockServiceWorker.js"]);

interface CliOptions {
  baseRef: string | null;
  skipBrowser: boolean;
  full: boolean;
  sidecar: boolean;
  keepGoing: boolean;
  allFmt: boolean;
}

interface StepResult {
  name: string;
  passed: boolean;
  durationSec: number;
  detail?: string;
}

function parseArgs(argv: readonly string[]): CliOptions {
  let baseRef: string | null = null;
  let skipBrowser = false;
  let full = false;
  let sidecar = false;
  let keepGoing = false;
  let allFmt = false;

  for (let i = 0; i < argv.length; i += 1) {
    const arg = argv[i];
    if (arg === "--skip-browser") skipBrowser = true;
    else if (arg === "--full") full = true;
    else if (arg === "--sidecar") sidecar = true;
    else if (arg === "--keep-going") keepGoing = true;
    else if (arg === "--all-fmt") allFmt = true;
    else if (arg === "--base" && i + 1 < argv.length) {
      baseRef = argv[i + 1] ?? null;
      i += 1;
    } else if (arg?.startsWith("--base=")) {
      baseRef = arg.slice("--base=".length);
    } else if (arg === "-h" || arg === "--help") {
      console.log(
        [
          "Usage: bun run verify:fast-harness -- [options]",
          "",
          "Options:",
          "  --skip-browser   Skip Playwright/Chromium effort browser tests",
          "  --full           Also run web/server/bridge/remote-install builds + node-pty + windows_process tests",
          "  --sidecar        Also compile the standalone saint-server sidecar binary",
          "  --all-fmt        Run full-repo `bun run fmt:check` (Linux/macOS or LF checkout)",
          "  --base <ref>     Git base ref for Ubuntu-LF oxfmt check (default: @{u}, origin/main, or HEAD~1)",
          "  --keep-going     Continue running remaining checks after a failure",
        ].join("\n"),
      );
      process.exit(0);
    }
  }

  return { baseRef, skipBrowser, full, sidecar, keepGoing, allFmt };
}

function tryGit(args: readonly string[]): string | null {
  try {
    return execFileSync("git", [...args], {
      cwd: REPO_ROOT,
      encoding: "utf8",
      stdio: ["ignore", "pipe", "ignore"],
    }).trim();
  } catch {
    return null;
  }
}

function resolveBaseRef(explicitBase: string | null): string | null {
  if (explicitBase) {
    return tryGit(["rev-parse", "--verify", explicitBase]) ? explicitBase : null;
  }
  for (const candidate of ["@{u}", "origin/main"]) {
    const mergeBase = tryGit(["merge-base", "HEAD", candidate]);
    if (mergeBase) return mergeBase;
  }
  const headParent = tryGit(["rev-parse", "--verify", "HEAD~1"]);
  return headParent ? "HEAD~1" : null;
}

function isFormattableRepoFile(relPath: string): boolean {
  const normalized = relPath.replaceAll("\\", "/");
  if (!FORMATTABLE_EXT.test(normalized)) return false;
  if (FMT_IGNORE_EXACT.has(normalized)) return false;
  if (normalized.endsWith("routeTree.gen.ts") || normalized.endsWith(".tsbuildinfo")) return false;
  if (FMT_IGNORE_PREFIXES.some((prefix) => normalized.startsWith(prefix))) return false;
  if (normalized.includes("/dist/") || normalized.includes("/node_modules/")) return false;
  return fs.existsSync(path.join(REPO_ROOT, normalized));
}

function collectChangedFormattableFiles(explicitBase: string | null): {
  baseRef: string | null;
  files: string[];
} {
  const baseRef = resolveBaseRef(explicitBase);
  const paths = new Set<string>();

  const addLines = (raw: string | null) => {
    if (!raw) return;
    for (const line of raw.split(/\r?\n/)) {
      const trimmed = line.trim();
      if (trimmed) paths.add(trimmed.replaceAll("\\", "/"));
    }
  };

  if (baseRef) {
    addLines(tryGit(["diff", "--name-only", "--diff-filter=ACMR", `${baseRef}..HEAD`]));
  }
  addLines(tryGit(["diff", "--name-only", "--diff-filter=ACMR", "HEAD"]));
  addLines(tryGit(["diff", "--cached", "--name-only", "--diff-filter=ACMR"]));
  addLines(tryGit(["ls-files", "--others", "--exclude-standard"]));

  return {
    baseRef,
    files: [...paths].filter(isFormattableRepoFile).toSorted(),
  };
}

function runCommand(command: string, args: readonly string[], cwd: string = REPO_ROOT): void {
  const result = spawnSync(command, [...args], {
    cwd,
    stdio: "inherit",
    windowsHide: true,
  });
  if (result.error) {
    throw result.error;
  }
  if (result.status !== 0) {
    throw new Error(
      `Command exited with code ${result.status ?? "null"}: ${command} ${args.join(" ")}`,
    );
  }
}

async function runUbuntuLfFormatCheck(options: CliOptions): Promise<string> {
  if (options.allFmt) {
    runCommand(BUN_BIN, ["run", "fmt:check"]);
    return "full repo";
  }

  const { baseRef, files } = collectChangedFormattableFiles(options.baseRef);
  if (files.length === 0) {
    if (process.platform !== "win32") {
      runCommand(BUN_BIN, ["run", "fmt:check"]);
      return "full repo (0 local delta)";
    }
    return "0 changed formattable files";
  }

  const tmpDir = await mkdtemp(path.join(os.tmpdir(), "saint-verify-fmt-"));
  try {
    const oxfmtCfg = (await readFile(path.join(REPO_ROOT, ".oxfmtrc.json"), "utf8")).replaceAll(
      "\r\n",
      "\n",
    );
    await writeFile(path.join(tmpDir, ".oxfmtrc.json"), oxfmtCfg, "utf8");

    for (const rel of files) {
      const src = path.join(REPO_ROOT, rel);
      const dst = path.join(tmpDir, rel);
      await mkdir(path.dirname(dst), { recursive: true });
      const raw = await readFile(src, "utf8");
      await writeFile(dst, raw.replaceAll("\r\n", "\n"), "utf8");
    }

    const oxfmtBin = path.join(REPO_ROOT, "node_modules", "oxfmt", "bin", "oxfmt");
    runCommand(process.execPath, [oxfmtBin, "--check", "."], tmpDir);
    return `${files.length} changed files vs ${baseRef ?? "working-tree"} (Ubuntu LF parity)`;
  } finally {
    await rm(tmpDir, { recursive: true, force: true });
  }
}

function verifyPreloadBridgeArtifact(): string {
  const bundlePath = path.join(REPO_ROOT, "apps/desktop-rust/dist-bridge/preloadBridge.iife.js");
  if (!fs.existsSync(bundlePath)) {
    throw new Error(`Missing preload bridge bundle: ${bundlePath}`);
  }
  const content = fs.readFileSync(bundlePath, "utf8");
  if (!content.includes("desktopBridge")) {
    throw new Error(`Preload bridge bundle does not reference desktopBridge: ${bundlePath}`);
  }
  return "preloadBridge.iife.js verified";
}

function resolveBrowserHostBridgeBinary(): string {
  const ext = process.platform === "win32" ? ".exe" : "";
  return path.join(
    REPO_ROOT,
    `apps/desktop-rust/target/release/examples/browser_host_bridge${ext}`,
  );
}

function resolveFastToolsBridgeBinary(): string {
  const ext = process.platform === "win32" ? ".exe" : "";
  return path.join(REPO_ROOT, `apps/desktop-rust/target/release/examples/fast_tools_bridge${ext}`);
}

async function main() {
  const options = parseArgs(process.argv.slice(2));
  const results: StepResult[] = [];
  let failed = false;

  const runStep = async (name: string, fn: () => Promise<string | void> | string | void) => {
    if (failed && !options.keepGoing) return;
    console.log(`\n=== [verify:fast-harness] ${name} ===`);
    const started = performance.now();
    try {
      const detail = await fn();
      const durationSec = Number(((performance.now() - started) / 1000).toFixed(2));
      results.push({ name, passed: true, durationSec, ...(detail ? { detail } : {}) });
    } catch (err) {
      const durationSec = Number(((performance.now() - started) / 1000).toFixed(2));
      const detail = err instanceof Error ? err.message : String(err);
      results.push({ name, passed: false, durationSec, detail });
      failed = true;
      console.error(`FAILED: ${name}: ${detail}`);
    }
  };

  // 1. Static CI parity (`static-fast` + `migration_lineage` + `static-typecheck`)
  await runStep("Format check (Ubuntu LF parity)", () => runUbuntuLfFormatCheck(options));
  await runStep("Brand identity check", () => runCommand(BUN_BIN, ["run", "brand:check"]));
  await runStep("Windows runtime boundary check", () =>
    runCommand(BUN_BIN, ["run", "windows-runtime:check"]),
  );
  await runStep("Migration lineage check", () => runCommand(BUN_BIN, ["run", "migrations:check"]));
  await runStep("Lint & server-sync-fs check", () => runCommand(BUN_BIN, ["run", "lint"]));
  await runStep("Workspace typecheck", () => runCommand(BUN_BIN, ["run", "typecheck"]));

  // 2. Rust Fast Tools & Tauri release preflight (`release-tauri.yml` preflight)
  await runStep("Cargo.lock sync check", () => {
    const res = spawnSync(CARGO_BIN, ["metadata", "--locked", "--format-version", "1"], {
      cwd: path.join(REPO_ROOT, "apps/desktop-rust"),
      stdio: ["ignore", "ignore", "inherit"],
      windowsHide: true,
    });
    if (res.error) throw res.error;
    if (res.status !== 0) {
      throw new Error(`cargo metadata --locked failed with code ${res.status ?? "null"}`);
    }
    return "Cargo.lock locked";
  });
  await runStep("Desktop preloadBridge & Cua Vitest", () =>
    runCommand(BUN_BIN, ["run", "--cwd", "apps/desktop-rust", "test"]),
  );
  await runStep("Rust check (--all-targets + preload bridge)", () =>
    runCommand(BUN_BIN, ["run", "--cwd", "apps/desktop-rust", "check:rust"]),
  );
  await runStep("Rust unit tests (fast_tools + fast_tools_host + desktop core)", () =>
    runCommand(BUN_BIN, ["run", "--cwd", "apps/desktop-rust", "test:rust"]),
  );
  await runStep("Build live Rust fast_tools_bridge & browser_host_bridge examples", () => {
    runCommand(
      CARGO_BIN,
      ["build", "--release", "--example", "fast_tools_bridge", "--example", "browser_host_bridge"],
      path.join(REPO_ROOT, "apps/desktop-rust"),
    );
    const fastBinPath = resolveFastToolsBridgeBinary();
    const browserBinPath = resolveBrowserHostBridgeBinary();
    if (!fs.existsSync(fastBinPath)) {
      throw new Error(`Expected Rust fast_tools_bridge binary at ${fastBinPath}`);
    }
    if (!fs.existsSync(browserBinPath)) {
      throw new Error(`Expected Rust browser_host_bridge binary at ${browserBinPath}`);
    }
    return `${path.relative(REPO_ROOT, fastBinPath)}, ${path.relative(REPO_ROOT, browserBinPath)}`;
  });

  // 3. Fast Harness TS + live TS<->Rust bit-for-bit parity suites
  await runStep("Contracts & Shared Fast Harness tests", () => {
    runCommand(BUN_BIN, [
      "run",
      "--cwd",
      "packages/contracts",
      "test",
      "src/fastTools.test.ts",
      "src/provider.test.ts",
      "src/agentGateway.test.ts",
    ]);
    runCommand(BUN_BIN, ["run", "--cwd", "packages/shared", "test", "src/model.test.ts"]);
  });

  await runStep("Server Fast Harness + live TS<->Rust parity tests", () => {
    const binPath = resolveFastToolsBridgeBinary();
    if (!fs.existsSync(binPath)) {
      throw new Error(`Live Rust bridge missing at ${binPath}; parity test would silently skip.`);
    }
    runCommand(BUN_BIN, [
      "run",
      "--cwd",
      "apps/server",
      "test",
      "src/fastTools/fastTools.test.ts",
      "src/fastTools/logFilter.test.ts",
      "src/agentGateway/fastFileTools.test.ts",
      "src/agentGateway/browserTools.test.ts",
      "src/browserAutomation/browserHostRpcClient.test.ts",
      "src/agentGateway/Layers/AgentGateway.test.ts",
      "src/agentGateway/harnessPolicy.test.ts",
      "src/agentGateway/editorTools.test.ts",
      "src/agentGateway/mcpTransport.test.ts",
      "src/agentGateway/contextPressure.test.ts",
      "src/agentGateway/sessionLease.test.ts",
      "src/orchestration/effortRouter.test.ts",
      "src/provider/saintToolDispatchProjection.test.ts",
      "src/provider/Layers/ClaudeAdapter.test.ts",
      "src/provider/Layers/CodexAdapter.test.ts",
      "src/provider/Layers/AntigravityAdapter.test.ts",
      "src/provider/Layers/AntigravityAcpAdapter.test.ts",
      "src/provider/Layers/OpenCodeAdapter.test.ts",
      "src/codexAppServerManager.test.ts",
    ]);
  });

  await runStep("Web composer Auto-effort & model registry unit tests", () =>
    runCommand(BUN_BIN, [
      "run",
      "--cwd",
      "apps/web",
      "test",
      "src/components/chat/composerTraits.test.ts",
      "src/components/chat/composerProviderRegistry.test.tsx",
      "src/composerDraftStore.models.test.ts",
    ]),
  );

  await runStep("12-task Fast Harness benchmark parity (TS + live Rust)", () =>
    runCommand(BUN_BIN, [
      "run",
      "benchmarks/fast-harness/run-tasks.ts",
      "--no-write",
      "--require-rust",
    ]),
  );

  // 4. Browser effort & composer CI lanes (`ci.yml` browser job)
  if (!options.skipBrowser) {
    await runStep("Browser CI (components: TraitsPicker + ComposerModelPicker)", () =>
      runCommand(BUN_BIN, [
        "run",
        "--cwd",
        "apps/web",
        "test:browser:ci",
        "--",
        "--project=components",
        "src/components/chat/TraitsPicker.browser.tsx",
        "src/components/chat/ComposerModelPicker.browser.tsx",
      ]),
    );
    await runStep("Browser CI (chat-workflows: Shift+Tab & effort pickers)", () =>
      runCommand(BUN_BIN, [
        "run",
        "--cwd",
        "apps/web",
        "test:browser:ci",
        "--",
        "--project=chat-workflows",
        "-t",
        "Shift\\+Tab|effort|reasoning|Antigravity",
      ]),
    );
  }

  // 5. Full CI build + Windows process regression (`--full`)
  if (options.full) {
    await runStep("Build web client, server, preloadBridge, remote-install", () => {
      runCommand(BUN_BIN, ["run", "--cwd", "apps/web", "build"]);
      runCommand(BUN_BIN, ["run", "--cwd", "apps/server", "build"]);
      runCommand(BUN_BIN, ["run", "--cwd", "apps/desktop-rust", "build:bridge"]);
      runCommand(BUN_BIN, ["run", "--cwd", "apps/desktop-rust", "build:remote-install"]);
      return verifyPreloadBridgeArtifact();
    });

    await runStep("Verify node-pty native dependency", () =>
      runCommand(BUN_BIN, ["scripts/node-pty-smoke.mjs"]),
    );

    if (process.platform === "win32") {
      await runStep("Windows process regression suite (shared + server)", () => {
        runCommand(BUN_BIN, [
          "run",
          "--cwd",
          "packages/shared",
          "test",
          "src/windowsProcess.test.ts",
          "src/platformProcess.test.ts",
          "src/processRuntime.test.ts",
          "src/filesystemPlatform.test.ts",
          "src/platformEnvironment.test.ts",
          "src/migrationRecovery.test.ts",
        ]);
        runCommand(BUN_BIN, [
          "run",
          "--cwd",
          "apps/server",
          "test",
          "src/platform/processTreeController.test.ts",
          "src/platform/effectProcessSignals.test.ts",
          "src/provider/supervisedProcessTeardown.test.ts",
          "src/provider/providerStartupLifecycle.test.ts",
          "src/processRunner.test.ts",
          "src/orchestration/projectImportPaths.test.ts",
          "src/orchestration/projectImportCatalog.test.ts",
          "src/windowsProcessEffect.test.ts",
          "src/persistence/MigrationBackup.test.ts",
          "src/persistence/Migrations/MigrationReplay.test.ts",
        ]);
        runCommand(BUN_BIN, [
          "run",
          "--cwd",
          "apps/server",
          "test",
          "src/providerUsage/providers/droidSecureStorage.test.ts",
          "-t",
          "compiles the Windows bridge",
        ]);
      });
    }
  }

  if (options.sidecar) {
    await runStep("Build standalone saint-server sidecar", () =>
      runCommand(BUN_BIN, ["run", "scripts/build-server-sidecar.ts"]),
    );
  }

  console.log("\n================ verify:fast-harness summary ================");
  for (const r of results) {
    const status = r.passed ? "PASS" : "FAIL";
    const suffix = r.detail ? ` — ${r.detail}` : "";
    console.log(`  [${status}] ${r.name} (${r.durationSec}s)${suffix}`);
  }
  const passedCount = results.filter((r) => r.passed).length;
  console.log(`Result: ${passedCount}/${results.length} passed.`);

  if (failed) {
    process.exitCode = 1;
  }
}

await main();
