// FILE: check-windows-runtime-boundary.ts
// Purpose: Prevents application/provider code from reintroducing Windows process workarounds.

import fs from "node:fs";
import path from "node:path";

import { findVisibleRustLaunches } from "./lib/rust-process-launches.ts";

const repoRoot = path.resolve(import.meta.dirname, "..");
const SCRIPT_EXTENSIONS = [".ts", ".tsx", ".js", ".mjs", ".cjs"] as const;

/**
 * Rust functions that leave the window decision to their caller, or that want a window.
 * Keyed by `file#function`; every entry says who hides the window or why none has to.
 */
const reviewedRustLaunches = new Map<string, string>([
  ["crates/saint-server/src/cyber_security/runner.rs#run_binary", "bounded_command hides it"],
  ["crates/saint-server/src/rpc/features/flow_gate.rs#gate_command", "every caller hides it"],
  ["crates/saint-server/src/cyber_security/sandbox.rs#run_relay", "runs inside a Linux sandbox"],
  ["apps/desktop-rust/src/appsnap.rs#list_windows", "the helper exists on macOS only"],
  ["apps/desktop-rust/src/appsnap.rs#list_microphones", "the helper exists on macOS only"],
  ["apps/desktop-rust/src/cua_host/escape_monitor.rs#start", "the helper exists on macOS only"],
  ["apps/desktop-rust/src/cua_host/linux_apps.rs#start", "compiled on Linux only"],
  ["apps/desktop-rust/src/state.rs#reveal_path_in_file_manager", "explorer.exe is a window"],
]);

/**
 * Boundary code runs the inverse rule: it may decide window visibility itself,
 * but every raw `node:child_process` launch has to declare that decision.
 */
const windowPolicyRoots = ["packages/shared/src"] as const;

/**
 * Direct workspace dependencies that run Windows process commands outside the
 * boundary. `tree-kill@1.2.2` called `exec('taskkill /pid … /T /F')` with no
 * options, so nothing hid the window; tree signalling goes through
 * `processRuntime` instead. Transitive copies (e.g. via build tooling) are
 * invisible to `package.json` and therefore out of scope here.
 */
const unsafeDirectDependencies = new Set(["tree-kill"]);

