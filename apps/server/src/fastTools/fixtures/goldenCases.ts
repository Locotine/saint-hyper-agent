// FILE: goldenCases.ts
// Purpose: Shared golden test suite executed identically against BOTH
//          `TsFastToolsEngine` and `RustBridgeFastToolsEngine` to guarantee
//          bit-for-bit anchor/ETag/outline/search/patch/structured parity.
// Layer: Fast Tools test fixtures

import { mkdir, mkdtemp, readFile, rm, symlink, writeFile } from "node:fs/promises";
import os from "node:os";
import path from "node:path";
import { expect } from "vitest";

import type { FastToolsEngine } from "../engine.ts";
import { computeFileEtag, computeLineHash, formatAnchor } from "../hashline.ts";
import { FastToolsError } from "../paths.ts";

export interface GoldenParitySnapshot {
  readonly readLines: unknown;
  readonly readUnchanged: unknown;
  readonly outlineTs: unknown;
  readonly outlineRs: unknown;
  readonly outlinePy: unknown;
  readonly readSymbol: unknown;
  readonly searchLiteral: unknown;
  readonly searchRegexContext: unknown;
  readonly patchApplied: unknown;
  readonly patchUpdatedFile: string;
  readonly patchStale: unknown;
  readonly replaceDryRun: unknown;
  readonly replaceMaxFilesRejected: unknown;
  readonly replaceExpectedMismatch: unknown;
  readonly replaceApplied: unknown;
  readonly replaceFilesAfter: Record<string, string>;
  readonly structuredJsonc: unknown;
  readonly structuredJsoncAfter: string;
  readonly structuredToml: unknown;
  readonly structuredTomlAfter: string;
  readonly syntaxErrorResult: unknown;
  readonly repoMapResult: unknown;
  readonly searchLongLine: unknown;
  readonly writeFileCreated: unknown;
  readonly writeFileConflict: unknown;
  readonly writeFileUpdated: unknown;
  readonly writeFileAfter: string;
}

/**
 * Populate a deterministic fixture workspace containing TS, Rust, Python,
 * JSONC (with comments + trailing commas), TOML (with comments), CRLF+BOM,
 * .gitignore, binary file, and an external sibling directory for symlink escape checks.
 */
async function createGoldenWorkspace(): Promise<{
  readonly root: string;
  readonly workspace: string;
  readonly outside: string;
}> {
  const root = await mkdtemp(path.join(os.tmpdir(), "saint-fast-golden-"));
  const workspace = path.join(root, "repo");
  const outside = path.join(root, "outside");
  await mkdir(path.join(workspace, "src"), { recursive: true });
  await mkdir(path.join(workspace, "ignored_dir"), { recursive: true });
  await mkdir(path.join(workspace, ".git"), { recursive: true });
  await mkdir(outside, { recursive: true });

  await writeFile(path.join(outside, "secret.txt"), "TOP_SECRET\n", "utf8");
  await writeFile(
    path.join(workspace, ".git", "config"),
    "[core]\n\trepositoryformatversion = 0\n",
  );
  await writeFile(path.join(workspace, ".gitignore"), "ignored_dir/\n*.log\n", "utf8");
  await writeFile(path.join(workspace, "ignored_dir", "skip.ts"), "export const NEEDLE = 1;\n");
  await writeFile(path.join(workspace, "debug.log"), "NEEDLE in log\n");
  await writeFile(path.join(workspace, "src", "binary.bin"), Buffer.from([0x41, 0x00, 0x42, 0x43]));

  // Symlink / junction escaping workspace root
  await symlink(
    outside,
    path.join(workspace, "escape-dir"),
    process.platform === "win32" ? "junction" : "dir",
  );

  // TypeScript file with BOM + CRLF
  await writeFile(
    path.join(workspace, "src", "math.ts"),
    [
      '\uFEFFimport { helper } from "./helper";',
      "",
      "export interface CalcOptions {",
      "  readonly precision: number;",
      "}",
      "",
      "export class Calculator {",
      "  add(a: number, b: number): number {",
      "    // NEEDLE_ADD",
      "    return helper(a + b);",
      "  }",
      "}",
      "",
      "export function multiply(a: number, b: number): number {",
      "  return a * b;",
      "}",
      "",
    ].join("\r\n"),
    "utf8",
  );

  await writeFile(
    path.join(workspace, "src", "helper.ts"),
    [
      "export const TOKEN_OLD = 'legacy';",
      "export function helper(n: number): number {",
      "  // NEEDLE_HELPER",
      "  return n;",
      "}",
      "",
    ].join("\n"),
    "utf8",
  );

  await writeFile(
    path.join(workspace, "src", "consumer.ts"),
    [
      'import { TOKEN_OLD } from "./helper";',
      "export const label = TOKEN_OLD + ':' + TOKEN_OLD;",
      `export const longMinified = "${"a".repeat(200)}CLIP_MARKER_CENTER${"b".repeat(200)}";`,
      "",
    ].join("\n"),
    "utf8",
  );

  await writeFile(
    path.join(workspace, "src", "lib.rs"),
    [
      "use std::path::Path;",
      "",
      "pub struct Config {",
      "    pub port: u16,",
      "}",
      "",
      "pub fn load_config(_p: &Path) -> Config {",
      "    Config { port: 8080 }",
      "}",
      "",
    ].join("\n"),
    "utf8",
  );

  await writeFile(
    path.join(workspace, "src", "script.py"),
    [
      "import os",
      "",
      "class Runner:",
      "    def run(self):",
      "        return os.getcwd()",
      "",
      "def main():",
      "    return Runner().run()",
      "",
    ].join("\n"),
    "utf8",
  );

  await writeFile(
    path.join(workspace, "tsconfig.json"),
    [
      "{",
      "  // preserve this comment",
      '  "compilerOptions": {',
      '    "strict": false,',
      '    "target": "ES2022",',
      "  },",
      '  "include": ["src"],',
      "}",
      "",
    ].join("\n"),
    "utf8",
  );

  await writeFile(
    path.join(workspace, "Cargo.toml"),
    [
      "# top comment",
      "[package]",
      'name = "golden"',
      'version = "0.1.0" # keep inline',
      "",
      "[dependencies]",
      'serde = "1.0"',
      "",
    ].join("\n"),
    "utf8",
  );

  await writeFile(
    path.join(workspace, "src", "broken.ts"),
    "export function broken( { return ; }\n",
    "utf8",
  );

  return { root, workspace, outside };
}