/** A raw child_process call, as opposed to the `spawnProcess`/`execProcessFile` wrappers. */
const RAW_PROCESS_LAUNCH =
  /(?<![\w.$])(?:exec|execSync|execFile|execFileSync|spawn|spawnSync)\s*\(/;

function walk(relativeRoot: string, extensions: readonly string[]): string[] {
  const absoluteRoot = path.join(repoRoot, relativeRoot);
  if (!fs.existsSync(absoluteRoot)) return [];
  return fs.readdirSync(absoluteRoot, { withFileTypes: true }).flatMap((entry) => {
    const relativePath = path.posix.join(relativeRoot.replaceAll("\\", "/"), entry.name);
    if (entry.isDirectory()) return walk(relativePath, extensions);
    return extensions.includes(path.extname(entry.name)) ? [relativePath] : [];
  });
}

function isTestOrFixture(file: string): boolean {
  return (
    /(?:^|\/)(?:__tests__|fixtures|testing)(?:\/|$)/.test(file) ||
    /\.(?:test|spec)\.[cm]?[jt]sx?$/.test(file)
  );
}

/** Parenthesis balance of one line, used to read a multi-line launch statement. */
function parenDelta(line: string): number {
  let delta = 0;
  for (const char of line) {
    if (char === "(") delta += 1;
    else if (char === ")") delta -= 1;
  }
  return delta;
}

/**
 * The launch statement starting at `start`, extended until its parentheses
 * balance. The options object — where `windowsHide` lives — usually spans
 * several lines, so a single-line test would never see it.
 */
function launchStatement(lines: readonly string[], start: number): string {
  let depth = 0;
  const statement: string[] = [];
  const end = Math.min(lines.length, start + 40);
  for (let index = start; index < end; index += 1) {
    const line = lines.at(index);
    if (line === undefined) break;
    statement.push(line);
    depth += parenDelta(line);
    if (depth <= 0) break;
  }
  return statement.join("\n");
}

/** Workspace `package.json` files, excluding anything below `node_modules`. */
function workspaceManifests(dir: string, depth: number): string[] {
  if (depth > 3) return [];
  let entries: fs.Dirent[];
  try {
    entries = fs.readdirSync(dir, { withFileTypes: true });
  } catch {
    return [];
  }
  return entries.flatMap((entry) => {
    if (entry.isDirectory()) {
      if (entry.name === "node_modules" || entry.name.startsWith(".")) return [];
      return workspaceManifests(path.join(dir, entry.name), depth + 1);
    }
    if (entry.name !== "package.json") return [];
    const relative = path.relative(repoRoot, path.join(dir, entry.name)).replaceAll("\\", "/");
    return [relative];
  });
}

const violations: string[] = [];
const report = (file: string, rule: string) => violations.push(`${file}: ${rule}`);

const rustRoots = [
  ...fs.readdirSync(path.join(repoRoot, "crates")).map((crate) => `crates/${crate}/src`),
  "apps/desktop-rust/src",
];
const rustFiles = rustRoots
  .flatMap((root) => walk(root, [".rs"]))
  .filter((file) => !/(?:^|[/_])tests?(?:\.rs|\/)/.test(file))
  .toSorted();
if (rustFiles.length === 0) report("crates", "no Rust source was found to check");

const unusedReviews = new Set(reviewedRustLaunches.keys());
for (const file of rustFiles) {
  const source = fs.readFileSync(path.join(repoRoot, file), "utf8");
  for (const { line, functionName } of findVisibleRustLaunches(source)) {
    const key = `${file}#${functionName}`;
    unusedReviews.delete(key);
    if (reviewedRustLaunches.has(key)) continue;
    report(file, `line ${line} (${functionName}) launches a process without CREATE_NO_WINDOW`);
  }
}
for (const key of unusedReviews) report(key, "reviewed launch no longer exists; remove the entry");

const windowPolicyFiles = [...windowPolicyRoots.flatMap((root) => walk(root, SCRIPT_EXTENSIONS))]
  .filter((file) => !isTestOrFixture(file))
  .toSorted();

for (const file of windowPolicyFiles) {
  const lines = fs.readFileSync(path.join(repoRoot, file), "utf8").split(/\r?\n/);
  lines.forEach((line, index) => {
    if (!RAW_PROCESS_LAUNCH.test(line)) return;
    if (/\bwindowsHide\b/.test(launchStatement(lines, index))) return;
    report(file, `line ${index + 1} launches a process without windowsHide`);
  });
}

// Patched dependencies are how third-party process code reaches the runtime.
// Only lines that survive into the installed package count; `-` lines are gone.
const patchDir = path.join(repoRoot, "patches");
const patchNames = fs.existsSync(patchDir)
  ? fs
      .readdirSync(patchDir)
      .filter((entry) => entry.endsWith(".patch"))
      .toSorted()
  : [];
for (const patchName of patchNames) {
  const lines = fs.readFileSync(path.join(patchDir, patchName), "utf8").split(/\r?\n/);
  lines.forEach((line, index) => {
    if (line.startsWith("-")) return;
    const content = line.slice(1).trimStart();
    if (content.startsWith("//") || content.startsWith("*") || content.startsWith("/*")) return;
    if (!/\btaskkill\b/i.test(content)) return;
    if (/\bwindowsHide\b/.test(content)) return;
    report(`patches/${patchName}`, `line ${index + 1} launches taskkill without windowsHide`);
  });
}

const manifests = workspaceManifests(repoRoot, 0);
for (const manifest of manifests) {
  const pkg = JSON.parse(fs.readFileSync(path.join(repoRoot, manifest), "utf8")) as {
    dependencies?: Record<string, string>;
    devDependencies?: Record<string, string>;
    optionalDependencies?: Record<string, string>;
    peerDependencies?: Record<string, string>;
  };
  const sections = [
    "dependencies",
    "devDependencies",
    "optionalDependencies",
    "peerDependencies",
  ] as const;
  for (const section of sections) {
    for (const dependency of Object.keys(pkg[section] ?? {})) {
      if (unsafeDirectDependencies.has(dependency)) {
        report(manifest, `${dependency} runs Windows process commands outside processRuntime`);
      }
    }
  }
}

if (violations.length > 0) {
  console.error("Windows runtime boundary violations:");
  for (const violation of violations) console.error(`- ${violation}`);
  process.exitCode = 1;
} else {
  console.log(
    `Windows runtime boundary verified across ${rustFiles.length} Rust source files, ` +
      `${windowPolicyFiles.length} boundary files, ${patchNames.length} dependency patches, ` +
      `and ${manifests.length} workspace manifests.`,
  );
}