/**
 * Execute the complete golden contract suite against an engine instance and
 * return a normalized snapshot that can be compared directly across engines.
 */
export async function runGoldenSuite(engine: FastToolsEngine): Promise<GoldenParitySnapshot> {
  const { root, workspace } = await createGoldenWorkspace();
  try {
    // 1. Security checks: path traversal, .git, symlink escape, binary file
    for (const badPath of ["../outside/secret.txt", ".git/config", "escape-dir/secret.txt"]) {
      await expect(
        engine.read({ cwd: workspace, path: badPath, mode: "lines" }),
      ).rejects.toMatchObject({ code: "escapes_workspace" });
    }
    await expect(
      engine.read({ cwd: workspace, path: "src/binary.bin", mode: "lines" }),
    ).rejects.toMatchObject({ code: "binary_file" });

    // 2. Read lines + ETag + ifNoneMatch
    const readLines = await engine.read({
      cwd: workspace,
      path: "src/math.ts",
      mode: "lines",
      start: 1,
      end: 10,
    });
    expect(readLines.unchanged).toBe(false);
    if (readLines.unchanged || readLines.mode !== "lines") {
      throw new Error("Expected lines response");
    }
    const rawMathBytes = await readFile(path.join(workspace, "src", "math.ts"));
    expect(readLines.etag).toBe(computeFileEtag(rawMathBytes));
    expect(readLines.lines).toHaveLength(10);
    expect(readLines.lines[0]).toBe(
      `1#${computeLineHash('import { helper } from "./helper";')}|import { helper } from "./helper";`,
    );
    expect(readLines.truncated).toBe(true);

    const readUnchanged = await engine.read({
      cwd: workspace,
      path: "src/math.ts",
      mode: "lines",
      ifNoneMatch: readLines.etag,
    });
    expect(readUnchanged).toEqual({
      unchanged: true,
      path: "src/math.ts",
      etag: readLines.etag,
      totalLines: 16,
    });

    // 3. Outlines (TS, Rust, Python) & symbol read
    const outlineTs = await engine.read({ cwd: workspace, path: "src/math.ts", mode: "outline" });
    expect(outlineTs.unchanged).toBe(false);
    if (outlineTs.unchanged || outlineTs.mode !== "outline") throw new Error("Expected TS outline");
    expect(outlineTs.imports).toEqual(['import { helper } from "./helper";']);
    expect(outlineTs.symbols.map((s) => `${s.kind}:${s.name}`)).toEqual([
      "interface:CalcOptions",
      "class:Calculator",
      "method:Calculator.add",
      "function:multiply",
    ]);

    const outlineRs = await engine.read({ cwd: workspace, path: "src/lib.rs", mode: "outline" });
    if (outlineRs.unchanged || outlineRs.mode !== "outline")
      throw new Error("Expected Rust outline");
    expect(outlineRs.imports).toEqual(["use std::path::Path;"]);
    expect(outlineRs.symbols.map((s) => `${s.kind}:${s.name}`)).toEqual([
      "struct:Config",
      "function:load_config",
    ]);

    const outlinePy = await engine.read({ cwd: workspace, path: "src/script.py", mode: "outline" });
    if (outlinePy.unchanged || outlinePy.mode !== "outline")
      throw new Error("Expected Python outline");
    expect(outlinePy.imports).toEqual(["import os"]);
    expect(outlinePy.symbols.map((s) => `${s.kind}:${s.name}`)).toEqual([
      "class:Runner",
      "method:run",
      "function:main",
    ]);

    const readSymbol = await engine.read({
      cwd: workspace,
      path: "src/math.ts",
      mode: "symbol",
      symbol: "add",
    });
    if (readSymbol.unchanged || readSymbol.mode !== "symbol")
      throw new Error("Expected symbol read");
    expect(readSymbol.matchedSymbol?.name).toBe("Calculator.add");
    expect(readSymbol.startLine).toBe(8);
    expect(readSymbol.endLine).toBe(11);

    await expect(
      engine.read({ cwd: workspace, path: "src/math.ts", mode: "symbol", symbol: "doesNotExist" }),
    ).rejects.toMatchObject({ code: "symbol_not_found" });

    // 4. Search (respects .gitignore, skips binary & external symlinks)
    const searchLiteral = await engine.search({
      cwd: workspace,
      query: "NEEDLE",
    });
    expect(searchLiteral.matches.map((m) => `${m.path}:${m.line}`)).toEqual([
      "src/helper.ts:3",
      "src/math.ts:9",
    ]);
    expect(searchLiteral.totalMatches).toBe(2);
    expect(searchLiteral.truncated).toBe(false);

    const searchRegexContext = await engine.search({
      cwd: workspace,
      query: "needle_(add|helper)",
      regex: true,
      caseSensitive: false,
      glob: "src/**/*.ts",
      context: 1,
      limit: 1,
    });
    expect(searchRegexContext.matches).toHaveLength(1);
    expect(searchRegexContext.totalMatches).toBe(2);
    expect(searchRegexContext.truncated).toBe(true);
    expect(searchRegexContext.matches[0]?.before?.length).toBe(1);
    expect(searchRegexContext.matches[0]?.after?.length).toBe(1);

    // 5. Patch lines (multi-hunk + prepend 0#00 + BOM/CRLF preservation + syntax check)
    const anchorLine10 = formatAnchor(10, "    return helper(a + b);");
    const anchorLine15 = formatAnchor(15, "  return a * b;");
    const patchApplied = await engine.patchLines({
      cwd: workspace,
      path: "src/math.ts",
      etag: readLines.etag,
      edits: [
        { after: "0#00", content: "// generated header" },
        { start: anchorLine10, content: "    return helper(a + b + 1);" },
        { start: anchorLine15, content: "  return a * b * 2;" },
      ],
    });
    expect(patchApplied.ok).toBe(true);
    if (!patchApplied.ok) throw new Error("Expected patchApplied ok");
    expect(patchApplied.hunksApplied).toBe(3);
    expect(patchApplied.syntax.checked).toBe(true);
    expect(patchApplied.syntax.ok).toBe(true);

    const patchUpdatedFile = await readFile(path.join(workspace, "src", "math.ts"), "utf8");
    expect(patchUpdatedFile.startsWith("\uFEFF// generated header\r\n")).toBe(true);
    expect(patchUpdatedFile).toContain("return helper(a + b + 1);\r\n");
    expect(patchUpdatedFile).toContain("return a * b * 2;\r\n");

    // Stale anchor returns fresh ±5-line window and does NOT write
    const patchStale = await engine.patchLines({
      cwd: workspace,
      path: "src/math.ts",
      edits: [{ start: anchorLine10, content: "should not write" }],
    });
    expect(patchStale.ok).toBe(false);
    if (patchStale.ok) throw new Error("Expected stale response");
    expect(patchStale.stale).toBe(true);
    expect(patchStale.currentEtag).toBe(patchApplied.newEtag);
    expect(patchStale.windows).toHaveLength(1);
    expect(patchStale.windows[0]!.lines.length).toBeGreaterThan(0);

    // 6. Replace in files (dryRun default, maxFiles guard, expectedMatches guard, apply)
    const replaceDryRun = await engine.replaceInFiles({
      cwd: workspace,
      pattern: "TOKEN_OLD",
      replacement: "TOKEN_NEW",
      glob: "src/**/*.ts",
      maxFiles: 5,
    });
    expect(replaceDryRun.ok).toBe(true);
    expect(replaceDryRun.dryRun).toBe(true);
    expect(replaceDryRun.totalMatches).toBe(4);
    expect(replaceDryRun.filesChanged).toBe(2);
    // Dry run must not modify disk
    expect(await readFile(path.join(workspace, "src", "helper.ts"), "utf8")).toContain("TOKEN_OLD");

    const replaceMaxFilesRejected = await engine.replaceInFiles({
      cwd: workspace,
      pattern: "TOKEN_OLD",
      replacement: "TOKEN_NEW",
      glob: "src/**/*.ts",
      maxFiles: 1,
      dryRun: false,
    });
    expect(replaceMaxFilesRejected.ok).toBe(false);
    if (replaceMaxFilesRejected.ok) throw new Error("Expected max_files_exceeded");
    expect(replaceMaxFilesRejected.reason).toBe("max_files_exceeded");
    expect(await readFile(path.join(workspace, "src", "helper.ts"), "utf8")).toContain("TOKEN_OLD");

    const replaceExpectedMismatch = await engine.replaceInFiles({
      cwd: workspace,
      pattern: "TOKEN_OLD",
      replacement: "TOKEN_NEW",
      glob: "src/**/*.ts",
      maxFiles: 5,
      expectedMatches: 99,
      dryRun: false,
    });
    expect(replaceExpectedMismatch.ok).toBe(false);
    if (replaceExpectedMismatch.ok) throw new Error("Expected expected_matches_mismatch");
    expect(replaceExpectedMismatch.reason).toBe("expected_matches_mismatch");

    const replaceApplied = await engine.replaceInFiles({
      cwd: workspace,
      pattern: "TOKEN_OLD",
      replacement: "TOKEN_NEW",
      glob: "src/**/*.ts",
      maxFiles: 5,
      expectedMatches: 4,
      dryRun: false,
    });
    expect(replaceApplied.ok).toBe(true);
    expect(replaceApplied.dryRun).toBe(false);
    const replaceFilesAfter = {
      "src/helper.ts": await readFile(path.join(workspace, "src", "helper.ts"), "utf8"),
      "src/consumer.ts": await readFile(path.join(workspace, "src", "consumer.ts"), "utf8"),
    };
    expect(replaceFilesAfter["src/helper.ts"]).toContain("TOKEN_NEW");
    expect(replaceFilesAfter["src/consumer.ts"]).not.toContain("TOKEN_OLD");

    // 7. Structured JSONC + TOML (comment & format preserving)
    const structuredJsonc = await engine.patchStructured({
      cwd: workspace,
      path: "tsconfig.json",
      ops: [
        { op: "set", pointer: "/compilerOptions/strict", value: true },
        { op: "set", pointer: "/compilerOptions/noEmit", value: true },
        { op: "set", pointer: "/include/-", value: "tests" },
      ],
    });
    expect(structuredJsonc.ok).toBe(true);
    const structuredJsoncAfter = await readFile(path.join(workspace, "tsconfig.json"), "utf8");
    expect(structuredJsoncAfter).toContain("// preserve this comment");
    expect(structuredJsoncAfter).toContain('"strict": true');
    expect(structuredJsoncAfter).toContain('"noEmit": true');
    expect(structuredJsoncAfter).toContain('"tests"');

    const structuredToml = await engine.patchStructured({
      cwd: workspace,
      path: "Cargo.toml",
      ops: [
        { op: "set", pointer: "/package/version", value: "0.2.0" },
        { op: "set", pointer: "/dependencies/anyhow", value: "1.0" },
      ],
    });
    expect(structuredToml.ok).toBe(true);
    const structuredTomlAfter = await readFile(path.join(workspace, "Cargo.toml"), "utf8");
    expect(structuredTomlAfter).toContain("# top comment");
    expect(structuredTomlAfter).toContain('version = "0.2.0" # keep inline');
    expect(structuredTomlAfter).toContain('anyhow = "1.0"');

    // 8. Syntax check catches syntax errors
    const syntaxErrorResult = await engine.syntaxCheck({
      cwd: workspace,
      path: "src/broken.ts",
    });
    expect(syntaxErrorResult.checked).toBe(true);
    expect(syntaxErrorResult.ok).toBe(false);
    expect(syntaxErrorResult.errors.length).toBeGreaterThan(0);

    // 9. Repo map (PageRank-ranked symbol map) + 240-char centered search window clipping
    const repoMapResult = await engine.repoMap({
      cwd: workspace,
      focusPaths: ["src/math.ts"],
      budgetTokens: 1_000,
    });
    expect(repoMapResult.filesIncluded).toBeGreaterThanOrEqual(3);
    expect(repoMapResult.map).toContain("src/math.ts:");
    expect(repoMapResult.map).toContain("src/helper.ts:");
    expect(repoMapResult.map).toContain("Calculator");

    const searchLongLine = await engine.search({
      cwd: workspace,
      query: "CLIP_MARKER_CENTER",
      glob: "src/**/*.ts",
    });
    expect(searchLongLine.totalMatches).toBe(1);
    const clippedMatch = searchLongLine.matches[0]!;
    expect(clippedMatch.text).toContain("CLIP_MARKER_CENTER");
    expect(clippedMatch.text.startsWith("…")).toBe(true);
    expect(clippedMatch.text.endsWith("…")).toBe(true);
    expect(clippedMatch.text.length).toBeLessThanOrEqual(244);
    // Hash must still match the full unclipped line so saint_patch_lines anchors work!
    const fullLongLine = `export const longMinified = "${"a".repeat(200)}CLIP_MARKER_CENTER${"b".repeat(200)}";`;
    expect(clippedMatch.hash).toBe(computeLineHash(fullLongLine));

    // 10. Atomic writeFile: create nested file -> conflict without overwrite -> optimistic ETag replace -> symlink escape blocked
    const writeFileCreated = await engine.writeFile({
      cwd: workspace,
      path: "src/generated/batch.ts",
      content: "export function batchSum(a: number, b: number): number {\n  return a + b;\n}\n",
    });
    expect(writeFileCreated.ok).toBe(true);
    if (!writeFileCreated.ok) throw new Error("Expected writeFileCreated ok");
    expect(writeFileCreated.created).toBe(true);
    expect(writeFileCreated.totalLines).toBe(3);

    const writeFileConflict = await engine.writeFile({
      cwd: workspace,
      path: "src/generated/batch.ts",
      content: "export const replaced = true;\n",
    });
    expect(writeFileConflict.ok).toBe(false);
    if (writeFileConflict.ok) throw new Error("Expected writeFileConflict");
    expect(writeFileConflict.conflict).toBe(true);
    expect(writeFileConflict.currentEtag).toBe(writeFileCreated.newEtag);

    const writeFileUpdated = await engine.writeFile({
      cwd: workspace,
      path: "src/generated/batch.ts",
      content: "export function batchSum(a: number, b: number): number {\n  return a + b + 1;\n}\n",
      etag: writeFileCreated.newEtag,
    });
    expect(writeFileUpdated.ok).toBe(true);
    if (!writeFileUpdated.ok) throw new Error("Expected writeFileUpdated ok");
    expect(writeFileUpdated.created).toBe(false);
    const writeFileAfter = await readFile(path.join(workspace, "src/generated/batch.ts"), "utf8");
    expect(writeFileAfter).toContain("return a + b + 1;");

    await expect(
      engine.writeFile({
        cwd: workspace,
        path: "escape-dir/pwned.ts",
        content: "export const bad = 1;\n",
      }),
    ).rejects.toMatchObject({ code: "escapes_workspace" });

    // 11. Verify FastToolsError type is preserved
    try {
      await engine.read({ cwd: workspace, path: "does-not-exist.ts", mode: "lines" });
      throw new Error("Expected not_found");
    } catch (error) {
      expect(error).toBeInstanceOf(FastToolsError);
      expect((error as FastToolsError).code).toBe("not_found");
    }

    return {
      readLines,
      readUnchanged,
      outlineTs,
      outlineRs,
      outlinePy,
      readSymbol,
      searchLiteral,
      searchRegexContext,
      patchApplied,
      patchUpdatedFile,
      patchStale,
      replaceDryRun,
      replaceMaxFilesRejected,
      replaceExpectedMismatch,
      replaceApplied,
      replaceFilesAfter,
      structuredJsonc,
      structuredJsoncAfter,
      structuredToml,
      structuredTomlAfter,
      syntaxErrorResult,
      repoMapResult,
      searchLongLine,
      writeFileCreated,
      writeFileConflict,
      writeFileUpdated,
      writeFileAfter,
    };
  } finally {
    await rm(root, { recursive: true, force: true, maxRetries: 10, retryDelay: 50 });
  }
}
